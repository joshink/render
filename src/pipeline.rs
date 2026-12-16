//! End-to-end render pipeline, callable as a library.
//!
//! This module owns everything between "a parsed spec" and "an output that
//! exists at its destination": remote-asset fetching, GPU initialisation,
//! resource and shader-pipeline creation, the frame loop (single image or
//! ffmpeg-encoded video), and the final upload for remote destinations.
//!
//! It is used by both the one-shot CLI path and the `serve` HTTP mode, so it
//! reports failures as `Result` values rather than exiting the process, and
//! emits [`Progress`] events through a caller-supplied callback (the server
//! forwards these to SSE subscribers).

use crate::config::*;
use crate::download::{fetch_remote_url_checked, is_http_url};
use crate::engine::{
    CompiledShader, RenderContext, RenderTexture, Timeline, CUSTOM_PARAMS_BUFFER_SIZE,
    UNIFORM_SLAB_SIZE,
};
use crate::error::{RenderError, Result};
use crate::eval::{reset_expression_warnings, sort_value_keyframes};
use crate::shader_layout::{parse_and_validate_wgsl, reflect_custom_params_layout};
use crate::upload::{upload_gcs, upload_mux, upload_s3, upload_signed_url_checked};
use crate::video::{probe_video, ChildGuard, VideoInfo, VideoPool};
use log::{error, info, warn};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

// ─── Public API ───────────────────────────────────────────────────────────────

/// Everything the pipeline needs besides the spec itself. A trimmed-down,
/// CLI-agnostic version of the binary's argument set.
#[derive(Debug, Default, Clone)]
pub struct RenderOptions {
    /// Extra directories to scan for WGSL effect/transition shaders.
    pub include_paths: Vec<std::path::PathBuf>,
    pub aws_key: Option<String>,
    pub aws_secret: Option<String>,
    pub gcs_key: Option<String>,
    pub gcs_secret: Option<String>,
    pub mux_token_id: Option<String>,
    pub mux_token_secret: Option<String>,
    /// When set, debug spot-check frames and review.json are written here.
    /// The directory (and a `frames/` subdir) must already exist.
    pub debug_run_dir: Option<std::path::PathBuf>,
    /// Timestamp (in seconds) rendered for still-image outputs. Defaults to `0.0`.
    pub still_time: f32,
    /// When `true` (default in `render serve`), reject loopback/private/link-local
    /// IP targets for remote asset downloads and signed-URL uploads.
    pub block_private_urls: bool,
    /// Cooperative cancellation flag checked between pipeline stages and before
    /// each frame; when set to `true`, [`render`] returns [`RenderError::Cancelled`].
    pub cancel: Option<Arc<AtomicBool>>,
}

fn check_cancelled(opts: &RenderOptions) -> Result<()> {
    if opts
        .cancel
        .as_ref()
        .is_some_and(|flag| flag.load(Ordering::Relaxed))
    {
        return Err(RenderError::Cancelled);
    }
    Ok(())
}

/// Reflected parameter entry returned by [`list_shaders`].
#[derive(Debug, Clone, Serialize)]
pub struct ShaderParamInfo {
    pub name: String,
    pub wgsl_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<f32>,
}

/// Discoverable shader entry returned by [`list_shaders`].
#[derive(Debug, Clone, Serialize)]
pub struct ShaderCatalogEntry {
    pub id: String,
    pub kind: &'static str,
    pub path: String,
    pub has_metadata: bool,
    pub params: Vec<ShaderParamInfo>,
}

/// Infers whether a WGSL source file is a transition shader based on its path
/// and source signatures (`TransitionEngineParams` / `tex_to`).
fn infer_is_transition(path: &std::path::Path, src: &str) -> bool {
    path.components().any(|c| c.as_os_str() == "transitions")
        || src.contains("TransitionEngineParams")
        || src.contains("tex_to")
}

/// Scans `library/effects/` and `library/transitions/`, returning `(path, is_transition)`.
fn discover_library_shaders(lib_path: &std::path::Path) -> Vec<(PathBuf, bool)> {
    let mut out = Vec::new();
    let mut effects = Vec::new();
    collect_wgsl_files(&lib_path.join("effects"), &mut effects);
    out.extend(effects.into_iter().map(|p| (p, false)));

    let mut transitions = Vec::new();
    collect_wgsl_files(&lib_path.join("transitions"), &mut transitions);
    out.extend(transitions.into_iter().map(|p| (p, true)));
    out
}

/// Scans `library/effects/`, `library/transitions/`, and any extra
/// `include_paths`, reflecting each shader's parameters via `naga` plus any
/// embedded `EFFECTS_METADATA` / `TRANSITION_METADATA` defaults.
pub fn list_shaders(include_paths: &[PathBuf]) -> Result<Vec<ShaderCatalogEntry>> {
    let lib_path = get_library_path();
    let mut files: Vec<(PathBuf, Option<bool>)> = discover_library_shaders(&lib_path)
        .into_iter()
        .map(|(p, is_tr)| (p, Some(is_tr)))
        .collect();

    let mut extra_files = Vec::new();
    for dir in include_paths {
        collect_wgsl_files(dir, &mut extra_files);
    }
    files.extend(extra_files.into_iter().map(|p| (p, None)));

    let mut by_key: HashMap<(String, &'static str), ShaderCatalogEntry> = HashMap::new();

    for (path, forced_is_tr) in files {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string();
        let src = std::fs::read_to_string(&path)
            .map_err(|e| RenderError::io(format!("Failed to read shader {:?}", path), e))?;

        let effect_meta =
            extract_metadata(&src).and_then(|s| serde_json::from_str::<EffectMetadata>(&s).ok());
        let transition_meta = extract_transition_metadata(&src)
            .and_then(|s| serde_json::from_str::<TransitionMetadata>(&s).ok());

        let is_tr = forced_is_tr
            .unwrap_or_else(|| transition_meta.is_some() || infer_is_transition(&path, &src));

        let id = transition_meta
            .as_ref()
            .map(|m| m.transition_type.clone())
            .or_else(|| effect_meta.as_ref().map(|m| m.effect_type.clone()))
            .unwrap_or(stem);

        let params_meta = transition_meta
            .as_ref()
            .map(|m| m.params.as_slice())
            .or_else(|| effect_meta.as_ref().map(|m| m.params.as_slice()));

        let module = parse_and_validate_wgsl(&id, &src)?;
        let binding = if is_tr { 4 } else { 3 };
        let layout = reflect_custom_params_layout(
            &id,
            &module,
            binding,
            CUSTOM_PARAMS_BUFFER_SIZE as usize,
        )?;

        let mut params = Vec::new();
        if let Some(layout) = layout {
            for field in layout.fields {
                let meta = params_meta.and_then(|list| {
                    list.iter()
                        .find(|m| m.target_name() == field.name || m.name == field.name)
                });
                let (name, wgsl_type, default) = if let Some(m) = meta {
                    let ty = if m.param_type == "lut" || m.param_type == "depth_map" {
                        format!("asset({})", m.param_type)
                    } else {
                        uniform_kind_name(field.kind).to_string()
                    };
                    (m.name.clone(), ty, Some(m.default))
                } else {
                    (field.name, uniform_kind_name(field.kind).to_string(), None)
                };
                params.push(ShaderParamInfo {
                    name,
                    wgsl_type,
                    default,
                });
            }
        }

        let kind = if is_tr { "transition" } else { "effect" };
        let entry = ShaderCatalogEntry {
            id: id.clone(),
            kind,
            path: path.to_string_lossy().into_owned(),
            has_metadata: params_meta.is_some(),
            params,
        };
        by_key.insert((id, kind), entry);
    }

    let mut entries: Vec<ShaderCatalogEntry> = by_key.into_values().collect();
    entries.sort_by(|a, b| a.kind.cmp(b.kind).then_with(|| a.id.cmp(&b.id)));
    Ok(entries)
}

fn uniform_kind_name(kind: crate::shader_layout::UniformFieldKind) -> &'static str {
    use crate::shader_layout::UniformFieldKind;
    match kind {
        UniformFieldKind::F32 => "f32",
        UniformFieldKind::I32 => "i32",
        UniformFieldKind::U32 => "u32",
        UniformFieldKind::Vec2F32 => "vec2<f32>",
        UniformFieldKind::Vec3F32 => "vec3<f32>",
        UniformFieldKind::Vec4F32 => "vec4<f32>",
    }
}

/// Coarse pipeline stage notifications, emitted in order. `Rendering` fires
/// once per frame for video outputs, so consumers that persist or transmit
/// events should be comfortable with high frequency (SSE consumers get them
/// coalesced through a `watch` channel).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum Progress {
    FetchingAssets,
    LoadingAssets,
    InitializingGpu,
    CompilingShaders,
    Rendering { frame: u32, total_frames: u32 },
    Uploading,
}

/// Successful pipeline result.
pub struct RenderOutcome {
    /// Where the output ended up: the local path, the remote URI, or — for
    /// `mux://` destinations — the Mux asset id (`upload:<id>` if the asset
    /// id was not yet assigned).
    pub output: String,
    pub timings: PerformanceTimings,
}

pub struct PerformanceTimings {
    /// End-to-end duration of `pipeline::render`. The CLI overwrites this
    /// with the full process duration before printing.
    pub total: std::time::Duration,
    /// Spec parse time — only known to callers that load the spec themselves
    /// (the CLI); `pipeline::render` receives an already-parsed spec, so it
    /// leaves this `None` and the profile omits the line.
    pub spec_load: Option<std::time::Duration>,
    pub img_load: std::time::Duration,
    pub gpu_init: std::time::Duration,
    pub resources: std::time::Duration,
    pub pipeline: std::time::Duration,
    pub render: std::time::Duration,
    pub save: std::time::Duration,
}

pub fn print_performance_profile(t: &PerformanceTimings) {
    info!("================ Performance Profile ================");
    info!("Total Duration:       {:?}", t.total);
    if let Some(spec_load) = t.spec_load {
        info!("- Config parsing:      {:?}", spec_load);
    }
    info!("- Input asset load:   {:?}", t.img_load);
    info!("- GPU Init:           {:?}", t.gpu_init);
    info!("- Resources creation: {:?}", t.resources);
    info!("- Shader compilation: {:?}", t.pipeline);
    info!("- Rendering loop:     {:?}", t.render);
    info!("- Output saving/enc:  {:?}", t.save);
    info!("=====================================================");
}

// ─── Spec loading helpers ─────────────────────────────────────────────────────

/// Parses raw spec source into spec JSON, transpiling KDL when `is_kdl`.
/// Shared by [`load_spec_file`] (which dispatches on file extension) and the
/// HTTP server (which dispatches on `Content-Type`) so the two entry points
/// can never drift apart in what they accept.
pub fn spec_json_from_str(src: &str, is_kdl: bool) -> Result<serde_json::Value> {
    if is_kdl {
        crate::kdl_spec::kdl_to_spec_json(src)
            .map_err(|e| RenderError::SpecParse(format!("Invalid KDL spec:\n{}", e)))
    } else {
        serde_json::from_str(src)
            .map_err(|e| RenderError::SpecParse(format!("Invalid JSON spec: {}", e)))
    }
}

