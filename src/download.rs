use crate::error::{RenderError, Result};
use log::{info, warn};
use std::fs::{self, File};
use std::io::Read;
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

fn download_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .timeout_write(WRITE_TIMEOUT)
        .build()
}

/// Fetches a remote URL using `ureq` with timeouts and size limits, caching it
/// locally under [`resolve_cache_dir`]. Returns the path to the local cached
/// file.
pub fn fetch_remote_url(url: &str) -> Result<String> {
    let cache_dir = resolve_cache_dir();
    fetch_remote_url_with_config(url, &cache_dir, max_download_bytes(), cache_max_bytes())
}

fn fetch_remote_url_with_config(
    url: &str,
    cache_dir: &Path,
    max_single_bytes: u64,
    max_cache_bytes: u64,
) -> Result<String> {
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

    let agent = download_agent();
    let response = agent.get(url).call().map_err(|e| {
        RenderError::Download(format!("HTTP request failed for URL {}: {}", url, e))
    })?;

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

        let first = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024).unwrap();
        assert!(first.ends_with(".png"));
        assert_eq!(fs::read(&first).unwrap(), body);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second fetch must hit the cache without touching the server.
        let second = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024).unwrap();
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

        let err = fetch_remote_url_with_config(&url, &dir, 1024, 1024 * 1024).unwrap_err();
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

        let err = fetch_remote_url_with_config(&url, &dir, 64, 1024 * 1024).unwrap_err();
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
}
