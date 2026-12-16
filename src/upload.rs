use crate::error::{RenderError, Result};
use s3::bucket::Bucket;
use s3::creds::Credentials;
use s3::region::Region;
use std::fs::File;
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const API_TIMEOUT: Duration = Duration::from_secs(30);
const UPLOAD_WRITE_TIMEOUT: Duration = Duration::from_secs(300);
const UPLOAD_READ_TIMEOUT: Duration = Duration::from_secs(120);

fn upload_agent(block_private_urls: bool) -> ureq::Agent {
    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_write(UPLOAD_WRITE_TIMEOUT)
        .timeout_read(UPLOAD_READ_TIMEOUT);
    if block_private_urls {
        builder = builder
            .redirects(0)
            .resolver(crate::download::SafePublicResolver);
    }
    builder.build()
}

fn api_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_write(API_TIMEOUT)
        .timeout_read(API_TIMEOUT)
        .build()
}

fn parse_bucket_uri(uri: &str, scheme: &str, label: &str) -> Result<(String, String)> {
    let Some(rest) = uri.strip_prefix(scheme) else {
        return Err(RenderError::Upload(format!("Invalid {label} URI: {uri}")));
    };
    if let Some(pos) = rest.find('/') {
        let bucket = rest[..pos].to_string();
        let key = rest[pos + 1..].to_string();
        if bucket.is_empty() || key.is_empty() {
            return Err(RenderError::Upload(format!(
                "Invalid {label} URI structure: {uri}"
            )));
        }
        Ok((bucket, key))
    } else {
        Err(RenderError::Upload(format!(
            "Invalid {label} URI structure (missing key path): {uri}"
        )))
    }
}

pub fn parse_s3_uri(uri: &str) -> Result<(String, String)> {
    parse_bucket_uri(uri, "s3://", "S3")
}

pub fn parse_gs_uri(uri: &str) -> Result<(String, String)> {
    parse_bucket_uri(uri, "gs://", "GCS")
}

pub fn upload_signed_url(local_path: &str, url: &str) -> Result<()> {
    upload_signed_url_checked(local_path, url, false)
}

pub fn upload_signed_url_checked(
    local_path: &str,
    url: &str,
    block_private_urls: bool,
) -> Result<()> {
    if block_private_urls {
        crate::download::validate_public_url(url).map_err(RenderError::Upload)?;
    }
    log::info!("Uploading to signed URL via PUT...");
    let file = File::open(local_path)
        .map_err(|e| RenderError::io(format!("Failed to open local file {}", local_path), e))?;

    let lower_path = local_path.to_ascii_lowercase();
    let content_type = if lower_path.ends_with(".mp4") {
        "video/mp4"
    } else if lower_path.ends_with(".mov") {
        "video/quicktime"
    } else if lower_path.ends_with(".webm") {
        "video/webm"
    } else if lower_path.ends_with(".gif") {
        "image/gif"
    } else if lower_path.ends_with(".png") {
        "image/png"
    } else if lower_path.ends_with(".jpg") || lower_path.ends_with(".jpeg") {
        "image/jpeg"
    } else {
        "application/octet-stream"
    };

    // ureq 2.x returns Err(Error::Status(code, response)) for non-2xx responses,
    // so we must match on the error variant to extract the response body.
    match upload_agent(block_private_urls)
        .put(url)
        .set("Content-Type", content_type)
        .send(file)
    {
        Ok(response) => {
            if block_private_urls && (300..400).contains(&response.status()) {
                return Err(RenderError::Upload(format!(
                    "Signed upload URL returned redirect status {}, which is disallowed when private URL blocking is enabled",
                    response.status()
                )));
            }
            log::info!("Upload successful. Status code: {}", response.status());
            Ok(())
        }
        Err(ureq::Error::Status(code, response)) => {
            let body = error_body(response);
            Err(RenderError::Upload(format!(
                "Upload failed with status code {}: {}",
                code, body
            )))
        }
        Err(e) => Err(RenderError::Upload(format!("HTTP transport error: {}", e))),
    }
}

/// Reads an error response's body for inclusion in an error message, noting
/// the read failure instead of silently substituting an empty string.
fn error_body(response: ureq::Response) -> String {
    response
        .into_string()
        .unwrap_or_else(|e| format!("<failed to read response body: {}>", e))
}