/// Reads a spec file from disk, transpiling `.kdl` sources to spec JSON.
pub fn load_spec_file(path: &std::path::Path) -> Result<serde_json::Value> {
    let is_kdl = path
        .extension()
        .map(|e| e.eq_ignore_ascii_case("kdl"))
        .unwrap_or(false);
    let src = std::fs::read_to_string(path)
        .map_err(|e| RenderError::io(format!("Failed to read spec file {:?}", path), e))?;
    spec_json_from_str(&src, is_kdl)
        .map_err(|e| RenderError::SpecParse(format!("Error in spec {:?}: {}", path, e)))
}

/// Applies a dotted-path override (e.g. `composition.width = 1920`) onto the
/// raw spec JSON, creating intermediate objects as needed. The value string is
/// coerced to number/bool/null where it parses as one.
pub fn apply_override(json: &mut serde_json::Value, path: &str, value_str: &str) -> Result<()> {
    let json_val = if let Ok(n) = value_str.parse::<i64>() {
        serde_json::Value::Number(n.into())
    } else if let Ok(f) = value_str.parse::<f64>() {
        if let Some(num) = serde_json::Number::from_f64(f) {
            serde_json::Value::Number(num)
        } else {
            serde_json::Value::String(value_str.to_string())
        }
    } else if value_str == "true" {
        serde_json::Value::Bool(true)
    } else if value_str == "false" {
        serde_json::Value::Bool(false)
    } else if value_str == "null" {
        serde_json::Value::Null
    } else {
        let s = if (value_str.starts_with('"') && value_str.ends_with('"'))
            || (value_str.starts_with('\'') && value_str.ends_with('\''))
        {
            &value_str[1..value_str.len() - 1]
        } else {
            value_str
        };
        serde_json::Value::String(s.to_string())
    };

    let parts: Vec<&str> = path.split('.').collect();
    if parts.is_empty() {
        return Err(RenderError::SpecParse("Empty override path".to_string()));
    }

    let mut current = json;
    for (i, &part) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            if !current.is_object() {
                *current = serde_json::Value::Object(serde_json::Map::new());
            }
            if let Some(map) = current.as_object_mut() {
                map.insert(part.to_string(), json_val);
                return Ok(());
            } else {
                return Err(RenderError::SpecParse(
                    "Failed to convert value to object".to_string(),
                ));
            }
        } else {
            if !current.is_object() {
                *current = serde_json::Value::Object(serde_json::Map::new());
            }
            let map = current.as_object_mut().unwrap();
            if !map.contains_key(part) || !map.get(part).unwrap().is_object() {
                map.insert(
                    part.to_string(),
                    serde_json::Value::Object(serde_json::Map::new()),
                );
            }
            current = map.get_mut(part).unwrap();
        }
    }
    Ok(())
}

/// Sorts keyframes, deserializes the raw spec JSON into a [`RenderSpec`], and
/// validates composition settings, encode settings, and every cross-reference.
pub fn finalize_spec(mut spec_value: serde_json::Value) -> Result<RenderSpec> {
    sort_value_keyframes(&mut spec_value);
    let spec: RenderSpec = serde_json::from_value(spec_value)
        .map_err(|e| RenderError::SpecParse(format!("Invalid render spec: {}", e)))?;
    spec.validate()?;
    Ok(spec)
}

// ─── Path resolution ──────────────────────────────────────────────────────────

/// Resolves the absolute or relative path to the `library/` folder.
/// Checks RENDER_LIBRARY_PATH environment variable first, then fallback directories.
pub fn get_library_path() -> std::path::PathBuf {
    // 1. Check environment variable
    if let Ok(path_str) = std::env::var("RENDER_LIBRARY_PATH") {
        let env_path = std::path::PathBuf::from(path_str);
        if env_path.exists() && env_path.is_dir() {
            return env_path;
        }
    }

    // 2. Check current working directory ./library
    let cwd_lib = std::path::Path::new("library");
    if cwd_lib.exists() && cwd_lib.is_dir() && cwd_lib.join("compositor.wgsl").exists() {
        return cwd_lib.to_path_buf();
    }

    // 3. Check relative to executable path (walking up parent directories)
    if let Ok(exe_path) = std::env::current_exe() {
        let mut dir = exe_path.parent();
        while let Some(parent) = dir {
            let lib_path = parent.join("library");
            if lib_path.exists() && lib_path.is_dir() && lib_path.join("compositor.wgsl").exists() {
                return lib_path;
            }
            dir = parent.parent();
        }
    }

    // Fallback to relative path in current directory
    std::path::PathBuf::from("library")
}

/// Resolves a resource path relative to the library directory if it does not exist at CWD.
pub fn resolve_asset_path(path: &str) -> std::path::PathBuf {
    let raw_path = std::path::PathBuf::from(path);
    if raw_path.exists() {
        return raw_path;
    }

    let lib_path = get_library_path();

    // Try relative to library path
    let try_lib = lib_path.join(path);
    if try_lib.exists() {
        return try_lib;
    }

    // If path starts with "library/", strip it and join with lib_path
    if let Some(stripped) = path.strip_prefix("library/") {
        let try_stripped = lib_path.join(stripped);
        if try_stripped.exists() {
            return try_stripped;
        }
    }

    // If path starts with "fonts/", strip it and join with lib_path/fonts/
    if let Some(stripped) = path.strip_prefix("fonts/") {
        let try_font = lib_path.join("fonts").join(stripped);
        if try_font.exists() {
            return try_font;
        }
    }

    // Default to the original path
    raw_path
}

// ─── Remote asset fetching ────────────────────────────────────────────────────

/// Downloads any `http(s)://` asset paths in the spec to local cache files,
/// rewriting the spec paths in place.
pub fn fetch_remote_assets(spec: &mut RenderSpec) -> Result<()> {
    fetch_remote_assets_checked(spec, false, None)
}

fn fetch_remote_assets_checked(
    spec: &mut RenderSpec,
    block_private_urls: bool,
    cancel: Option<&Arc<AtomicBool>>,
) -> Result<()> {
    for (asset_id, asset) in &mut spec.assets {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(RenderError::Cancelled);
        }
        let kind = asset.kind_name();
        let path = asset.path_mut();
        if is_http_url(path) {
            info!(
                "Fetching remote {} asset '{}' from URL: {}",
                kind, asset_id, path
            );
            *path = fetch_remote_url_checked(path, block_private_urls).map_err(|e| {
                RenderError::Download(format!(
                    "Failed to fetch remote {} asset '{}': {}",
                    kind, asset_id, e
                ))
            })?;
        }
    }
    Ok(())
}

// ─── Asset loading ────────────────────────────────────────────────────────────

fn load_asset_images(spec: &RenderSpec) -> Result<HashMap<String, image::RgbaImage>> {
    let mut cpu_images: HashMap<String, image::RgbaImage> = HashMap::new();
    for (asset_id, asset) in &spec.assets {
        match asset {
            Asset::Image { path } => {
                let resolved = resolve_asset_path(path);
                let img = image::open(&resolved).map_err(|e| {
                    RenderError::Asset(format!(
                        "Failed to load asset '{}' from {:?}: {}",
                        asset_id, resolved, e
                    ))
                })?;
                let img = img.to_rgba8();
                info!(
                    "Loaded asset '{}' from {:?} ({}x{})",
                    asset_id,
                    resolved,
                    img.width(),
                    img.height()
                );
                cpu_images.insert(asset_id.clone(), img);
            }
            Asset::Lut { path } => {
                let resolved = resolve_asset_path(path);
                let atlas = crate::lut::load_lut_atlas(&resolved).map_err(|e| {
                    RenderError::Asset(format!("Failed to load LUT asset '{}': {}", asset_id, e))
                })?;
                info!(
                    "Loaded LUT asset '{}' from {:?} (atlas {}x{})",
                    asset_id,
                    resolved,
                    atlas.width(),
                    atlas.height()
                );
                cpu_images.insert(asset_id.clone(), atlas);
            }
            _ => {}
        }
    }
    Ok(cpu_images)
}

/// Collects asset IDs referenced inside a parameter map (e.g. `depth_map`).
fn collect_param_asset_refs(
    params: &HashMap<String, serde_json::Value>,
    assets: &HashMap<String, Asset>,
    out: &mut HashSet<String>,
) {
    for val in params.values() {
        if let Some(s) = val.as_str() {
            if assets.contains_key(s) {
                out.insert(s.to_string());
            }
        }
    }
}

/// Probes every visually referenced `Asset::Video` via `ffprobe` so the engine
/// knows its display dimensions up front and can allocate matching GPU textures.
/// Video assets referenced exclusively by `audio_tracks` are skipped.
fn probe_video_assets(spec: &RenderSpec) -> Result<HashMap<String, VideoInfo>> {
    let mut visually_referenced: HashSet<String> = HashSet::new();
    for track in &spec.tracks {
        for clip in &track.clips {
            if let Some(ref asset_id) = clip.asset {
                visually_referenced.insert(asset_id.clone());
            }
            if let Some(ref params) = clip.params {
                collect_param_asset_refs(params, &spec.assets, &mut visually_referenced);
            }
            for effect in &clip.effects {
                if let Some(ref params) = effect.params {
                    collect_param_asset_refs(params, &spec.assets, &mut visually_referenced);
                }
            }
        }
    }
    if let Some(ref presets) = spec.presets {
        for preset in presets {
            for filter in &preset.filters {
                if let Some(ref params) = filter.params {
                    collect_param_asset_refs(params, &spec.assets, &mut visually_referenced);
                }
            }
        }
    }

    let mut videos = HashMap::new();
    for (asset_id, asset) in &spec.assets {
        if let Asset::Video { path } = asset {
            if !visually_referenced.contains(asset_id) {
                continue;
            }
            let resolved = resolve_asset_path(path);
            let info = probe_video(&resolved)?;
            info!(
                "Probed video asset '{}' from {:?} ({}x{}, duration: {:?}s)",
                asset_id, resolved, info.width, info.height, info.duration_secs
            );
            videos.insert(asset_id.clone(), info);
        }
    }
    Ok(videos)
}

fn load_font_assets(spec: &RenderSpec) -> Result<HashMap<String, Vec<u8>>> {
    let mut font_assets = HashMap::new();
    for (asset_id, asset) in &spec.assets {
        if let Asset::Font { path, .. } = asset {
            let resolved_path = resolve_asset_path(path);
            let bytes = std::fs::read(&resolved_path).map_err(|e| {
                RenderError::io(
                    format!(
                        "Failed to read font asset '{}' from {:?}",
                        asset_id, resolved_path
                    ),
                    e,
                )
            })?;
            if swash::FontRef::from_index(&bytes, 0).is_none() {
                return Err(RenderError::Asset(format!(
                    "Font asset '{}' ({:?}) is not a parseable font file",
                    asset_id, resolved_path
                )));
            }
            info!("Loaded font asset '{}' from {:?}", asset_id, resolved_path);
            font_assets.insert(asset_id.clone(), bytes);
        }
    }
    Ok(font_assets)
}

// ─── GPU initialisation & per-thread pipeline cache ──────────────────────────

/// One thread's cached GPU handle — `(device, queue, adapter_name)` — shared
/// across the renders that thread runs.
type GpuHandle = (Arc<wgpu::Device>, Arc<wgpu::Queue>, String);

/// Cached built-in library shader (pipeline + reflected layout + metadata).
#[derive(Clone)]
struct CachedLibraryShader {
    compiled: CompiledShader,
    effect_meta: Option<EffectMetadata>,
    transition_meta: Option<TransitionMetadata>,
}

