//! Structured error types for the Render library and CLI/HTTP front-ends.

use std::fmt;

/// Convenience alias for results returned across the `render` crate.
pub type Result<T> = std::result::Result<T, RenderError>;

/// Categorised error type returned by spec loading, validation, GPU rendering,
/// encoding, uploading, and HTTP serving.
#[derive(Debug)]
pub enum RenderError {
    /// Raw JSON or KDL syntax/transpilation failure.
    SpecParse(String),
    /// Semantic validation failure (broken refs, out-of-range settings, etc.).
    Validation(String),
    /// Remote asset fetch or cache failure.
    Download(String),
    /// Local or decoded asset load failure (image, font, LUT).
    Asset(String),
    /// WebGPU adapter/device/readback error.
    Gpu(String),
    /// WGSL shader read, parse, validation, or missing-pipeline error.
    Shader(String),
    /// Output encoding / ffmpeg failure.
    Encode(String),
    /// Cloud destination upload failure (S3, GCS, Mux, signed URL).
    Upload(String),
    /// HTTP server bind/runtime failure.
    Server(String),
    /// Render aborted cleanly via a cooperative cancellation flag.
    Cancelled,
    /// Filesystem or other I/O error with surrounding context.
    Io {
        context: String,
        source: std::io::Error,
    },
}

impl RenderError {
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        RenderError::Io {
            context: context.into(),
            source,
        }
    }
}

impl fmt::Display for RenderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderError::SpecParse(msg)
            | RenderError::Validation(msg)
            | RenderError::Download(msg)
            | RenderError::Asset(msg)
            | RenderError::Gpu(msg)
            | RenderError::Shader(msg)
            | RenderError::Encode(msg)
            | RenderError::Upload(msg)
            | RenderError::Server(msg) => f.write_str(msg),
            RenderError::Cancelled => f.write_str("Render cancelled"),
            RenderError::Io { context, source } => write!(f, "{context}: {source}"),
        }
    }
}

impl std::error::Error for RenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            RenderError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}