/// Encodes bytes as standard (RFC 4648) base64. Used to build the HTTP Basic
/// auth header for the Mux API. Implemented inline to avoid pulling base64 in
/// as a direct dependency.
fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Uploads a local video file to Mux Video using the Direct Uploads API.
///
/// Flow:
///   1. `POST /video/v1/uploads` (HTTP Basic auth with the Mux API token)
///      creates a direct upload and returns a one-time signed PUT URL.
///   2. The rendered file is streamed to that URL via PUT — identical in spirit
///      to [`upload_signed_url`], but Mux ingests and transcodes it into an asset.
///
/// After the PUT, fetches the upload once more to read the `asset_id` Mux
/// assigns on ingest and returns it. If the asset id is not yet assigned,
/// returns `upload:<upload_id>` as a pollable handle instead. Asset
/// *processing* (preparing → ready) is left to the caller to poll. Mux only
/// ingests video, so non-`.mp4` outputs are rejected up front.
pub fn upload_mux(
    local_path: &str,
    token_id: Option<String>,
    token_secret: Option<String>,
) -> Result<String> {
    if !local_path.ends_with(".mp4") {
        return Err(RenderError::Upload(format!(
            "Mux only ingests video; got '{}'. Use an .mp4 output (mux:// implies video).",
            local_path
        )));
    }

    let resolved_id = token_id
        .or_else(|| std::env::var("MUX_TOKEN_ID").ok())
        .ok_or_else(|| {
            RenderError::Upload(
                "Mux token ID not found in spec output credentials, CLI flags, or MUX_TOKEN_ID."
                    .to_string(),
            )
        })?;
    let resolved_secret = token_secret
        .or_else(|| std::env::var("MUX_TOKEN_SECRET").ok())
        .ok_or_else(|| {
            RenderError::Upload(
                "Mux token secret not found in spec output credentials, CLI flags, or MUX_TOKEN_SECRET."
                    .to_string(),
            )
        })?;

    let auth = format!(
        "Basic {}",
        base64_encode(format!("{}:{}", resolved_id, resolved_secret).as_bytes())
    );

    // 1. Create a direct upload. Mux responds with a one-time signed PUT URL.
    // ureq's `json` feature is not enabled, so serialize/parse via serde_json.
    log::info!("Creating Mux direct upload...");
    let create_body = serde_json::json!({
        "cors_origin": "*",
        "new_asset_settings": { "playback_policy": ["public"] }
    })
    .to_string();

    let create_resp = match api_agent()
        .post("https://api.mux.com/video/v1/uploads")
        .set("Authorization", &auth)
        .set("Content-Type", "application/json")
        .send_string(&create_body)
    {
        Ok(resp) => resp,
        Err(ureq::Error::Status(code, response)) => {
            let body = error_body(response);
            return Err(RenderError::Upload(format!(
                "Mux create-upload failed with status code {}: {}",
                code, body
            )));
        }
        Err(e) => {
            return Err(RenderError::Upload(format!(
                "HTTP transport error creating Mux upload: {}",
                e
            )))
        }
    };

    let resp_body = create_resp.into_string().map_err(|e| {
        RenderError::Upload(format!("Failed to read Mux create-upload response: {}", e))
    })?;
    let json: serde_json::Value = serde_json::from_str(&resp_body).map_err(|e| {
        RenderError::Upload(format!("Failed to parse Mux create-upload response: {}", e))
    })?;

    let put_url = json["data"]["url"]
        .as_str()
        .ok_or_else(|| {
            RenderError::Upload(format!(
                "Mux create-upload response missing data.url: {}",
                json
            ))
        })?
        .to_string();
    let upload_id = json["data"]["id"]
        .as_str()
        .ok_or_else(|| {
            RenderError::Upload(format!(
                "Mux create-upload response missing data.id: {}",
                json
            ))
        })?
        .to_string();

    // 2. Stream the rendered file to the signed PUT URL. ureq sends the File
    // handle directly so large videos never sit fully in memory.
    log::info!("Uploading video to Mux (upload id: {})...", upload_id);
    let file = File::open(local_path)
        .map_err(|e| RenderError::io(format!("Failed to open local file {}", local_path), e))?;

    match upload_agent(false)
        .put(&put_url)
        .set("Content-Type", "video/mp4")
        .send(file)
    {
        Ok(response) => {
            log::info!("Mux upload successful. Status code: {}", response.status());
        }
        Err(ureq::Error::Status(code, response)) => {
            let body = error_body(response);
            return Err(RenderError::Upload(format!(
                "Mux upload PUT failed with status code {}: {}",
                code, body
            )));
        }
        Err(e) => {
            return Err(RenderError::Upload(format!(
                "HTTP transport error uploading to Mux: {}",
                e
            )))
        }
    }

    // 3. Mux creates the asset asynchronously after ingest, so the upload's
    // asset_id is not populated until shortly after the PUT. Re-fetch the
    // upload a few times to read it. We deliberately do NOT wait for the
    // asset to finish processing — the caller polls the asset itself.
    match fetch_mux_asset_id(&auth, &upload_id) {
        Some(asset_id) => {
            log::info!("Mux asset created: {}", asset_id);
            Ok(asset_id)
        }
        None => {
            log::warn!(
                "Mux upload {} accepted, but asset_id not yet assigned. \
                 Poll GET /video/v1/uploads/{} to retrieve it.",
                upload_id,
                upload_id
            );
            // Fall back to the upload id so the caller has a handle to poll.
            Ok(format!("upload:{}", upload_id))
        }
    }
}