/// Per-thread GPU device, reusable bind-group/pipeline layouts, and compiled
/// built-in shader cache. Keeping the shader cache inside `GpuState` guarantees
/// that [`invalidate_gpu_cache`] drops stale pipelines atomically whenever a
/// device is lost.
struct GpuState {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    adapter_name: String,
    compositor_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    compositor_pipeline_layout: wgpu::PipelineLayout,
    effect_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    effect_pipeline_layout: wgpu::PipelineLayout,
    transition_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    transition_pipeline_layout: wgpu::PipelineLayout,
    compositor_pipelines: HashMap<PathBuf, Arc<wgpu::ComputePipeline>>,
    library_shaders: HashMap<(PathBuf, bool), CachedLibraryShader>,
}

thread_local! {
    /// Per-thread GPU state cache. Adapter discovery, device creation, and
    /// Metal/Vulkan shader compilation cost seconds, so each worker thread
    /// initialises once and reuses its device, layouts, and compiled built-in
    /// library pipelines across jobs. The cache is per-thread rather than
    /// per-process because a `wgpu::Device` poisoned by one worker's device
    /// loss must not take down its siblings.
    ///
    /// `ManuallyDrop` keeps the TLS destructor from dropping the device at
    /// thread exit: wgpu's teardown touches other thread-locals that may
    /// already be destroyed by then, which panics and aborts the process.
    /// The handle is intentionally leaked at thread exit; explicit cleanup
    /// goes through [`invalidate_gpu_cache`].
    static GPU_CACHE: std::cell::RefCell<Option<std::mem::ManuallyDrop<GpuState>>> =
        const { std::cell::RefCell::new(None) };
}

/// Drops this thread's cached GPU device and compiled shader pipelines so the
/// next render re-initialises from scratch. Call after a failed or panicked
/// render: device loss is the most common cause, and a lost device fails every
/// subsequent submission.
pub fn invalidate_gpu_cache() {
    GPU_CACHE.with(|cache| {
        if let Some(state) = cache.borrow_mut().take() {
            drop(std::mem::ManuallyDrop::into_inner(state));
        }
    });
}

/// Runs `f` with a mutable reference to this thread's cached [`GpuState`],
/// initialising the GPU on first use.
fn with_gpu_state_mut<R>(f: impl FnOnce(&mut GpuState) -> Result<R>) -> Result<R> {
    GPU_CACHE.with(|cache| {
        let mut guard = cache.borrow_mut();
        if guard.is_none() {
            let state = init_gpu()?;
            *guard = Some(std::mem::ManuallyDrop::new(state));
        }
        let state = guard.as_mut().expect("initialized above");
        f(state)
    })
}

/// Returns this thread's cached GPU device, initialising it on first use.
fn acquire_gpu() -> Result<GpuHandle> {
    with_gpu_state_mut(|state| {
        Ok((
            Arc::clone(&state.device),
            Arc::clone(&state.queue),
            state.adapter_name.clone(),
        ))
    })
}

/// Creates the wgpu instance, selects a high-performance adapter, opens the
/// device + queue, and creates the shared bind-group and pipeline layouts.
fn init_gpu() -> Result<GpuState> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::all(),
        ..Default::default()
    });

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        compatible_surface: None,
        force_fallback_adapter: false,
    }))
    .ok_or_else(|| RenderError::Gpu("Failed to find an appropriate GPU adapter".to_string()))?;

    let adapter_name = adapter.get_info().name.clone();

    let (device, queue) = pollster::block_on(adapter.request_device(
        &wgpu::DeviceDescriptor {
            label: None,
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default(),
            memory_hints: wgpu::MemoryHints::default(),
        },
        None,
    ))
    .map_err(|e| RenderError::Gpu(format!("Failed to create GPU device: {}", e)))?;

    // Bindings: 0 = canvas (input), 1 = clip media texture, 2 = output,
    // 3 = CompositorParams uniform. Must match compositor.wgsl.
    let compositor_bind_group_layout = Arc::new(device.create_bind_group_layout(
        &wgpu::BindGroupLayoutDescriptor {
            label: Some("Compositor Bind Group Layout"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                storage_texture_entry(2),
                uniform_entry(3),
            ],
        },
    ));
    let compositor_pipeline_layout =
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Compositor Pipeline Layout"),
            bind_group_layouts: &[&compositor_bind_group_layout],
            push_constant_ranges: &[],
        });

    // Bindings: 0 = input, 1 = output, 2 = EngineParams uniform,
    // 3 = CustomParams uniform, 4 = depth map, 5 = feedback in,
    // 6 = feedback out, 7 = LUT atlas. Must match the effect-shader contract
    // (see SPEC.md §7). Unused texture slots are bound to the transparent
    // fallback texture.
    let effect_bind_group_layout = Arc::new(device.create_bind_group_layout(
        &wgpu::BindGroupLayoutDescriptor {
            label: Some("Effect Bind Group Layout"),
            entries: &[
                texture_entry(0),
                storage_texture_entry(1),
                uniform_entry(2),
                uniform_entry(3),
                texture_entry(4),
                texture_entry(5),
                storage_texture_entry(6),
                texture_entry(7),
            ],
        },
    ));
    let effect_pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("Effect Pipeline Layout"),
        bind_group_layouts: &[&effect_bind_group_layout],
        push_constant_ranges: &[],
    });

    // Bindings: 0 = "from" clip texture, 1 = "to" clip texture, 2 = output,
    // 3 = TransitionEngineParams uniform, 4 = custom params uniform. Must
    // match the transition-shader contract.
    let transition_bind_group_layout = Arc::new(device.create_bind_group_layout(
        &wgpu::BindGroupLayoutDescriptor {
            label: Some("Transition Bind Group Layout"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                storage_texture_entry(2),
                uniform_entry(3),
                uniform_entry(4),
            ],
        },
    ));
    let transition_pipeline_layout =
        device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("Transition Pipeline Layout"),
            bind_group_layouts: &[&transition_bind_group_layout],
            push_constant_ranges: &[],
        });

    Ok(GpuState {
        device: Arc::new(device),
        queue: Arc::new(queue),
        adapter_name,
        compositor_bind_group_layout,
        compositor_pipeline_layout,
        effect_bind_group_layout,
        effect_pipeline_layout,
        transition_bind_group_layout,
        transition_pipeline_layout,
        compositor_pipelines: HashMap::new(),
        library_shaders: HashMap::new(),
    })
}

// ─── GPU resources ────────────────────────────────────────────────────────────

struct GpuResources {
    texture_a: RenderTexture,
    texture_b: RenderTexture,
    texture_c: RenderTexture,
    texture_d: RenderTexture,
    clip_scratch_a: RenderTexture,
    clip_scratch_b: RenderTexture,
    feedback_texture_a: RenderTexture,
    feedback_texture_b: RenderTexture,
    text_scratch_texture: RenderTexture,
    transparent_texture: RenderTexture,
    uniform_buffer: wgpu::Buffer,
    uniform_buffer_size: usize,
    uniform_alignment: usize,
    readback_buffer: wgpu::Buffer,
    bytes_per_row: u32,
    texture_size: wgpu::Extent3d,
}

fn create_gpu_resources(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    spec: &RenderSpec,
) -> GpuResources {
    let texture_size = wgpu::Extent3d {
        width: spec.composition.width,
        height: spec.composition.height,
        depth_or_array_layers: 1,
    };

    let texture_desc = wgpu::TextureDescriptor {
        size: texture_size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_SRC
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::RENDER_ATTACHMENT,
        label: Some("Ping/Pong Texture"),
        view_formats: &[],
    };

    let texture_a = RenderTexture::new(device.create_texture(&texture_desc));
    let texture_b = RenderTexture::new(device.create_texture(&texture_desc));
    let texture_c = RenderTexture::new(device.create_texture(&texture_desc));
    let texture_d = RenderTexture::new(device.create_texture(&texture_desc));
    let clip_scratch_a = RenderTexture::new(device.create_texture(&texture_desc));
    let clip_scratch_b = RenderTexture::new(device.create_texture(&texture_desc));
    let feedback_texture_a = RenderTexture::new(device.create_texture(&texture_desc));
    let feedback_texture_b = RenderTexture::new(device.create_texture(&texture_desc));
    let text_scratch_texture_desc = wgpu::TextureDescriptor {
        label: Some("Text Scratch Texture"),
        ..texture_desc
    };
    let text_scratch_texture =
        RenderTexture::new(device.create_texture(&text_scratch_texture_desc));

    // Clear feedback textures to transparent black
    {
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("Clear Feedback Textures"),
        });
        for tex in &[&feedback_texture_a, &feedback_texture_b] {
            let _render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Clear Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &tex.view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        queue.submit(Some(encoder.finish()));
    }

    let transparent_texture = RenderTexture::new(device.create_texture(&wgpu::TextureDescriptor {
        label: Some("Transparent Asset Texture"),
        size: wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    }));
    queue.write_texture(
        wgpu::ImageCopyTexture {
            texture: &transparent_texture.texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &[0, 0, 0, 0],
        wgpu::ImageDataLayout {
            offset: 0,
            bytes_per_row: Some(4),
            rows_per_image: Some(1),
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );

    let bytes_per_pixel = 4;
    let bytes_per_row = (spec.composition.width * bytes_per_pixel + 255) & !255;

    let readback_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Readback Buffer"),
        size: (bytes_per_row * spec.composition.height) as u64,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let uniform_alignment = device.limits().min_uniform_buffer_offset_alignment.max(256) as usize;
    let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("Dynamic Uniform Slab Buffer"),
        size: UNIFORM_SLAB_SIZE,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    GpuResources {
        texture_a,
        texture_b,
        texture_c,
        texture_d,
        clip_scratch_a,
        clip_scratch_b,
        feedback_texture_a,
        feedback_texture_b,
        transparent_texture,
        text_scratch_texture,
        uniform_buffer,
        uniform_buffer_size: UNIFORM_SLAB_SIZE as usize,
        uniform_alignment,
        readback_buffer,
        bytes_per_row,
        texture_size,
    }
}

// ─── Shader pipeline compilation ──────────────────────────────────────────────

struct PipelineSet {
    compositor_pipeline: Arc<wgpu::ComputePipeline>,
    compositor_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    effect_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    transition_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    custom_shader_pipelines: HashMap<String, CompiledShader>,
    /// All discoverable shader IDs (library + spec/include) so missing-shader
    /// errors still report the complete catalog even with lazy compilation.
    known_shader_ids: Vec<String>,
    /// Metadata extracted from the shaders compiled above, scoped to this
    /// render so concurrent jobs can't observe each other's registrations.
    registry: ShaderRegistry,
}

fn collect_wgsl_files(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    if dir.exists() {
        if dir.is_file() {
            if dir.extension().is_some_and(|ext| ext == "wgsl") {
                out.push(dir.to_path_buf());
            }
        } else if dir.is_dir() {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_file() && path.extension().is_some_and(|ext| ext == "wgsl") {
                        out.push(path);
                    }
                }
            }
        }
    }
}

/// Bind-group layout entry for a sampled (non-filterable) 2D texture.
fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: false },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

/// Bind-group layout entry for a write-only RGBA8 storage texture.
fn storage_texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::StorageTexture {
            access: wgpu::StorageTextureAccess::WriteOnly,
            format: wgpu::TextureFormat::Rgba8Unorm,
            view_dimension: wgpu::TextureViewDimension::D2,
        },
        count: None,
    }
}

