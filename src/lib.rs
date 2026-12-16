//! # render
//!
//! A headless GPU-accelerated video rendering engine. Reads a declarative JSON
//! or KDL render specification describing compositions of media clips, solid
//! layers, text, effects, transitions, and audio, then uses WebGPU compute
//! shaders to produce the final output image or video.
//!
//! ## Architecture
//!
//! - [`config`] — Render spec schema, shader metadata registry, timeline math, and spec validation.
//! - [`eval`] — Dynamic property evaluation: literals, keyframes with easing, and `evalexpr` math expressions.
//! - [`error`] — Structured [`error::RenderError`] and [`error::Result`] types across the crate.
//! - [`kdl_spec`] — One-way KDL front-end transpiler into canonical spec JSON.
//! - [`layout`] — Stack-based text layout, variable-font shaping/rasterization, and glyph transitions.
//! - [`lut`] — `.cube` (1D/3D) and HALD CLUT parser and GPU strip-atlas builder.
//! - [`video`] — Streaming `ffprobe`/`ffmpeg` video frame decoder for `video` assets.
//! - [`shader_layout`] — WGSL validation and `CustomParams` uniform reflection via `naga`.
//! - [`engine`] — GPU render pipeline: texture management, shader dispatch, and CPU readback.
//! - [`pipeline`] — End-to-end render pipeline (spec → rendered/uploaded output), shared by CLI and server.
//! - [`download`] — Remote HTTP(S) asset fetching with bounded LRU caching.
//! - [`upload`] — Cloud destination uploads (`s3://`, `gs://`, `mux://`, and signed HTTP(S) PUT).
//! - [`serve`] — HTTP server mode: async job queue, worker pool, janitor, and SSE status streaming.

pub mod config;
pub mod download;
pub mod engine;
pub mod error;
pub mod eval;
pub mod kdl_spec;
pub mod layout;
pub mod lut;
pub mod pipeline;
pub mod serve;
pub mod shader_layout;
pub mod upload;
pub mod video;
