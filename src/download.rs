use crate::error::{RenderError, Result};
use log::{info, warn};
use std::fs::{self, File};
use std::io::Read;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Upper bound on the total size of the asset cache directory, enforced after
/// each download by evicting least-recently-used entries. Presigned URLs make
/// cache keys effectively single-use (the rotating query string is part of the
/// hashed key), so without eviction the cache grows by one full asset per job
/// until the disk fills. Override with `RENDER_CACHE_MAX_BYTES`.
const DEFAULT_CACHE_MAX_BYTES: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB

/// Maximum size of a single downloaded asset (512 MiB). Prevents a misconfigured
/// or hostile remote URL from exhausting disk space. Override with
/// `RENDER_MAX_DOWNLOAD_BYTES`.
const DEFAULT_MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024; // 512 MiB

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const READ_TIMEOUT: Duration = Duration::from_secs(120);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_SAFE_REDIRECTS: usize = 5;

/// Returns `true` when `s` begins with an `http://` or `https://` scheme
/// (ASCII case-insensitive).
pub fn is_http_url(s: &str) -> bool {
    let bytes = s.as_bytes();
    (bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://"))
        || (bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://"))
}

/// Custom `ureq::Resolver` that enforces [`is_blocked_ip`] on every address
/// returned by DNS at connect time, eliminating DNS-rebinding TOCTOU windows
/// between pre-flight validation and socket connect.
pub struct SafePublicResolver;

impl ureq::Resolver for SafePublicResolver {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<SocketAddr>> {
        let host = if let Some(rest) = netloc.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else {
            netloc.rsplit_once(':').map(|(h, _)| h).unwrap_or(netloc)
        };
        if is_blocked_hostname(host) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("disallowed local/internal host '{}'", host),
            ));
        }

        let addrs: Vec<SocketAddr> = netloc.to_socket_addrs()?.collect();
        if addrs.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("host '{}' resolved to no addresses", host),
            ));
        }
        for addr in &addrs {
            if is_blocked_ip(addr.ip()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "host '{}' resolved to disallowed private/local IP ({})",
                        host,
                        addr.ip()
                    ),
                ));
            }
        }
        Ok(addrs)
    }
}

fn is_blocked_hostname(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_ascii_lowercase();
    lower.is_empty()
        || lower == "localhost"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".internal")
}

/// Returns `true` for loopback, RFC1918 private, link-local / cloud metadata,
/// CGNAT, ULA, multicast, unspecified, or reserved IP addresses that a server
/// must never reach on behalf of untrusted callers.
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => is_blocked_ipv6(v6),
    }
}

fn is_blocked_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space, used by cloud metadata/VPCs)
        || (o[0] == 100 && (o[1] & 0b1100_0000) == 64)
        // 192.0.0.0/24 (IETF protocol assignments)
        || (o[0] == 192 && o[1] == 0 && o[2] == 0)
        // 198.18.0.0/15 (benchmarking)
        || (o[0] == 198 && (o[1] & 0b1111_1110) == 18)
        // 240.0.0.0/4 (reserved)
        || o[0] >= 240
}

fn is_blocked_ipv6(v6: Ipv6Addr) -> bool {
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_blocked_ipv4(v4);
    }
    let seg0 = v6.segments()[0];
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        // Unique Local Addresses (fc00::/7)
        || (seg0 & 0xfe00) == 0xfc00
        // Link-local unicast (fe80::/10)
        || (seg0 & 0xffc0) == 0xfe80
}