/// Bind-group layout entry for a uniform buffer with dynamic offset so
/// multiple passes in a frame share one slab buffer and one `CommandEncoder`.
fn uniform_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: true,
            min_binding_size: None,
        },
        count: None,
    }
}

/// Compiles an already-validated WGSL source string into a compute pipeline
/// (entry point `main`) with the given pipeline layout.
fn compile_compute(
    device: &wgpu::Device,
    label: &str,
    source: &str,
    layout: &wgpu::PipelineLayout,
) -> Arc<wgpu::ComputePipeline> {
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some(label),
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    Arc::new(
        device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            module: &module,
            entry_point: "main",
            cache: None,
            compilation_options: wgpu::PipelineCompilationOptions::default(),
        }),
    )
}

/// Validates a custom effect/transition WGSL source via `naga`, reflects its
/// `CustomParams` uniform struct layout, parses any embedded metadata header,
/// and compiles its `wgpu::ComputePipeline`.
fn compile_shader_source(
    gpu: &GpuState,
    label: &str,
    source: &str,
    is_transition: bool,
) -> Result<CachedLibraryShader> {
    let module = parse_and_validate_wgsl(label, source)?;
    let custom_binding = if is_transition { 4 } else { 3 };
    let reflected_layout = reflect_custom_params_layout(
        label,
        &module,
        custom_binding,
        CUSTOM_PARAMS_BUFFER_SIZE as usize,
    )?;

    let mut effect_meta = None;
    let mut transition_meta = None;
    let mut params_meta = None;

    if let Some(meta_str) = extract_transition_metadata(source) {
        let meta: TransitionMetadata = serde_json::from_str(&meta_str).map_err(|e| {
            RenderError::Shader(format!(
                "Failed to parse TRANSITION_METADATA in shader '{}': {}",
                label, e
            ))
        })?;
        params_meta = Some(meta.params.clone());
        transition_meta = Some(meta);
    } else if let Some(meta_str) = extract_metadata(source) {
        let meta: EffectMetadata = serde_json::from_str(&meta_str).map_err(|e| {
            RenderError::Shader(format!(
                "Failed to parse EFFECTS_METADATA in shader '{}': {}",
                label, e
            ))
        })?;
        params_meta = Some(meta.params.clone());
        effect_meta = Some(meta);
    }

    let pipeline_layout = if is_transition {
        &gpu.transition_pipeline_layout
    } else {
        &gpu.effect_pipeline_layout
    };
    let pipeline = compile_compute(&gpu.device, label, source, pipeline_layout);

    Ok(CachedLibraryShader {
        compiled: CompiledShader {
            pipeline,
            layout: reflected_layout,
            params_meta,
        },
        effect_meta,
        transition_meta,
    })
}

fn register_shader_metadata(
    registry: &mut ShaderRegistry,
    shader_id: &str,
    entry: &CachedLibraryShader,
) {
    if let Some(ref meta) = entry.effect_meta {
        if meta.effect_type != shader_id {
            let mut aliased = meta.clone();
            aliased.effect_type = shader_id.to_string();
            registry.register_effect(aliased);
        }
        registry.register_effect(meta.clone());
    }
    if let Some(ref meta) = entry.transition_meta {
        if meta.transition_type != shader_id {
            let mut aliased = meta.clone();
            aliased.transition_type = shader_id.to_string();
            registry.register_transition(aliased);
        }
        registry.register_transition(meta.clone());
    }
}

/// Lazily compiles only the shaders required by `spec`, reusing per-thread
/// cached pipelines for `compositor.wgsl` and built-in `library/` shaders.
///
/// Precedence when resolving a shader id:
/// 1. Spec-declared `Asset::Shader` (compiled per-render, never shared).
/// 2. `--include` directories/files (compiled per-render, never shared).
/// 3. Built-in `library/effects/` and `library/transitions/` (compiled once
///    per worker thread and cached across renders).
fn compile_pipelines(spec: &RenderSpec, include_paths: &[PathBuf]) -> Result<PipelineSet> {
    with_gpu_state_mut(|gpu| {
        let mut registry = ShaderRegistry::default();
        let lib_path = get_library_path();
        let compositor_path = lib_path.join("compositor.wgsl");

        let mut cache_hits = 0usize;
        let mut newly_compiled = 0usize;

        // 1. Compositor pipeline (cached per compositor path).
        let compositor_pipeline = if let Some(cached) =
            gpu.compositor_pipelines.get(&compositor_path)
        {
            cache_hits += 1;
            Arc::clone(cached)
        } else {
            let compositor_shader_str = std::fs::read_to_string(&compositor_path).map_err(|e| {
                RenderError::io(
                    format!("Failed to read compositor.wgsl from {:?}", compositor_path),
                    e,
                )
            })?;
            parse_and_validate_wgsl("compositor.wgsl", &compositor_shader_str)?;
            let pipeline = compile_compute(
                &gpu.device,
                "Compositor Pipeline",
                &compositor_shader_str,
                &gpu.compositor_pipeline_layout,
            );
            gpu.compositor_pipelines
                .insert(compositor_path, Arc::clone(&pipeline));
            newly_compiled += 1;
            pipeline
        };

        // 2. Determine exactly which custom/library shader IDs this spec uses.
        let required_ids: HashSet<String> = spec
            .collect_required_shader_ids()
            .into_iter()
            .map(|(_, id)| id)
            .collect();

        let mut transition_shaders: HashSet<String> = HashSet::new();
        for track in &spec.tracks {
            for tr in &track.transitions {
                if let Some(ref sh) = tr.shader {
                    transition_shaders.insert(sh.clone());
                } else {
                    transition_shaders.insert(tr.transition_type.clone());
                }
            }
        }

        // Index library shaders cheaply by filename stem (no file reads yet).
        let mut library_index: HashMap<String, (PathBuf, bool)> = HashMap::new();
        for (path, is_tr) in discover_library_shaders(&lib_path) {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                library_index.insert(stem.to_string(), (path, is_tr));
            }
        }

        let mut custom_shader_pipelines: HashMap<String, CompiledShader> = HashMap::new();

        // 3a. Spec-declared `Asset::Shader` entries referenced by the spec.
        for (asset_id, asset) in &spec.assets {
            if let Asset::Shader { path } = asset {
                if !required_ids.contains(asset_id) {
                    continue;
                }
                let resolved_path = resolve_asset_path(path);
                let shader_str = std::fs::read_to_string(&resolved_path).map_err(|e| {
                    RenderError::io(format!("Failed to read shader {:?}", resolved_path), e)
                })?;
                let is_tr = transition_shaders.contains(asset_id)
                    || infer_is_transition(&resolved_path, &shader_str);
                let entry = compile_shader_source(gpu, asset_id, &shader_str, is_tr)?;
                register_shader_metadata(&mut registry, asset_id, &entry);
                custom_shader_pipelines.insert(asset_id.clone(), entry.compiled);
                newly_compiled += 1;
                info!(
                    "Compiled spec-declared {} shader pipeline: {}",
                    if is_tr { "transition" } else { "effect" },
                    asset_id
                );
            }
        }

        // 3b. User `--include` shader paths (only scanned when provided).
        if !include_paths.is_empty() {
            let mut include_files = Vec::new();
            for path in include_paths {
                collect_wgsl_files(path, &mut include_files);
            }
            for file_path in include_files {
                let file_stem = file_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_string();
                let shader_str = match std::fs::read_to_string(&file_path) {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!("Failed to read include shader {:?}: {}", file_path, e);
                        continue;
                    }
                };
                let key = extract_transition_metadata(&shader_str)
                    .and_then(|s| serde_json::from_str::<TransitionMetadata>(&s).ok())
                    .map(|m| m.transition_type)
                    .or_else(|| {
                        extract_metadata(&shader_str)
                            .and_then(|s| serde_json::from_str::<EffectMetadata>(&s).ok())
                            .map(|m| m.effect_type)
                    })
                    .unwrap_or(file_stem);

                if !required_ids.contains(&key) || custom_shader_pipelines.contains_key(&key) {
                    continue;
                }
                let is_tr = transition_shaders.contains(&key)
                    || infer_is_transition(&file_path, &shader_str);
                let entry = compile_shader_source(gpu, &key, &shader_str, is_tr)?;
                register_shader_metadata(&mut registry, &key, &entry);
                custom_shader_pipelines.insert(key, entry.compiled);
                newly_compiled += 1;
            }
        }

        // 3c. Built-in `library/` shaders (lazily compiled and cached per thread).
        let mut sorted_required: Vec<&String> = required_ids.iter().collect();
        sorted_required.sort();
        for shader_id in sorted_required {
            if custom_shader_pipelines.contains_key(shader_id) {
                continue;
            }
            let Some((file_path, is_in_transitions_dir)) = library_index.get(shader_id) else {
                continue;
            };
            let is_tr = *is_in_transitions_dir || transition_shaders.contains(shader_id);
            let cache_key = (file_path.clone(), is_tr);

            let entry = if let Some(cached) = gpu.library_shaders.get(&cache_key) {
                cache_hits += 1;
                cached.clone()
            } else {
                let shader_str = std::fs::read_to_string(file_path).map_err(|e| {
                    RenderError::io(format!("Failed to read library shader {:?}", file_path), e)
                })?;
                let compiled_entry = compile_shader_source(gpu, shader_id, &shader_str, is_tr)?;
                gpu.library_shaders
                    .insert(cache_key, compiled_entry.clone());
                newly_compiled += 1;
                compiled_entry
            };

            register_shader_metadata(&mut registry, shader_id, &entry);
            custom_shader_pipelines.insert(shader_id.clone(), entry.compiled);
        }

        let mut known_shader_ids: Vec<String> = library_index
            .keys()
            .chain(custom_shader_pipelines.keys())
            .cloned()
            .collect();
        known_shader_ids.sort_unstable();
        known_shader_ids.dedup();

        info!(
            "Prepared {} shader pipeline(s) ({} compiled, {} cached)",
            custom_shader_pipelines.len() + 1,
            newly_compiled,
            cache_hits
        );

        Ok(PipelineSet {
            compositor_pipeline,
            compositor_bind_group_layout: Arc::clone(&gpu.compositor_bind_group_layout),
            effect_bind_group_layout: Arc::clone(&gpu.effect_bind_group_layout),
            transition_bind_group_layout: Arc::clone(&gpu.transition_bind_group_layout),
            custom_shader_pipelines,
            known_shader_ids,
            registry,
        })
    })
}

// ─── FFmpeg argument building ─────────────────────────────────────────────────

/// Builds the per-clip FFmpeg audio filter chain:
/// `atrim` → `asetpts` → optional `volume` → optional `afade` (in/out) →
/// optional `adelay`.
fn build_audio_clip_filter(input_idx: usize, clip: &ResolvedAudioClip) -> String {
    let mut chain = format!(
        "[{}:a]atrim={:.3}:{:.3},asetpts=PTS-STARTPTS",
        input_idx,
        clip.trim_start,
        clip.trim_start + clip.duration
    );
    if (clip.volume - 1.0).abs() > 1e-4 {
        chain.push_str(&format!(",volume={:.4}", clip.volume));
    }
    let fade_in = clip.fade_in.min(clip.duration);
    if fade_in > 0.0005 {
        chain.push_str(&format!(",afade=t=in:st=0:d={:.3}", fade_in));
    }
    let fade_out = clip.fade_out.min(clip.duration);
    if fade_out > 0.0005 {
        let fade_start = (clip.duration - fade_out).max(0.0);
        chain.push_str(&format!(
            ",afade=t=out:st={:.3}:d={:.3}",
            fade_start, fade_out
        ));
    }
    let start_ms = (clip.start.max(0.0) * 1000.0).round() as u32;
    if start_ms > 0 {
        chain.push_str(&format!(",adelay={}|{}", start_ms, start_ms));
    }
    chain
}