/// Polls `GET /video/v1/uploads/{id}` a bounded number of times to read the
/// `asset_id` Mux assigns once it begins ingesting the upload. Returns `None`
/// if it is still unassigned after the retry budget (asset creation is usually
/// near-instant, but the API is eventually-consistent).
fn fetch_mux_asset_id(auth: &str, upload_id: &str) -> Option<String> {
    let url = format!("https://api.mux.com/video/v1/uploads/{}", upload_id);
    let agent = api_agent();
    for attempt in 0..10 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
        let resp = match agent.get(&url).set("Authorization", auth).call() {
            Ok(resp) => resp,
            Err(e) => {
                log::warn!(
                    "Mux upload status check failed (attempt {}): {}",
                    attempt + 1,
                    e
                );
                continue;
            }
        };
        let body = match resp.into_string() {
            Ok(b) => b,
            Err(e) => {
                log::warn!(
                    "Mux upload status body unreadable (attempt {}): {}",
                    attempt + 1,
                    e
                );
                continue;
            }
        };
        let json: serde_json::Value = match serde_json::from_str(&body) {
            Ok(j) => j,
            Err(e) => {
                log::warn!(
                    "Mux upload status response is not valid JSON (attempt {}): {}",
                    attempt + 1,
                    e
                );
                continue;
            }
        };
        if let Some(asset_id) = json["data"]["asset_id"].as_str() {
            return Some(asset_id.to_string());
        }
    }
    None
}

fn stream_put_to_bucket(
    label: &str,
    bucket_name: &str,
    key: &str,
    region: Region,
    access_key: &str,
    secret_key: &str,
    local_path: &str,
) -> Result<()> {
    let credentials = Credentials::new(Some(access_key), Some(secret_key), None, None, None)
        .map_err(|e| RenderError::Upload(format!("Failed to create {label} credentials: {e}")))?;

    // NOTE: rust-s3 defaults to virtual-hosted-style URLs (bucket.endpoint).
    // If the bucket name contains dots (e.g. "my.bucket.name"), TLS cert
    // validation will fail. Use `.with_path_style()` on the Bucket if needed.
    let bucket = Bucket::new(bucket_name, region, credentials).map_err(|e| {
        RenderError::Upload(format!(
            "Failed to initialize {label} bucket '{bucket_name}': {e}"
        ))
    })?;

    log::info!(
        "Uploading to {label} (bucket: {}, key: {}) via rust-s3...",
        bucket_name,
        key
    );

    // Stream from the file handle so large video outputs (50-200+ MB) never
    // sit in memory in full.
    let mut file = File::open(local_path)
        .map_err(|e| RenderError::io(format!("Failed to open local file {}", local_path), e))?;

    let status_code = bucket
        .put_object_stream(&mut file, key)
        .map_err(|e| RenderError::Upload(format!("{label} PUT failed: {e}")))?;

    if !(200..300).contains(&status_code) {
        return Err(RenderError::Upload(format!(
            "{label} PUT failed with status code {status_code}"
        )));
    }

    log::info!("Upload successful.");
    Ok(())
}