/// Extracts `(scheme, host, port)` from an `http://` or `https://` URL
/// (ASCII case-insensitive scheme).
fn parse_http_url_host_port(url: &str) -> std::result::Result<(&'static str, &str, u16), String> {
    let bytes = url.as_bytes();
    let (scheme, rest, default_port) =
        if bytes.len() >= 8 && bytes[..8].eq_ignore_ascii_case(b"https://") {
            ("https", &url[8..], 443u16)
        } else if bytes.len() >= 7 && bytes[..7].eq_ignore_ascii_case(b"http://") {
            ("http", &url[7..], 80u16)
        } else {
            return Err(format!("URL '{}' must use http:// or https://", url));
        };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(format!("URL '{}' is missing a host", url));
    }
    // Strip optional userinfo (`user:pass@host`).
    let host_port = authority.rsplit('@').next().unwrap_or(authority);

    if let Some(after_open) = host_port.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            return Err(format!("URL '{}' has malformed IPv6 host", url));
        };
        let host = &after_open[..close];
        let tail = &after_open[close + 1..];
        let port = if let Some(p_str) = tail.strip_prefix(':') {
            p_str
                .parse::<u16>()
                .map_err(|_| format!("URL '{}' has invalid port '{}'", url, p_str))?
        } else if tail.is_empty() {
            default_port
        } else {
            return Err(format!(
                "URL '{}' has unexpected authority '{}'",
                url, host_port
            ));
        };
        if host.is_empty() {
            return Err(format!("URL '{}' is missing a host", url));
        }
        Ok((scheme, host, port))
    } else {
        let (host, port) = match host_port.rsplit_once(':') {
            Some((h, p_str)) => {
                let p = p_str
                    .parse::<u16>()
                    .map_err(|_| format!("URL '{}' has invalid port '{}'", url, p_str))?;
                (h, p)
            }
            None => (host_port, default_port),
        };
        if host.is_empty() {
            return Err(format!("URL '{}' is missing a host", url));
        }
        Ok((scheme, host, port))
    }
}

/// Validates that `url` is a syntactically valid `http(s)://` URL targeting a
/// public host (rejecting loopback, private, link-local/metadata, CGNAT, ULA,
/// and local DNS names). Resolves non-literal hostnames via DNS and rejects if
/// any resolved IP is non-public.
pub fn validate_public_url(url: &str) -> std::result::Result<(), String> {
    let (_scheme, host, port) = parse_http_url_host_port(url)?;
    if is_blocked_hostname(host) {
        return Err(format!(
            "URL '{}' targets a disallowed local/internal host '{}'",
            url, host
        ));
    }

    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_blocked_ip(ip) {
            return Err(format!(
                "URL '{}' targets a disallowed private/local IP address ({})",
                url, ip
            ));
        }
        return Ok(());
    }

    let addrs = (host, port).to_socket_addrs().map_err(|e| {
        format!(
            "URL '{}' host '{}' could not be resolved for SSRF check: {}",
            url, host, e
        )
    })?;
    let mut resolved_any = false;
    for addr in addrs {
        resolved_any = true;
        if is_blocked_ip(addr.ip()) {
            return Err(format!(
                "URL '{}' resolved to a disallowed private/local IP address ({})",
                url,
                addr.ip()
            ));
        }
    }
    if !resolved_any {
        return Err(format!(
            "URL '{}' host '{}' resolved to no addresses",
            url, host
        ));
    }
    Ok(())
}