/// Builds the complete `ffmpeg` argument list for animated/video encoding
/// (`.mp4`, `.mov`, `.webm`, `.gif`), including optional audio mixing via
/// `-filter_complex`.
fn build_ffmpeg_args(
    spec: &RenderSpec,
    audio_clips: &[ResolvedAudioClip],
    output_path: &str,
) -> Vec<String> {
    let format = spec.output.format();
    let mut ffmpeg_args = vec![
        // Errors/warnings only: progress is reported via `Progress` events,
        // and stderr is buffered for failure reporting — default-loglevel
        // stats lines would grow that buffer without bound on long encodes.
        "-loglevel".to_string(),
        "error".to_string(),
        "-y".to_string(),
        "-f".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        "rgba".to_string(),
        "-s".to_string(),
        format!("{}x{}", spec.composition.width, spec.composition.height),
        "-r".to_string(),
        spec.composition.fps.to_string(),
        "-i".to_string(),
        "-".to_string(),
    ];

    let active_audio: &[ResolvedAudioClip] = if format.supports_audio() {
        audio_clips
    } else {
        if !audio_clips.is_empty() {
            warn!(
                "{:?} output does not support audio; ignoring {} audio clip(s)",
                format,
                audio_clips.len()
            );
        }
        &[]
    };

    if format == OutputFormat::Gif {
        ffmpeg_args.push("-filter_complex".to_string());
        ffmpeg_args.push(
            "[0:v]split[s0][s1];[s0]palettegen=reserve_transparent=1[p];[s1][p]paletteuse=alpha_threshold=128".to_string(),
        );
        ffmpeg_args.push("-loop".to_string());
        ffmpeg_args.push("0".to_string());
        ffmpeg_args.push(output_path.to_string());
        return ffmpeg_args;
    }

    if !active_audio.is_empty() {
        for clip in active_audio {
            if clip.loop_audio {
                ffmpeg_args.push("-stream_loop".to_string());
                ffmpeg_args.push("-1".to_string());
            }
            ffmpeg_args.push("-i".to_string());
            ffmpeg_args.push(clip.path.clone());
        }

        // Each clip plays [trim_start, trim_start + duration] of its source, then
        // asetpts re-bases the trimmed segment to PTS 0 so fades and adelay align
        // cleanly regardless of where the source was cut.
        let mut filter_complex = String::new();
        if active_audio.len() == 1 {
            let chain = build_audio_clip_filter(1, &active_audio[0]);
            // aresample=async=1 rebases post-adelay timestamps so the muxer
            // never sees non-monotonic DTS gaps.
            filter_complex = format!("{chain},aresample=async=1[aout]");
        } else {
            for (idx, clip) in active_audio.iter().enumerate() {
                let input_idx = idx + 1; // 0 is video stdin
                let chain = build_audio_clip_filter(input_idx, clip);
                filter_complex.push_str(&format!("{chain}[a{input_idx}];"));
            }
            for idx in 0..active_audio.len() {
                filter_complex.push_str(&format!("[a{}]", idx + 1));
            }
            // normalize=0 preserves each clip's explicit volume (without dividing
            // by N), alimiter prevents harsh digital clipping when loud clips
            // overlap, and aresample=async=1 keeps muxer timestamps monotonic.
            filter_complex.push_str(&format!(
                "amix=inputs={}:normalize=0,alimiter=limit=0.98:attack=5:release=50,aresample=async=1[aout]",
                active_audio.len()
            ));
        }

        ffmpeg_args.push("-filter_complex".to_string());
        ffmpeg_args.push(filter_complex);
        ffmpeg_args.push("-map".to_string());
        ffmpeg_args.push("0:v".to_string());
        ffmpeg_args.push("-map".to_string());
        ffmpeg_args.push("[aout]".to_string());
        push_video_codec_args(&mut ffmpeg_args, spec, format);
        ffmpeg_args.push("-c:a".to_string());
        ffmpeg_args.push(match format {
            OutputFormat::Webm => "libopus".to_string(),
            _ => "aac".to_string(),
        });
        ffmpeg_args.push("-shortest".to_string());
    } else {
        push_video_codec_args(&mut ffmpeg_args, spec, format);
    }

    ffmpeg_args.push(output_path.to_string());
    ffmpeg_args
}

/// Pushes `-maxrate` + 2× `-bufsize` VBV cap arguments when `encode.max_bitrate`
/// is configured, returning the parsed target bitrate in bits/sec.
fn push_bitrate_cap_args(
    ffmpeg_args: &mut Vec<String>,
    encode: Option<&EncodeConfig>,
) -> Option<u64> {
    let rate = encode.and_then(|e| e.max_bitrate.as_deref())?;
    let bps = crate::config::parse_bitrate(rate)?;
    ffmpeg_args.extend([
        "-maxrate".to_string(),
        bps.to_string(),
        "-bufsize".to_string(),
        (bps * 2).to_string(),
    ]);
    Some(bps)
}