pub fn upload_s3(
    local_path: &str,
    dest: &str,
    access_key: Option<String>,
    secret_key: Option<String>,
    region_str: Option<String>,
) -> Result<()> {
    let (bucket_name, key) = parse_s3_uri(dest)?;

    let resolved_key = access_key
        .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok())
        .ok_or_else(|| {
            RenderError::Upload(
                "AWS access key ID not found in spec output, CLI flags, or environment variables."
                    .to_string(),
            )
        })?;

    let resolved_secret = secret_key
        .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok())
        .ok_or_else(|| {
            RenderError::Upload(
                "AWS secret access key not found in spec output, CLI flags, or environment variables."
                    .to_string(),
            )
        })?;

    let resolved_region = region_str
        .or_else(|| std::env::var("AWS_REGION").ok())
        .or_else(|| std::env::var("AWS_DEFAULT_REGION").ok())
        .unwrap_or_else(|| "us-east-1".to_string());

    let region = resolved_region.parse::<Region>().map_err(|e| {
        RenderError::Upload(format!(
            "Failed to parse S3 region '{}': {}",
            resolved_region, e
        ))
    })?;

    stream_put_to_bucket(
        "S3",
        &bucket_name,
        &key,
        region,
        &resolved_key,
        &resolved_secret,
        local_path,
    )
}

pub fn upload_gcs(
    local_path: &str,
    dest: &str,
    access_key: Option<String>,
    secret_key: Option<String>,
    region_str: Option<String>,
) -> Result<()> {
    let (bucket_name, key) = parse_gs_uri(dest)?;

    // GCS supports S3-compatible HMAC keys for interoperability.
    // We fall back to AWS_ACCESS_KEY_ID as the last resort because users
    // who configure GCS S3-interop often reuse the same env var names.
    let resolved_key = access_key
        .or_else(|| std::env::var("GCS_ACCESS_KEY_ID").ok())
        .or_else(|| std::env::var("GCP_ACCESS_KEY_ID").ok())
        .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok())
        .ok_or_else(|| {
            RenderError::Upload(
                "GCS access key ID not found in spec output, CLI flags, or environment variables."
                    .to_string(),
            )
        })?;

    let resolved_secret = secret_key
        .or_else(|| std::env::var("GCS_SECRET_ACCESS_KEY").ok())
        .or_else(|| std::env::var("GCP_SECRET_ACCESS_KEY").ok())
        .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok()) // GCS S3-interop fallback
        .ok_or_else(|| {
            RenderError::Upload(
                "GCS secret access key not found in spec output, CLI flags, or environment variables."
                    .to_string(),
            )
        })?;

    let resolved_region = region_str.unwrap_or_else(|| "auto".to_string());

    let region = Region::Custom {
        region: resolved_region,
        endpoint: "https://storage.googleapis.com".to_string(),
    };

    stream_put_to_bucket(
        "GCS",
        &bucket_name,
        &key,
        region,
        &resolved_key,
        &resolved_secret,
        local_path,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_s3_uri() {
        let res = parse_s3_uri("s3://my-bucket/path/to/object.mp4").unwrap();
        assert_eq!(res.0, "my-bucket");
        assert_eq!(res.1, "path/to/object.mp4");

        assert!(parse_s3_uri("s3://my-bucket").is_err());
        assert!(parse_s3_uri("invalid://my-bucket/key").is_err());
    }

    #[test]
    fn test_parse_gs_uri() {
        let res = parse_gs_uri("gs://gcs-bucket-name/folder/file.png").unwrap();
        assert_eq!(res.0, "gcs-bucket-name");
        assert_eq!(res.1, "folder/file.png");

        assert!(parse_gs_uri("gs://gcs-bucket-name").is_err());
        assert!(parse_gs_uri("s3://bucket/key").is_err());
    }

    #[test]
    fn test_base64_encode() {
        // Standard RFC 4648 vectors, including the padding edge cases.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        // Mux Basic auth shape: "token_id:token_secret".
        assert_eq!(base64_encode(b"id:secret"), "aWQ6c2VjcmV0");
    }

    #[test]
    fn test_mux_rejects_non_video() {
        let res = upload_mux("output.png", Some("id".into()), Some("secret".into()));
        assert!(res.is_err());
        assert!(res
            .unwrap_err()
            .to_string()
            .contains("Mux only ingests video"));
    }
}