/// Resolves a redirect `Location` header relative to `base_url`.
fn resolve_redirect_url(base_url: &str, location: &str) -> std::result::Result<String, String> {
    let loc = location.trim();
    if is_http_url(loc) {
        return Ok(loc.to_string());
    }
    let (scheme, host, port) = parse_http_url_host_port(base_url)?;
    let host_fmt = if host.contains(':') {
        format!("[{}]", host)
    } else {
        host.to_string()
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let origin = if port == default_port {
        format!("{}://{}", scheme, host_fmt)
    } else {
        format!("{}://{}:{}", scheme, host_fmt, port)
    };
    if loc.starts_with("//") {
        Ok(format!("{}:{}", scheme, loc))
    } else if loc.starts_with('/') {
        Ok(format!("{}{}", origin, loc))
    } else {
        Err(format!("Unsupported relative redirect location '{}'", loc))
    }
}

fn cache_max_bytes() -> u64 {
    std::env::var("RENDER_CACHE_MAX_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_CACHE_MAX_BYTES)
}

fn max_download_bytes() -> u64 {
    std::env::var("RENDER_MAX_DOWNLOAD_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MAX_DOWNLOAD_BYTES)
}

/// Resolves the directory used to cache downloaded remote assets.
///
/// Precedence:
/// 1. `RENDER_CACHE_DIR` (if set and non-empty)
/// 2. `$XDG_CACHE_HOME/render`
/// 3. `$HOME/.cache/render`
/// 4. `<system temp dir>/render-cache`
pub fn resolve_cache_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("RENDER_CACHE_DIR") {
        if !dir.trim().is_empty() {
            return PathBuf::from(dir);
        }
    }
    if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("render");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.trim().is_empty() {
            return PathBuf::from(home).join(".cache").join("render");
        }
    }
    std::env::temp_dir().join("render-cache")
}

/// Deterministic 128-bit FNV-1a hash so cache filenames are stable across Rust
/// toolchain versions.
fn fnv1a_128(input: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut hash = OFFSET_BASIS;
    for &byte in input {
        hash ^= byte as u128;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn sanitized_extension(url: &str) -> &str {
    let clean_url_path = url.split(['?', '#']).next().unwrap_or(url);
    Path::new(clean_url_path)
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| {
            !ext.is_empty() && ext.len() <= 16 && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
        .unwrap_or("bin")
}

fn download_agent(block_private_urls: bool) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT);
    if block_private_urls {
        builder = builder.redirects(0).resolver(SafePublicResolver);
    }
    builder.build()
}

/// Performs a GET request while enforcing [`validate_public_url`] and
/// [`SafePublicResolver`] on the initial URL and every redirect hop when
/// `block_private_urls` is `true`.
fn execute_get(url: &str, block_private_urls: bool) -> Result<ureq::Response> {
    if !block_private_urls {
        return download_agent(false).get(url).call().map_err(|e| {
            RenderError::Download(format!("HTTP request failed for URL {}: {}", url, e))
        });
    }

    let agent = download_agent(true);
    execute_get_with_redirects(&agent, url, validate_public_url)
}

fn execute_get_with_redirects(
    agent: &ureq::Agent,
    url: &str,
    validate: impl Fn(&str) -> std::result::Result<(), String>,
) -> Result<ureq::Response> {
    let mut current = url.to_string();
    for hop in 0..=MAX_SAFE_REDIRECTS {
        validate(&current).map_err(RenderError::Download)?;
        let resp = agent.get(&current).call().map_err(|e| {
            RenderError::Download(format!("HTTP request failed for URL {}: {}", current, e))
        })?;
        if matches!(resp.status(), 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_SAFE_REDIRECTS {
                return Err(RenderError::Download(format!(
                    "Too many redirects while fetching URL {}",
                    url
                )));
            }
            let Some(location) = resp.header("Location") else {
                return Err(RenderError::Download(format!(
                    "Redirect response ({}) missing Location header for URL {}",
                    resp.status(),
                    current
                )));
            };
            current = resolve_redirect_url(&current, location).map_err(RenderError::Download)?;
            continue;
        }
        return Ok(resp);
    }
    Err(RenderError::Download(format!(
        "Too many redirects while fetching URL {}",
        url
    )))
}

/// Fetches a remote URL using `ureq` with timeouts and size limits, caching it
/// locally under [`resolve_cache_dir`]. Returns the path to the local cached
/// file.
pub fn fetch_remote_url(url: &str) -> Result<String> {
    fetch_remote_url_checked(url, false)
}

/// Like [`fetch_remote_url`], with optional SSRF blocking for private/local
/// addresses (including redirect targets and connect-time DNS resolution).
pub fn fetch_remote_url_checked(url: &str, block_private_urls: bool) -> Result<String> {
    let cache_dir = resolve_cache_dir();
    fetch_remote_url_with_config(
        url,
        &cache_dir,
        max_download_bytes(),
        cache_max_bytes(),
        block_private_urls,
    )
}

fn fetch_remote_url_with_config(
    url: &str,
    cache_dir: &Path,
    max_single_bytes: u64,
    max_cache_bytes: u64,
    block_private_urls: bool,
) -> Result<String> {
    if block_private_urls {
        validate_public_url(url).map_err(RenderError::Download)?;
    }
    fs::create_dir_all(cache_dir)
        .map_err(|e| RenderError::io("Failed to create cache directory", e))?;

    let hash = fnv1a_128(url.as_bytes());
    let extension = sanitized_extension(url);
    let cache_path = cache_dir.join(format!("{:032x}.{}", hash, extension));

    if cache_path.exists() {
        info!("Cache hit for remote URL: {} -> {:?}", url, cache_path);
        // Refresh the mtime (best-effort) so eviction approximates LRU
        // rather than download order.
        if let Ok(file) = File::options().append(true).open(&cache_path) {
            let _ = file.set_modified(std::time::SystemTime::now());
        }
        return Ok(cache_path.to_string_lossy().to_string());
    }

    info!(
        "Cache miss, downloading remote URL: {} -> {:?}",
        url, cache_path
    );

    let response = execute_get(url, block_private_urls)?;

    // Fast-fail if Content-Length already exceeds the per-file limit.
    if let Some(len) = response
        .header("Content-Length")
        .and_then(|v| v.trim().parse::<u64>().ok())
    {
        if len > max_single_bytes {
            return Err(RenderError::Download(format!(
                "Remote asset {} is {} bytes, exceeding the {}-byte limit",
                url, len, max_single_bytes
            )));
        }
    }

    // Download to a unique temp file and rename into place: concurrent
    // fetches of the same URL must never observe (or serve) a half-written
    // entry, and a failed or oversized transfer must not poison the cache.
    let temp_path = cache_dir.join(format!(".{:032x}-{}.part", hash, uuid::Uuid::new_v4()));
    let mut reader = response
        .into_reader()
        .take(max_single_bytes.saturating_add(1));
    let write_result = File::create(&temp_path)
        .map_err(|e| RenderError::io(format!("Failed to create cache file {:?}", temp_path), e))
        .and_then(|mut file| {
            let written = std::io::copy(&mut reader, &mut file)
                .map_err(|e| RenderError::io("Failed to write data to cache file", e))?;
            if written > max_single_bytes {
                return Err(RenderError::Download(format!(
                    "Remote asset {} exceeded the {}-byte download limit",
                    url, max_single_bytes
                )));
            }
            Ok(())
        });

    if let Err(e) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(e);
    }
    if let Err(e) = fs::rename(&temp_path, &cache_path) {
        let _ = fs::remove_file(&temp_path);
        return Err(RenderError::io("Failed to move cache file into place", e));
    }

    evict_cache_overflow(cache_dir, max_cache_bytes);

    Ok(cache_path.to_string_lossy().to_string())
}

/// Removes least-recently-used cache entries until the directory fits within
/// `max_bytes`. Eviction races with concurrent readers are benign on POSIX:
/// an unlinked file stays readable through any already-open handle.
fn evict_cache_overflow(cache_dir: &Path, max_bytes: u64) {
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!(
                "Failed to read asset cache dir {:?} for eviction ({}); cache may grow unbounded",
                cache_dir,
                e
            );
            return;
        }
    };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            // Dot-prefixed names are in-progress downloads; leave them alone.
            let name = path.file_name()?.to_str()?;
            if name.starts_with('.') {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some((meta.modified().ok()?, meta.len(), path))
        })
        .collect();

    let mut total: u64 = files.iter().map(|(_, len, _)| len).sum();
    if total <= max_bytes {
        return;
    }

    files.sort_by_key(|(modified, _, _)| *modified);
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        match fs::remove_file(&path) {
            Ok(()) => {
                total = total.saturating_sub(len);
                info!("Evicted cached asset {:?} ({} bytes)", path, len);
            }
            Err(e) => warn!("Failed to evict cached asset {:?}: {}", path, e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::SystemTime;

    fn temp_cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "render_download_test_{}_{}",
            label,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Spawns a tiny single-purpose HTTP/1.1 server that serves `response_bytes`
    /// for up to `max_requests` connections and tracks how many requests arrived.
    fn spawn_mock_http(
        response_bytes: Vec<u8>,
        max_requests: usize,
    ) -> (String, Arc<AtomicUsize>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);

        let handle = std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(&response_bytes);
                let _ = stream.flush();
            }
        });

        (format!("http://{}", addr), hits, handle)
    }

    #[test]
    fn test_fetch_cache_miss_then_hit() {
        let dir = temp_cache_dir("hit");
        let body = b"hello render asset";
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap()
        );
        let (base, hits, handle) = spawn_mock_http(resp.into_bytes(), 1);
        let url = format!("{}/sample.png?token=abc", base);

        let first = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024, false).unwrap();
        assert!(first.ends_with(".png"));
        assert_eq!(fs::read(&first).unwrap(), body);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second fetch must hit the cache without touching the server.
        let second = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024, false).unwrap();
        assert_eq!(first, second);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fetch_http_error_does_not_poison_cache() {
        let dir = temp_cache_dir("err");
        let resp = b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail".to_vec();
        let (base, _, handle) = spawn_mock_http(resp, 1);
        let url = format!("{}/broken.png", base);

        let err = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024, false).unwrap_err();
        assert!(err.to_string().contains("HTTP request failed"));
        // Cache directory must remain completely empty (no cached file or .part).
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);

        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_fetch_rejects_oversized_response_and_cleans_temp() {
        let dir = temp_cache_dir("oversized");
        // Omit Content-Length to exercise the streaming Read::take limit.
        let payload = "X".repeat(256);
        let resp = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}", payload);
        let (base, _, handle) = spawn_mock_http(resp.into_bytes(), 1);
        let url = format!("{}/huge.bin", base);

        let err = fetch_remote_url_with_config(&url, &dir, 64, 1024 * 1024, false).unwrap_err();
        assert!(
            err.to_string()
                .contains("exceeded the 64-byte download limit"),
            "unexpected error: {}",
            err
        );
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            0,
            "temp .part file should be cleaned up after size rejection"
        );

        handle.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_lru_eviction_trims_oldest_files() {
        let dir = temp_cache_dir("evict");
        let now = SystemTime::now();

        let oldest = dir.join("aaa.bin");
        let middle = dir.join("bbb.bin");
        let newest = dir.join("ccc.bin");

        fs::write(&oldest, vec![0u8; 100]).unwrap();
        fs::write(&middle, vec![0u8; 100]).unwrap();
        fs::write(&newest, vec![0u8; 100]).unwrap();

        File::options()
            .append(true)
            .open(&oldest)
            .unwrap()
            .set_modified(now - Duration::from_secs(300))
            .unwrap();
        File::options()
            .append(true)
            .open(&middle)
            .unwrap()
            .set_modified(now - Duration::from_secs(200))
            .unwrap();
        File::options()
            .append(true)
            .open(&newest)
            .unwrap()
            .set_modified(now - Duration::from_secs(100))
            .unwrap();

        // Cap at 150 bytes: must evict oldest and middle, keeping newest.
        evict_cache_overflow(&dir, 150);
        assert!(!oldest.exists(), "oldest entry should be evicted");
        assert!(!middle.exists(), "middle entry should be evicted");
        assert!(newest.exists(), "newest entry should remain");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sanitized_extension() {
        assert_eq!(
            sanitized_extension("https://cdn.example.com/a/b.png?sig=1"),
            "png"
        );
        assert_eq!(sanitized_extension("https://cdn.example.com/noext"), "bin");
        assert_eq!(
            sanitized_extension("https://cdn.example.com/weird.png!bad"),
            "bin"
        );
    }

    #[test]
    fn test_validate_public_url_blocks_private_and_metadata_targets() {
        for bad in [
            "http://127.0.0.1/secret",
            "http://127.0.0.1:8080/healthz",
            "http://localhost/admin",
            "https://sub.localhost/x",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://172.16.5.4/internal",
            "http://192.168.1.1/router",
            "http://100.64.0.1/cgnat",
            "http://0.0.0.0/zero",
            "http://[::1]/loopback",
            "http://[fe80::1]/linklocal",
            "http://[fc00::1]/ula",
            "http://[::ffff:169.254.169.254]/mapped",
            "HTTP://127.0.0.1/uppercase-scheme",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_public_url(bad).is_err(),
                "expected '{}' to be rejected by SSRF guard",
                bad
            );
        }

        for ok in [
            "https://93.184.216.34/asset.png",
            "http://1.1.1.1:8080/video.mp4",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/asset.jpg",
        ] {
            assert!(
                validate_public_url(ok).is_ok(),
                "expected public literal '{}' to pass SSRF guard, got {:?}",
                ok,
                validate_public_url(ok)
            );
        }
    }

    #[test]
    fn test_fetch_with_ssrf_guard_blocks_loopback() {
        let dir = temp_cache_dir("ssrf");
        let err = fetch_remote_url_with_config(
            "http://127.0.0.1:1/nope.png",
            &dir,
            1024,
            1024 * 1024,
            true,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("disallowed private/local IP"),
            "unexpected error: {}",
            err
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_safe_public_resolver_and_redirect_ssrf_guard() {
        use ureq::Resolver;

        // Connect-time resolver blocks loopback/metadata/local hostnames and allows public IPs.
        assert!(SafePublicResolver.resolve("127.0.0.1:80").is_err());
        assert!(SafePublicResolver.resolve("[::1]:443").is_err());
        assert!(SafePublicResolver.resolve("169.254.169.254:80").is_err());
        assert!(SafePublicResolver.resolve("localhost:8080").is_err());
        let ok_addrs = SafePublicResolver.resolve("1.1.1.1:443").unwrap();
        assert_eq!(ok_addrs.len(), 1);

        // Redirect resolution helper covers absolute, scheme-relative, and path-relative URLs.
        assert_eq!(
            resolve_redirect_url("https://cdn.example.com/a/b", "/c/d.png").unwrap(),
            "https://cdn.example.com/c/d.png"
        );
        assert_eq!(
            resolve_redirect_url("https://cdn.example.com/a", "//other.example.com/x.png").unwrap(),
            "https://other.example.com/x.png"
        );
        assert_eq!(
            resolve_redirect_url("http://cdn.example.com:8080/a", "/b").unwrap(),
            "http://cdn.example.com:8080/b"
        );
        assert!(resolve_redirect_url("https://cdn.example.com/a", "rel.png").is_err());

        // Redirect hop targeting metadata IP must be blocked before following.
        let redirect_resp =
            b"HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        let (base, _, handle) = spawn_mock_http(redirect_resp, 1);
        let start_url = format!("{}/redirect.png", base);
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let err = execute_get_with_redirects(&agent, &start_url, |u| {
            // Allow only the local test fixture origin; enforce full SSRF check on every redirect hop.
            if u == start_url {
                Ok(())
            } else {
                validate_public_url(u)
            }
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("disallowed private/local IP"),
            "redirect to metadata IP should be blocked, got: {}",
            err
        );
        handle.join().unwrap();

        // Exceeding MAX_SAFE_REDIRECTS must error instead of looping forever.
        let loop_resp =
            b"HTTP/1.1 302 Found\r\nLocation: /again\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec();
        let (loop_base, _, loop_handle) = spawn_mock_http(loop_resp, MAX_SAFE_REDIRECTS + 1);
        let err = execute_get_with_redirects(&agent, &format!("{}/start", loop_base), |_| Ok(()))
            .unwrap_err();
        assert!(
            err.to_string().contains("Too many redirects"),
            "expected redirect limit error, got: {}",
            err
        );
        loop_handle.join().unwrap();
    }
}