/// Pushes video encoder arguments for the target [`OutputFormat`], applying
/// optional `encode` settings (`crf`, `preset`, `max_bitrate`, `hw`).
fn push_video_codec_args(ffmpeg_args: &mut Vec<String>, spec: &RenderSpec, format: OutputFormat) {
    let encode = spec.output.encode();
    match format {
        OutputFormat::Mov => {
            // ProRes 4444 preserves full straight alpha for NLE overlays.
            ffmpeg_args.extend([
                "-c:v".to_string(),
                "prores_ks".to_string(),
                "-profile:v".to_string(),
                "4".to_string(),
                "-pix_fmt".to_string(),
                "yuva444p10le".to_string(),
                "-vendor".to_string(),
                "apl0".to_string(),
                "-movflags".to_string(),
                "+faststart".to_string(),
            ]);
            return;
        }
        OutputFormat::Webm => {
            // VP9 with straight alpha (`-auto-alt-ref 0` is required by browsers
            // for alpha-plane WebM decoding).
            let crf = encode.and_then(|e| e.crf).unwrap_or(30);
            ffmpeg_args.extend([
                "-c:v".to_string(),
                "libvpx-vp9".to_string(),
                "-pix_fmt".to_string(),
                "yuva420p".to_string(),
                "-auto-alt-ref".to_string(),
                "0".to_string(),
                "-deadline".to_string(),
                "good".to_string(),
                "-cpu-used".to_string(),
                "4".to_string(),
                "-b:v".to_string(),
                "0".to_string(),
                "-crf".to_string(),
                crf.to_string(),
            ]);
            push_bitrate_cap_args(ffmpeg_args, encode);
            return;
        }
        OutputFormat::Gif | OutputFormat::Image => return,
        OutputFormat::Mp4 => {}
    }

    let use_hw = encode.and_then(|e| e.hw).unwrap_or(false);
    let max_bps = encode
        .and_then(|e| e.max_bitrate.as_deref())
        .and_then(crate::config::parse_bitrate);

    if use_hw {
        #[cfg(target_os = "macos")]
        {
            ffmpeg_args.extend(["-c:v".to_string(), "h264_videotoolbox".to_string()]);
            // Map x264-style CRF (0..=51, lower=better) onto VideoToolbox `-q:v`
            // (1..=100, higher=better). When only `max_bitrate` is specified,
            // also set `-b:v` so VideoToolbox does not fall back to its low
            // default average bitrate.
            if let Some(crf) = encode.and_then(|e| e.crf) {
                let q = (((51u32.saturating_sub(crf as u32)) * 100) / 51).clamp(1, 100);
                ffmpeg_args.extend(["-q:v".to_string(), q.to_string()]);
            } else if let Some(bps) = max_bps {
                ffmpeg_args.extend(["-b:v".to_string(), bps.to_string()]);
            } else {
                ffmpeg_args.extend(["-q:v".to_string(), "65".to_string()]);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            ffmpeg_args.extend(["-c:v".to_string(), "h264_nvenc".to_string()]);
            if let Some(crf) = encode.and_then(|e| e.crf) {
                // NVENC requires `-rc vbr -b:v 0` for constant-quality `-cq`.
                ffmpeg_args.extend([
                    "-rc".to_string(),
                    "vbr".to_string(),
                    "-b:v".to_string(),
                    "0".to_string(),
                    "-cq".to_string(),
                    crf.to_string(),
                ]);
            } else if let Some(bps) = max_bps {
                ffmpeg_args.extend(["-b:v".to_string(), bps.to_string()]);
            }
        }
    } else {
        ffmpeg_args.extend(["-c:v".to_string(), "libx264".to_string()]);
        if let Some(crf) = encode.and_then(|e| e.crf) {
            ffmpeg_args.extend(["-crf".to_string(), crf.to_string()]);
        }
        if let Some(preset) = encode.and_then(|e| e.preset.as_deref()) {
            ffmpeg_args.extend(["-preset".to_string(), preset.to_string()]);
        }
    }

    // yuv420p for the widest player support and `+faststart` so MP4s stream
    // immediately in web and mobile players without waiting for a full download.
    ffmpeg_args.extend([
        "-pix_fmt".to_string(),
        "yuv420p".to_string(),
        "-movflags".to_string(),
        "+faststart".to_string(),
    ]);
    push_bitrate_cap_args(ffmpeg_args, encode);
}

/// Effective bitrate above this many bits per pixel per frame triggers the
/// oversized-output warning. Typical H.264 content lands around 0.1 bpp
/// (≈ 6 Mbps at 1080p30); 0.4 (≈ 25 Mbps at 1080p30) only trips when
/// something is defeating inter-frame prediction.
const HIGH_BITRATE_BPP: f64 = 0.4;

/// Below this absolute bitrate the warning never fires: at tiny resolutions
/// or durations, fixed container/codec overhead dominates the bpp ratio, and
/// a small file is never a size problem regardless of its ratio.
const HIGH_BITRATE_FLOOR_BPS: f64 = 4e6;

/// Logs the encoded file's size and effective bitrate, and warns when the
/// bitrate is far above what the resolution and frame rate normally need —
/// the signature of per-frame stochastic effects (film grain, noise) making
/// every frame incompressible. Without this, that failure mode surfaces only
/// as a mysteriously huge file long after the spec was written.
fn report_encode_stats(path: &str, spec: &RenderSpec) {
    let Ok(meta) = std::fs::metadata(path) else {
        return;
    };
    let duration = spec.composition.duration as f64;
    if duration <= 0.0 {
        return;
    }
    let bits_per_sec = meta.len() as f64 * 8.0 / duration;
    info!(
        "Encoded {:.1} MB at {:.1} Mbps",
        meta.len() as f64 / 1e6,
        bits_per_sec / 1e6
    );

    let comp = &spec.composition;
    let pixels_per_sec = (comp.width as u64 * comp.height as u64 * comp.fps as u64) as f64;
    if spec.output.format() == OutputFormat::Mp4
        && bits_per_sec > HIGH_BITRATE_FLOOR_BPS
        && bits_per_sec / pixels_per_sec > HIGH_BITRATE_BPP
    {
        warn!(
            "Output bitrate ({:.1} Mbps) is unusually high for {}x{}@{}fps — \
             per-frame noise (e.g. film_grain) defeats inter-frame compression. \
             To cap the size, set `crf` (e.g. 28) or `max_bitrate` (e.g. \"12M\") \
             in the spec's output `encode` block. Harmless for mux:// output \
             (Mux re-encodes), apart from upload time.",
            bits_per_sec / 1e6,
            comp.width,
            comp.height,
            comp.fps
        );
    }
}

/// Flattens straight-alpha RGBA onto black, in place, by premultiplying each
/// channel by its alpha.
///
/// The render pipeline produces straight (un-associated) alpha. ffmpeg discards
/// the alpha channel when encoding to an opaque format like yuv420p, so without
/// this step semi-transparent pixels would keep their full-intensity RGB instead
/// of fading toward black. Premultiplying here makes the dropped-alpha result
/// identical to compositing the frame over a black background.
fn premultiply_alpha_on_black(pixels: &mut [u8]) {
    for chunk in pixels.as_chunks_mut::<4>().0 {
        let a = chunk[3] as u32;
        chunk[0] = ((chunk[0] as u32 * a + 127) / 255) as u8;
        chunk[1] = ((chunk[1] as u32 * a + 127) / 255) as u8;
        chunk[2] = ((chunk[2] as u32 * a + 127) / 255) as u8;
    }
}

// ─── Debug review output ──────────────────────────────────────────────────────

#[derive(Serialize)]
struct ReviewFrame {
    frame: u32,
    timestamp: f32,
    file: String,
    explanation: String,
}

/// Writes the `review.json` summary of spot-checked frames.
fn write_debug_review(
    run_dir: &std::path::Path,
    spot_check_frames: &HashMap<u32, Vec<(f32, String)>>,
) {
    let mut review_frames = Vec::new();
    let mut sorted_keys: Vec<&u32> = spot_check_frames.keys().collect();
    sorted_keys.sort();
    for &frame in sorted_keys {
        if let Some(events) = spot_check_frames.get(&frame) {
            let mut explanations = Vec::new();
            let mut sum_time = 0.0;
            for (t, expl) in events {
                explanations.push(expl.clone());
                sum_time += t;
            }
            let avg_time = sum_time / events.len() as f32;
            let explanation = explanations.join("; ");
            review_frames.push(ReviewFrame {
                frame,
                timestamp: avg_time,
                file: format!("frames/frame_{:04}.png", frame),
                explanation,
            });
        }
    }

    let review_json_path = run_dir.join("review.json");
    match File::create(&review_json_path) {
        Ok(review_file) => {
            if let Err(e) = serde_json::to_writer_pretty(review_file, &review_frames) {
                error!("Failed to write review.json: {}", e);
            } else {
                info!("Written review.json to {:?}", review_json_path);
            }
        }
        Err(e) => error!("Failed to create review.json: {}", e),
    }
}

// ─── Render loop ──────────────────────────────────────────────────────────────

/// RAII guard that removes a temporary file when dropped, ensuring cleanup
/// even on panic.
struct TempFileGuard {
    path: Option<String>,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(ref path) = self.path {
            if let Err(e) = std::fs::remove_file(path) {
                log::warn!("Failed to remove temporary file {}: {}", path, e);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_render_loop(
    render_context: RenderContext,
    spec: &RenderSpec,
    opts: &RenderOptions,
    spot_check_frames: &HashMap<u32, Vec<(f32, String)>>,
    progress: &dyn Fn(Progress),
    render_dur: &mut std::time::Duration,
    save_dur: &mut std::time::Duration,
) -> Result<String> {
    let dest_path = spec.output.path();
    let is_remote = spec.output.is_remote();
    let output_format = spec.output.format();
    let is_movie = output_format.is_animated();

    let render_output_path = if is_remote {
        let temp_dir = std::env::temp_dir();
        let ext = output_format.extension();
        let temp_file = temp_dir.join(format!("render_output_{}.{}", uuid::Uuid::new_v4(), ext));
        temp_file.to_string_lossy().to_string()
    } else {
        dest_path.to_string()
    };

    let _temp_guard = TempFileGuard {
        path: if is_remote {
            Some(render_output_path.clone())
        } else {
            None
        },
    };

    let timeline = Timeline::build(spec);
    let render_frame = |time: f32| -> Result<Vec<u8>> {
        render_context.render_frame_with_timeline(time, spec, &timeline)
    };

    if is_movie {
        info!("Rendering {:?} output...", output_format);
        let fps = spec.composition.fps;
        let num_frames = (spec.composition.duration * fps as f32).round() as u32;

        let audio_clips = spec.get_audio_clips();
        let ffmpeg_args = build_ffmpeg_args(spec, &audio_clips, &render_output_path);

        let save_start_inst = Instant::now();
        let ffmpeg_child = Command::new("ffmpeg")
            .args(&ffmpeg_args)
            .stdin(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| RenderError::io("Failed to spawn ffmpeg process", e))?;
        let mut ffmpeg = ChildGuard::new(ffmpeg_child);

        let mut ffmpeg_stdin = ffmpeg
            .take_stdin()
            .ok_or_else(|| RenderError::Encode("Failed to open stdin for ffmpeg".to_string()))?;
        let stderr_handle = ffmpeg.take_stderr().map(|mut err| {
            std::thread::spawn(move || {
                use std::io::Read;
                let mut buf = String::new();
                let _ = err.read_to_string(&mut buf);
                buf
            })
        });

        // Bounded writer thread overlaps CPU alpha premultiplication and FFmpeg
        // pipe writes with GPU rendering of the next frame while capping RAM.
        let needs_premultiply = !output_format.preserves_alpha();
        let (frame_tx, frame_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
        let writer_handle = std::thread::spawn(move || -> std::io::Result<()> {
            while let Ok(mut pixels) = frame_rx.recv() {
                if needs_premultiply {
                    premultiply_alpha_on_black(&mut pixels);
                }
                ffmpeg_stdin.write_all(&pixels)?;
            }
            drop(ffmpeg_stdin);
            Ok(())
        });
        *save_dur += save_start_inst.elapsed();

        let mut loop_error: Option<RenderError> = None;
        for frame in 0..num_frames {
            if let Err(e) = check_cancelled(opts) {
                loop_error = Some(e);
                break;
            }
            let time = frame as f32 / fps as f32;
            progress(Progress::Rendering {
                frame,
                total_frames: num_frames,
            });

            let frame_render_start = Instant::now();
            let unpadded_pixels = match render_frame(time) {
                Ok(px) => px,
                Err(e) => {
                    loop_error = Some(e);
                    break;
                }
            };
            *render_dur += frame_render_start.elapsed();

            if let Some(ref run_dir) = opts.debug_run_dir {
                if spot_check_frames.contains_key(&frame) {
                    let frame_save_path = run_dir
                        .join("frames")
                        .join(format!("frame_{:04}.png", frame));
                    if let Err(e) = image::save_buffer(
                        &frame_save_path,
                        &unpadded_pixels,
                        spec.composition.width,
                        spec.composition.height,
                        image::ExtendedColorType::Rgba8,
                    ) {
                        loop_error = Some(RenderError::Encode(format!(
                            "Failed to save debug spot check frame: {}",
                            e
                        )));
                        break;
                    }
                    info!("Exported debug frame {} to {:?}", frame, frame_save_path);
                }
            }

            let frame_save_start = Instant::now();
            if frame_tx.send(unpadded_pixels).is_err() {
                // Writer thread exited early (typically because ffmpeg closed
                // stdin on error); stop rendering and surface ffmpeg's stderr.
                *save_dur += frame_save_start.elapsed();
                break;
            }
            *save_dur += frame_save_start.elapsed();
        }

        let finish_save_start = Instant::now();
        drop(frame_tx);
        let writer_result = writer_handle
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("ffmpeg writer thread panicked")));

        if let Some(err) = loop_error {
            // Render failed before reaching EOF; ChildGuard cleans up ffmpeg.
            return Err(err);
        }

        let status = ffmpeg
            .wait()
            .map_err(|e| RenderError::io("Failed to wait for ffmpeg", e))?;
        let stderr_output = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        if !status.success() {
            let lines: Vec<&str> = stderr_output.lines().collect();
            let tail = &lines[lines.len().saturating_sub(15)..];
            return Err(RenderError::Encode(format!(
                "ffmpeg failed with exit code {:?}; stderr (last {} lines):\n{}",
                status.code(),
                tail.len(),
                tail.join("\n")
            )));
        }
        writer_result.map_err(|e| RenderError::io("Failed to write raw frame to ffmpeg", e))?;
        *save_dur += finish_save_start.elapsed();
        report_encode_stats(&render_output_path, spec);
    } else {
        check_cancelled(opts)?;
        let still_time = if opts.still_time.is_finite() && opts.still_time >= 0.0 {
            opts.still_time
        } else {
            0.0
        };
        info!("Rendering single image at t={:.3}s...", still_time);
        progress(Progress::Rendering {
            frame: 0,
            total_frames: 1,
        });
        let frame_render_start = Instant::now();
        let unpadded_pixels = render_frame(still_time)?;
        *render_dur += frame_render_start.elapsed();

        if let Some(ref run_dir) = opts.debug_run_dir {
            let frame_save_path = run_dir.join("frames").join("frame_0000.png");
            image::save_buffer(
                &frame_save_path,
                &unpadded_pixels,
                spec.composition.width,
                spec.composition.height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| {
                RenderError::Encode(format!("Failed to save debug spot check frame: {}", e))
            })?;
            info!("Exported debug frame 0 to {:?}", frame_save_path);
        }

        let frame_save_start = Instant::now();
        image::save_buffer(
            &render_output_path,
            &unpadded_pixels,
            spec.composition.width,
            spec.composition.height,
            image::ExtendedColorType::Rgba8,
        )
        .map_err(|e| RenderError::Encode(format!("Failed to save output image: {}", e)))?;
        *save_dur += frame_save_start.elapsed();
    }

    if !is_remote {
        return Ok(dest_path.to_string());
    }

    check_cancelled(opts)?;
    info!(
        "Uploading rendered output from {} to remote destination {}...",
        render_output_path, dest_path
    );
    progress(Progress::Uploading);
    let upload_start = Instant::now();

    let spec_creds = spec.output.credentials();
    let upload_result = if is_http_url(dest_path) {
        upload_signed_url_checked(&render_output_path, dest_path, opts.block_private_urls)
            .map(|()| dest_path.to_string())
    } else if dest_path.starts_with("s3://") {
        let (key, secret, region) =
            resolve_upload_creds(spec_creds, &opts.aws_key, &opts.aws_secret);
        upload_s3(&render_output_path, dest_path, key, secret, region)
            .map(|()| dest_path.to_string())
    } else if dest_path.starts_with("gs://") {
        let (key, secret, region) =
            resolve_upload_creds(spec_creds, &opts.gcs_key, &opts.gcs_secret);
        upload_gcs(&render_output_path, dest_path, key, secret, region)
            .map(|()| dest_path.to_string())
    } else if spec.output.is_mux() {
        let (token_id, token_secret, _) =
            resolve_upload_creds(spec_creds, &opts.mux_token_id, &opts.mux_token_secret);
        upload_mux(&render_output_path, token_id, token_secret)
    } else {
        Err(RenderError::Upload(format!(
            "Unsupported remote scheme in output: {}",
            dest_path
        )))
    };

    match upload_result {
        Ok(final_output) => {
            info!(
                "Upload completed successfully in {:?}",
                upload_start.elapsed()
            );
            Ok(final_output)
        }
        Err(e) => {
            error!("Upload failed: {}", e);
            Err(RenderError::Upload(format!("Upload failed: {}", e)))
        }
    }
}

/// Merges per-spec output credentials with the process-level fallbacks: a
/// field present in the spec wins, missing fields fall back to the values
/// passed at startup. The region only ever comes from the spec.
fn resolve_upload_creds(
    spec_creds: Option<&OutputCredentials>,
    fallback_key: &Option<String>,
    fallback_secret: &Option<String>,
) -> (Option<String>, Option<String>, Option<String>) {
    match spec_creds {
        Some(creds) => (
            creds.key.clone().or_else(|| fallback_key.clone()),
            creds.secret.clone().or_else(|| fallback_secret.clone()),
            creds.region.clone(),
        ),
        None => (fallback_key.clone(), fallback_secret.clone(), None),
    }
}

// ─── Pipeline entry point ─────────────────────────────────────────────────────

/// Runs the full pipeline for an already-parsed spec: fetch remote assets,
/// load CPU assets, initialise the GPU, build resources and shader pipelines,
/// render every frame, and (for remote destinations) upload the result.
///
/// `progress` is invoked synchronously on the calling thread as the pipeline
/// advances; pass `&|_| {}` when updates are not needed.
pub fn render(
    mut spec: RenderSpec,
    opts: &RenderOptions,
    progress: &dyn Fn(Progress),
) -> Result<RenderOutcome> {
    let start_time = Instant::now();

    // Renders are single-threaded; give this job a clean warned-expressions
    // set so warnings from an earlier job on this worker don't suppress its own.
    reset_expression_warnings();

    check_cancelled(opts)?;
    progress(Progress::FetchingAssets);
    fetch_remote_assets_checked(&mut spec, opts.block_private_urls, opts.cancel.as_ref())?;
    let spec = spec;

    check_cancelled(opts)?;
    info!("Initializing headless video rendering pipeline...");
    info!(
        "Composition size: {}x{}",
        spec.composition.width, spec.composition.height
    );

    // ── Asset loading ────────────────────────────────────────────────────
    progress(Progress::LoadingAssets);
    let img_load_start = Instant::now();
    let cpu_images = load_asset_images(&spec)?;
    let video_assets = probe_video_assets(&spec)?;
    let font_assets = load_font_assets(&spec)?;
    let img_load_dur = img_load_start.elapsed();

    check_cancelled(opts)?;
    // ── GPU initialisation ───────────────────────────────────────────────
    progress(Progress::InitializingGpu);
    let gpu_init_start = Instant::now();
    let (device, queue, gpu_name) = acquire_gpu()?;
    let gpu_init_dur = gpu_init_start.elapsed();
    info!("Using GPU: {:?}", gpu_name);

    // ── Resource creation ────────────────────────────────────────────────
    let resources_start = Instant::now();
    let gpu_res = create_gpu_resources(&device, &queue, &spec);
    let resources_dur = resources_start.elapsed();

    check_cancelled(opts)?;
    // ── Pipeline compilation ─────────────────────────────────────────────
    progress(Progress::CompilingShaders);
    let pipeline_start = Instant::now();
    let p_set = compile_pipelines(&spec, &opts.include_paths)?;
    let pipeline_dur = pipeline_start.elapsed();

    // ── Spot-check frame selection (debug mode) ──────────────────────────
    // After pipeline compilation: effect/transition spot checks come from the
    // shader metadata that compile_pipelines just registered.
    let mut spot_check_frames: HashMap<u32, Vec<(f32, String)>> = HashMap::new();
    if opts.debug_run_dir.is_some() {
        let events = spec.get_spot_check_events(&p_set.registry);
        let fps = spec.composition.fps;
        let num_frames = if spec.output.is_movie() {
            (spec.composition.duration * fps as f32).round() as u32
        } else {
            1
        };
        for (time, expl) in events {
            let mut frame = (time * fps as f32).round() as u32;
            if frame >= num_frames && num_frames > 0 {
                frame = num_frames - 1;
            }
            spot_check_frames
                .entry(frame)
                .or_default()
                .push((time, expl));
        }
    }

    // ── GPU asset textures binding ──
    let mut gpu_textures = HashMap::new();
    for (asset_id, img) in &cpu_images {
        let tex_size = wgpu::Extent3d {
            width: img.width(),
            height: img.height(),
            depth_or_array_layers: 1,
        };
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(asset_id),
            size: tex_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: &tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            img,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(4 * img.width()),
                rows_per_image: Some(img.height()),
            },
            tex_size,
        );
        gpu_textures.insert(asset_id.clone(), RenderTexture::new(tex));
    }
    // The textures now live on the GPU; free the decoded CPU-side copies
    // (potentially hundreds of MB) instead of holding them through the loop.
    drop(cpu_images);

    // Allocate reusable GPU textures for visually referenced video assets;
    // frames stream into these textures on demand during rendering.
    for (asset_id, info) in &video_assets {
        let tex_size = wgpu::Extent3d {
            width: info.width,
            height: info.height,
            depth_or_array_layers: 1,
        };
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(asset_id),
            size: tex_size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        gpu_textures.insert(asset_id.clone(), RenderTexture::new(tex));
    }
    let video_pool = VideoPool::new(video_assets, spec.composition.fps);

    // ── Render loop ──────────────────────────────────────────────────────
    let mut render_dur = std::time::Duration::from_secs(0);
    let mut save_dur = std::time::Duration::from_secs(0);

    let render_context = RenderContext {
        device,
        queue,
        registry: p_set.registry,
        gpu_textures,
        video_pool: std::cell::RefCell::new(video_pool),
        font_assets,
        transparent_texture: gpu_res.transparent_texture,
        text_scratch_texture: gpu_res.text_scratch_texture,
        texture_a: gpu_res.texture_a,
        texture_b: gpu_res.texture_b,
        texture_c: gpu_res.texture_c,
        texture_d: gpu_res.texture_d,
        clip_scratch_a: gpu_res.clip_scratch_a,
        clip_scratch_b: gpu_res.clip_scratch_b,
        feedback_texture_a: gpu_res.feedback_texture_a,
        feedback_texture_b: gpu_res.feedback_texture_b,
        uniform_buffer: gpu_res.uniform_buffer,
        uniform_buffer_size: gpu_res.uniform_buffer_size,
        uniform_alignment: gpu_res.uniform_alignment,
        uniform_staging: std::cell::RefCell::new(Vec::with_capacity(4096)),
        dirty_video_assets: std::cell::RefCell::new(HashSet::new()),
        compositor_pipeline: p_set.compositor_pipeline,
        compositor_bind_group_layout: p_set.compositor_bind_group_layout,
        custom_shader_pipelines: p_set.custom_shader_pipelines,
        known_shader_ids: p_set.known_shader_ids,
        effect_bind_group_layout: p_set.effect_bind_group_layout,
        transition_bind_group_layout: p_set.transition_bind_group_layout,
        readback_buffer: gpu_res.readback_buffer,
        bytes_per_row: gpu_res.bytes_per_row,
        texture_size: gpu_res.texture_size,
        workgroups_x: spec.composition.width.div_ceil(16),
        workgroups_y: spec.composition.height.div_ceil(16),
    };

    // Spec-load validation can't know which shaders exist (the library is
    // scanned at compile time); now that the pipeline set is complete, a
    // missing shader should fail here, not at first dispatch mid-frame.
    render_context.validate_shader_references(&spec)?;

    let loop_result = run_render_loop(
        render_context,
        &spec,
        opts,
        &spot_check_frames,
        progress,
        &mut render_dur,
        &mut save_dur,
    );

    // ── Debug review ─────────────────────────────────────────────────────
    // Written before failure propagation: the review manifest matters most
    // when a render went wrong and the spot-check frames need a post-mortem.
    if let Some(ref run_dir) = opts.debug_run_dir {
        write_debug_review(run_dir, &spot_check_frames);
    }

    let output = match loop_result {
        Ok(output) => output,
        Err(RenderError::Cancelled) => return Err(RenderError::Cancelled),
        Err(e) => {
            // A failed render loop often means the GPU device is lost; force
            // the next job on this thread to re-initialise rather than fail
            // against a dead device.
            invalidate_gpu_cache();
            return Err(e);
        }
    };

    Ok(RenderOutcome {
        output,
        timings: PerformanceTimings {
            total: start_time.elapsed(),
            spec_load: None,
            img_load: img_load_dur,
            gpu_init: gpu_init_dur,
            resources: resources_dur,
            pipeline: pipeline_dur,
            render: render_dur,
            save: save_dur,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn premultiply_flattens_semi_transparent_toward_black() {
        // Half-opaque mid-grey: each channel scales by 128/255 ≈ 0.502.
        let mut px = vec![200u8, 100, 50, 128];
        premultiply_alpha_on_black(&mut px);
        assert_eq!(px, vec![100, 50, 25, 128]);
    }

    #[test]
    fn premultiply_leaves_opaque_pixels_unchanged() {
        let mut px = vec![10u8, 20, 30, 255];
        premultiply_alpha_on_black(&mut px);
        assert_eq!(px, vec![10, 20, 30, 255]);
    }

    #[test]
    fn premultiply_zeroes_fully_transparent_rgb() {
        let mut px = vec![200u8, 100, 50, 0];
        premultiply_alpha_on_black(&mut px);
        assert_eq!(px, vec![0, 0, 0, 0]);
    }

    fn minimal_spec(output: serde_json::Value) -> RenderSpec {
        serde_json::from_value(serde_json::json!({
            "version": "1.0",
            "output": output,
            "composition": { "width": 16, "height": 16, "fps": 30, "duration": 1.0 },
            "assets": {},
            "tracks": []
        }))
        .expect("test spec must deserialize")
    }

    #[test]
    fn ffmpeg_args_include_encode_settings() {
        let spec = minimal_spec(serde_json::json!({
            "path": "out.mp4",
            "encode": { "crf": 28, "preset": "slow", "max_bitrate": "12M" }
        }));
        let args = build_ffmpeg_args(&spec, &[], "out.mp4");
        let value_after = |flag: &str| {
            args.iter()
                .position(|a| a == flag)
                .map(|i| args[i + 1].as_str())
        };
        assert_eq!(value_after("-crf"), Some("28"));
        assert_eq!(value_after("-preset"), Some("slow"));
        assert_eq!(value_after("-maxrate"), Some("12000000"));
        assert_eq!(value_after("-bufsize"), Some("24000000"));
        assert_eq!(value_after("-movflags"), Some("+faststart"));
    }

    #[test]
    fn list_shaders_discovers_all_library_effects_and_transitions() {
        let entries = list_shaders(&[]).expect("list_shaders should succeed");
        let effects: Vec<_> = entries.iter().filter(|e| e.kind == "effect").collect();
        let transitions: Vec<_> = entries.iter().filter(|e| e.kind == "transition").collect();
        assert_eq!(effects.len(), 30);
        assert_eq!(transitions.len(), 5);

        let lut = effects.iter().find(|e| e.id == "lut").unwrap();
        assert!(lut.has_metadata);
        assert!(lut
            .params
            .iter()
            .any(|p| p.name == "lut" && p.wgsl_type == "asset(lut)"));

        let ca = effects
            .iter()
            .find(|e| e.id == "chromatic_aberration")
            .unwrap();
        assert!(!ca.has_metadata);
        assert!(ca
            .params
            .iter()
            .any(|p| p.name == "intensity" && p.wgsl_type == "f32"));

        // Include path overrides a built-in shader ID in the catalog.
        let dir = std::env::temp_dir().join(format!("render_inc_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let override_wgsl = dir.join("grayscale.wgsl");
        std::fs::write(
            &override_wgsl,
            r#"
@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;
struct EngineParams { time: f32, clip_time: f32, progress: f32, width: u32, height: u32 }
@group(0) @binding(2) var<uniform> engine: EngineParams;
struct CustomParams { strength: f32 }
@group(0) @binding(3) var<uniform> params: CustomParams;
@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= engine.width || id.y >= engine.height) { return; }
    textureStore(output_tex, vec2<i32>(id.xy), textureLoad(input_tex, vec2<i32>(id.xy), 0));
}
"#,
        )
        .unwrap();
        let with_inc =
            list_shaders(std::slice::from_ref(&dir)).expect("list_shaders with -I should succeed");
        let gray = with_inc.iter().find(|e| e.id == "grayscale").unwrap();
        assert!(gray.params.iter().any(|p| p.name == "strength"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ffmpeg_args_build_audio_volume_fades_loop_and_limiter() {
        let spec = minimal_spec(serde_json::json!("out.mp4"));
        let clips = vec![
            ResolvedAudioClip {
                path: "bgm.m4a".to_string(),
                start: 0.0,
                duration: 6.0,
                trim_start: 0.5,
                volume: 0.5,
                fade_in: 0.8,
                fade_out: 1.0,
                loop_audio: true,
            },
            ResolvedAudioClip {
                path: "sfx.m4a".to_string(),
                start: 2.0,
                duration: 1.5,
                trim_start: 0.0,
                volume: 1.0,
                fade_in: 0.0,
                fade_out: 0.2,
                loop_audio: false,
            },
        ];
        let args = build_ffmpeg_args(&spec, &clips, "out.mp4");
        // First clip loops before `-i bgm.m4a`.
        let bgm_idx = args.iter().position(|a| a == "bgm.m4a").unwrap();
        assert_eq!(args[bgm_idx - 3], "-stream_loop");
        assert_eq!(args[bgm_idx - 2], "-1");

        let fc_idx = args.iter().position(|a| a == "-filter_complex").unwrap();
        let fc = &args[fc_idx + 1];
        assert!(fc.contains("volume=0.5000"), "missing volume: {fc}");
        assert!(
            fc.contains("afade=t=in:st=0:d=0.800"),
            "missing fade_in: {fc}"
        );
        assert!(
            fc.contains("afade=t=out:st=5.000:d=1.000"),
            "missing fade_out: {fc}"
        );
        assert!(fc.contains("adelay=2000|2000"), "missing adelay: {fc}");
        assert!(fc.contains("alimiter=limit=0.98"), "missing alimiter: {fc}");
    }

    #[test]
    fn ffmpeg_args_default_to_no_rate_control() {
        let spec = minimal_spec(serde_json::json!("out.mp4"));
        let args = build_ffmpeg_args(&spec, &[], "out.mp4");
        for flag in ["-crf", "-preset", "-maxrate", "-bufsize"] {
            assert!(
                !args.iter().any(|a| a == flag),
                "unexpected {flag} in default args"
            );
        }
    }

    #[test]
    fn ffmpeg_args_support_mov_webm_gif_and_hw_h264() {
        fn value_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
            args.iter()
                .rposition(|a| a == flag)
                .map(|i| args[i + 1].as_str())
        }

        // ProRes 4444 .mov with alpha
        let mov_spec = minimal_spec(serde_json::json!("overlay.mov"));
        assert!(mov_spec.output.format().preserves_alpha());
        let mov_args = build_ffmpeg_args(&mov_spec, &[], "overlay.mov");
        assert_eq!(value_after(&mov_args, "-c:v"), Some("prores_ks"));
        assert_eq!(value_after(&mov_args, "-pix_fmt"), Some("yuva444p10le"));
        assert_eq!(value_after(&mov_args, "-profile:v"), Some("4"));

        // VP9 .webm with alpha + opus audio
        let webm_spec = minimal_spec(serde_json::json!({
            "path": "clip.webm",
            "encode": { "crf": 24 }
        }));
        assert!(webm_spec.output.format().preserves_alpha());
        let webm_args = build_ffmpeg_args(
            &webm_spec,
            &[ResolvedAudioClip {
                path: "bgm.m4a".to_string(),
                start: 0.0,
                duration: 1.0,
                trim_start: 0.0,
                volume: 1.0,
                fade_in: 0.0,
                fade_out: 0.0,
                loop_audio: false,
            }],
            "clip.webm",
        );
        assert_eq!(value_after(&webm_args, "-c:v"), Some("libvpx-vp9"));
        assert_eq!(value_after(&webm_args, "-pix_fmt"), Some("yuva420p"));
        assert_eq!(value_after(&webm_args, "-auto-alt-ref"), Some("0"));
        assert_eq!(value_after(&webm_args, "-crf"), Some("24"));
        assert_eq!(value_after(&webm_args, "-c:a"), Some("libopus"));

        // Animated .gif with transparency palette
        let gif_spec = minimal_spec(serde_json::json!("loop.gif"));
        assert!(gif_spec.output.format().preserves_alpha());
        assert!(!gif_spec.output.format().supports_audio());
        let gif_args = build_ffmpeg_args(&gif_spec, &[], "loop.gif");
        let fc = value_after(&gif_args, "-filter_complex").unwrap();
        assert!(fc.contains("palettegen=reserve_transparent=1"), "{fc}");
        assert!(fc.contains("paletteuse"), "{fc}");

        // Hardware H.264 .mp4 (with crf, and with max_bitrate-only)
        let hw_spec = minimal_spec(serde_json::json!({
            "path": "fast.mp4",
            "encode": { "hw": true, "crf": 25 }
        }));
        let hw_args = build_ffmpeg_args(&hw_spec, &[], "fast.mp4");
        #[cfg(target_os = "macos")]
        {
            assert_eq!(value_after(&hw_args, "-c:v"), Some("h264_videotoolbox"));
            assert!(value_after(&hw_args, "-q:v").is_some());
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(value_after(&hw_args, "-c:v"), Some("h264_nvenc"));
            assert_eq!(value_after(&hw_args, "-rc"), Some("vbr"));
            assert_eq!(value_after(&hw_args, "-b:v"), Some("0"));
            assert_eq!(value_after(&hw_args, "-cq"), Some("25"));
        }

        let hw_cap = minimal_spec(serde_json::json!({
            "path": "capped.mp4",
            "encode": { "hw": true, "max_bitrate": "8M" }
        }));
        let hw_cap_args = build_ffmpeg_args(&hw_cap, &[], "capped.mp4");
        assert_eq!(value_after(&hw_cap_args, "-b:v"), Some("8000000"));
        assert_eq!(value_after(&hw_cap_args, "-maxrate"), Some("8000000"));
    }

    #[test]
    fn apply_override_coerces_types_and_creates_nested_paths() {
        let mut json = serde_json::json!({});
        apply_override(&mut json, "composition.width", "1920").unwrap();
        apply_override(&mut json, "composition.label", "hello").unwrap();
        apply_override(&mut json, "flag", "true").unwrap();
        assert_eq!(json["composition"]["width"], 1920);
        assert_eq!(json["composition"]["label"], "hello");
        assert_eq!(json["flag"], true);
    }

    #[test]
    fn render_aborts_immediately_when_cancelled() {
        let spec = minimal_spec(serde_json::json!("out.png"));
        let opts = RenderOptions {
            cancel: Some(Arc::new(AtomicBool::new(true))),
            ..Default::default()
        };
        let err = render(spec, &opts, &|_| {})
            .err()
            .expect("expected render to abort when cancelled");
        assert!(
            matches!(err, RenderError::Cancelled),
            "expected RenderError::Cancelled, got {:?}",
            err
        );
    }

    #[test]
    fn documented_specs_and_fixtures_validate() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

        // 1. Every .json and .kdl fixture in tests/fixtures/ must parse and pass validation.
        let mut fixture_count = 0;
        for entry in std::fs::read_dir(root.join("tests/fixtures")).unwrap() {
            let path = entry.unwrap().path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if ext == "json" || ext == "kdl" {
                let raw = load_spec_file(&path)
                    .unwrap_or_else(|e| panic!("fixture {:?} failed to parse: {}", path, e));
                finalize_spec(raw)
                    .unwrap_or_else(|e| panic!("fixture {:?} failed validation: {}", path, e));
                fixture_count += 1;
            }
        }
        assert!(fixture_count > 0, "expected fixtures in tests/fixtures/");

        // 1b. Showcase demo spec and custom WGSL shader must also validate.
        let showcase_spec = load_spec_file(&root.join("examples/showcase/showcase.kdl"))
            .expect("showcase.kdl failed to parse");
        finalize_spec(showcase_spec).expect("showcase.kdl failed validation");
        let showcase_wgsl =
            std::fs::read_to_string(root.join("examples/showcase/shaders/vignette_grade.wgsl"))
                .expect("vignette_grade.wgsl unreadable");
        let module = parse_and_validate_wgsl("vignette_grade", &showcase_wgsl)
            .expect("vignette_grade.wgsl failed WGSL validation");
        reflect_custom_params_layout("vignette_grade", &module, 3, 1024)
            .expect("vignette_grade.wgsl failed uniform reflection")
            .expect("vignette_grade.wgsl expected CustomParams layout");

        // 2. Every complete JSON / KDL spec block in documentation must pass validation.
        let mut doc_spec_count = 0;
        for rel in [
            "README.md",
            "SPEC.md",
            "KDL.md",
            ".claude/skills/render/SKILL.md",
        ] {
            let text = std::fs::read_to_string(root.join(rel)).unwrap();
            let mut rest = text.as_str();
            while let Some(start) = rest.find("```") {
                rest = &rest[start + 3..];
                let Some(nl) = rest.find('\n') else { break };
                let lang = rest[..nl].trim();
                rest = &rest[nl + 1..];
                let Some(end) = rest.find("```") else { break };
                let code = &rest[..end];
                rest = &rest[end + 3..];

                if lang == "json" && code.contains("\"version\"") && code.contains("\"tracks\"") {
                    let raw = spec_json_from_str(code, false)
                        .unwrap_or_else(|e| panic!("{rel} JSON example failed to parse: {e}"));
                    finalize_spec(raw)
                        .unwrap_or_else(|e| panic!("{rel} JSON example failed validation: {e}"));
                    doc_spec_count += 1;
                } else if lang == "kdl" && code.contains("composition") && code.contains("output") {
                    let raw = spec_json_from_str(code, true)
                        .unwrap_or_else(|e| panic!("{rel} KDL example failed to parse: {e}"));
                    finalize_spec(raw)
                        .unwrap_or_else(|e| panic!("{rel} KDL example failed validation: {e}"));
                    doc_spec_count += 1;
                }
            }
        }
        assert!(
            doc_spec_count >= 4,
            "expected at least 4 complete documented specs, found {doc_spec_count}"
        );
    }
}
