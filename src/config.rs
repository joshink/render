//! Render spec deserialization, shader metadata, timeline math, preset
//! expansion, and semantic validation.
//!
//! Dynamic property evaluation (expressions, keyframes, easing) lives in
//! [`crate::eval`].

use crate::error::{RenderError, Result};
use crate::eval::{evaluate_float, evaluate_vec2, Easing, EvalContext};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};

#[derive(Deserialize, Debug, Clone)]
pub struct EffectMetadata {
    #[serde(rename = "type")]
    pub effect_type: String,
    pub params: Vec<EffectParamMetadata>,
    #[serde(default)]
    pub spot_checks: Vec<SpotCheckMetadata>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct EffectParamMetadata {
    pub name: String,
    #[serde(default)]
    pub target: String,
    #[serde(rename = "type")]
    pub param_type: String,
    pub default: f32,
}

impl EffectParamMetadata {
    pub fn target_name(&self) -> &str {
        if self.target.is_empty() {
            &self.name
        } else {
            &self.target
        }
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct SpotCheckMetadata {
    pub time_start: f32,
    pub time_step: f32,
    pub param_name: Option<String>,
    pub format: String,
}

#[derive(Deserialize, Debug, Clone)]
pub struct TransitionMetadata {
    #[serde(rename = "type")]
    pub transition_type: String,
    pub params: Vec<EffectParamMetadata>,
    #[serde(default)]
    pub spot_checks: Vec<SpotCheckMetadata>,
}

/// Effect/transition metadata extracted from the WGSL shaders compiled for a
/// single render. Owned by the render's pipeline state (not a process-wide
/// static) so concurrent jobs — which may declare same-named custom shaders
/// with different parameter layouts — can never observe each other's metadata.
#[derive(Debug, Clone, Default)]
pub struct ShaderRegistry {
    pub effects: Vec<EffectMetadata>,
    pub transitions: Vec<TransitionMetadata>,
}

impl ShaderRegistry {
    /// Registers effect metadata, replacing any existing entry of the same type.
    pub fn register_effect(&mut self, meta: EffectMetadata) {
        if let Some(existing) = self
            .effects
            .iter_mut()
            .find(|m| m.effect_type == meta.effect_type)
        {
            *existing = meta;
        } else {
            self.effects.push(meta);
        }
    }

    /// Registers transition metadata, replacing any existing entry of the same type.
    pub fn register_transition(&mut self, meta: TransitionMetadata) {
        if let Some(existing) = self
            .transitions
            .iter_mut()
            .find(|m| m.transition_type == meta.transition_type)
        {
            *existing = meta;
        } else {
            self.transitions.push(meta);
        }
    }

    pub fn find_effect(&self, effect_type: &str) -> Option<&EffectMetadata> {
        self.effects.iter().find(|m| m.effect_type == effect_type)
    }

    pub fn find_transition(&self, transition_type: &str) -> Option<&TransitionMetadata> {
        self.transitions
            .iter()
            .find(|m| m.transition_type == transition_type)
    }
}

fn extract_tagged_block(wgsl: &str, tag: &str) -> Option<String> {
    let content_start = wgsl.find(tag)? + tag.len();
    let end = wgsl[content_start..].find("*/")?;
    Some(wgsl[content_start..content_start + end].trim().to_string())
}

pub fn extract_transition_metadata(wgsl: &str) -> Option<String> {
    extract_tagged_block(wgsl, "/* TRANSITION_METADATA:")
}

pub fn extract_metadata(wgsl: &str) -> Option<String> {
    extract_tagged_block(wgsl, "/* EFFECTS_METADATA:")
}

// ---------------------------------------------------------------------------
// Data model — deserialized from the JSON render spec
// ---------------------------------------------------------------------------

#[derive(Deserialize, Debug, Clone)]
#[serde(untagged)]
pub enum OutputConfig {
    Simple(String),
    Detailed {
        path: String,
        credentials: Option<OutputCredentials>,
        encode: Option<EncodeConfig>,
    },
}

/// Remote output destination schemes accepted by the pipeline. The single
/// source of truth shared by the upload dispatch, the serve-mode destination
/// validation, and the CLI's mux handling.
pub const REMOTE_SCHEMES: [&str; 5] = ["s3://", "gs://", "mux://", "http://", "https://"];

/// Resolved output container / encoding mode inferred from the output path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Mp4,
    Mov,
    Webm,
    Gif,
    Image,
}

impl OutputFormat {
    /// True for multi-frame animated/video outputs encoded via FFmpeg.
    pub fn is_animated(self) -> bool {
        !matches!(self, OutputFormat::Image)
    }

    /// True when the encoded format retains straight alpha rather than
    /// discarding it (so frames should NOT be premultiplied onto black).
    pub fn preserves_alpha(self) -> bool {
        matches!(
            self,
            OutputFormat::Mov | OutputFormat::Webm | OutputFormat::Gif | OutputFormat::Image
        )
    }

    /// True when the container supports muxing audio tracks.
    pub fn supports_audio(self) -> bool {
        matches!(
            self,
            OutputFormat::Mp4 | OutputFormat::Mov | OutputFormat::Webm
        )
    }

    /// Default file extension used for temporary local staging before upload.
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Mp4 => "mp4",
            OutputFormat::Mov => "mov",
            OutputFormat::Webm => "webm",
            OutputFormat::Gif => "gif",
            OutputFormat::Image => "png",
        }
    }
}

impl OutputConfig {
    pub fn path(&self) -> &str {
        match self {
            OutputConfig::Simple(s) => s,
            OutputConfig::Detailed { path, .. } => path,
        }
    }

    pub fn credentials(&self) -> Option<&OutputCredentials> {
        match self {
            OutputConfig::Simple(_) => None,
            OutputConfig::Detailed { credentials, .. } => credentials.as_ref(),
        }
    }

    pub fn encode(&self) -> Option<&EncodeConfig> {
        match self {
            OutputConfig::Simple(_) => None,
            OutputConfig::Detailed { encode, .. } => encode.as_ref(),
        }
    }

    /// Returns the path with any query parameters stripped.
    pub fn clean_path(&self) -> &str {
        let p = self.path();
        p.split('?').next().unwrap_or(p)
    }

    /// True when the output lands somewhere remote (upload required) rather
    /// than on the local filesystem.
    pub fn is_remote(&self) -> bool {
        let p = self.path();
        REMOTE_SCHEMES.iter().any(|scheme| {
            p.get(..scheme.len())
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(scheme))
        })
    }

    pub fn is_mux(&self) -> bool {
        let p = self.path();
        p.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("mux://"))
    }

    /// Infers the output format from the destination path (or `mux://`).
    pub fn format(&self) -> OutputFormat {
        if self.is_mux() {
            return OutputFormat::Mp4;
        }
        let lower = self.clean_path().to_ascii_lowercase();
        if lower.ends_with(".mp4") {
            OutputFormat::Mp4
        } else if lower.ends_with(".mov") {
            OutputFormat::Mov
        } else if lower.ends_with(".webm") {
            OutputFormat::Webm
        } else if lower.ends_with(".gif") {
            OutputFormat::Gif
        } else {
            OutputFormat::Image
        }
    }

    /// True when the render produces a multi-frame video/animation via FFmpeg.
    pub fn is_movie(&self) -> bool {
        self.format().is_animated()
    }
}

#[derive(Deserialize, Debug, Clone)]
pub struct OutputCredentials {
    pub key: Option<String>,
    pub secret: Option<String>,
    pub region: Option<String>,
}

/// Video encode settings (primarily H.264 `.mp4`, plus `.webm` CRF/bitrate).
/// Every field is optional; absent fields keep codec defaults. Ignored for
/// still-image output.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct EncodeConfig {
    /// Constant Rate Factor: 0 (lossless) – 51 (worst), default 23 for x264.
    pub crf: Option<u8>,
    /// x264 speed/compression preset (`ultrafast` … `veryslow`, `placebo`).
    pub preset: Option<String>,
    /// Peak-bitrate cap, e.g. `"12M"` or `"8000k"`; a bare number is bits/s.
    /// Becomes ffmpeg `-maxrate` with a 2× `-bufsize` VBV window.
    pub max_bitrate: Option<String>,
    /// Opt in to platform hardware H.264 encoding (`h264_videotoolbox` on
    /// macOS, `h264_nvenc` on Linux/Windows) for `.mp4` output.
    #[serde(default)]
    pub hw: Option<bool>,
}

const X264_PRESETS: [&str; 10] = [
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
];

impl EncodeConfig {
    fn collect_errors(&self, errors: &mut Vec<String>) {
        if let Some(crf) = self.crf {
            if crf > 51 {
                errors.push(format!("output encode: crf must be 0–51, got {crf}"));
            }
        }
        if let Some(preset) = &self.preset {
            if !X264_PRESETS.contains(&preset.as_str()) {
                errors.push(format!(
                    "output encode: unknown preset '{preset}' (expected one of: {})",
                    X264_PRESETS.join(", ")
                ));
            }
        }
        if let Some(rate) = &self.max_bitrate {
            if parse_bitrate(rate).is_none() {
                errors.push(format!(
                    "output encode: max_bitrate '{rate}' is not a bitrate (expected e.g. \"12M\", \"8000k\", or bits/s)"
                ));
            }
        }
    }
}

/// Parses a bitrate string into bits per second: a number with an optional
/// `k`/`K` (×1 000) or `m`/`M` (×1 000 000) suffix.
pub fn parse_bitrate(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, mult) = match s.char_indices().last()? {
        (i, 'k') | (i, 'K') => (&s[..i], 1_000u64),
        (i, 'm') | (i, 'M') => (&s[..i], 1_000_000),
        _ => (s, 1),
    };
    let v: f64 = num.parse().ok()?;
    if !v.is_finite() || v <= 0.0 {
        return None;
    }
    Some((v * mult as f64) as u64)
}

/// Root specification for a render job.
#[derive(Deserialize, Debug, Clone)]
pub struct RenderSpec {
    pub version: String,
    pub output: OutputConfig,
    pub composition: Composition,
    pub assets: HashMap<String, Asset>,
    #[serde(default)]
    pub presets: Option<Vec<PresetDef>>,
    pub tracks: Vec<Track>,
    pub audio_tracks: Option<Vec<AudioTrack>>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct PresetInput {
    pub name: String,
    #[serde(rename = "type")]
    pub input_type: String,
    #[serde(rename = "defaultValue")]
    pub default_value: serde_json::Value,
}

#[derive(Deserialize, Debug, Clone)]
pub struct PresetDef {
    pub name: String,
    pub inputs: Vec<PresetInput>,
    pub filters: Vec<Effect>,
}

/// Output dimensions, frame rate, and total duration of the composition.
#[derive(Deserialize, Debug, Clone)]
pub struct Composition {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub duration: f32,
}

/// A named asset referenced by clips (video, image, audio, shader, LUT, or font).
#[derive(Deserialize, Debug, Clone)]
#[serde(tag = "type")]
pub enum Asset {
    #[serde(rename = "video")]
    Video { path: String },
    #[serde(rename = "image")]
    Image { path: String },
    #[serde(rename = "audio")]
    Audio { path: String },
    #[serde(rename = "shader")]
    Shader { path: String },
    #[serde(rename = "lut")]
    Lut { path: String },
    #[serde(rename = "font")]
    Font { path: String },
}

impl Asset {
    pub fn path(&self) -> &str {
        match self {
            Asset::Video { path }
            | Asset::Image { path }
            | Asset::Audio { path }
            | Asset::Shader { path }
            | Asset::Lut { path }
            | Asset::Font { path } => path,
        }
    }

    pub fn path_mut(&mut self) -> &mut String {
        match self {
            Asset::Video { path }
            | Asset::Image { path }
            | Asset::Audio { path }
            | Asset::Shader { path }
            | Asset::Lut { path }
            | Asset::Font { path } => path,
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match self {
            Asset::Video { .. } => "Video",
            Asset::Image { .. } => "Image",
            Asset::Audio { .. } => "Audio",
            Asset::Shader { .. } => "Shader",
            Asset::Lut { .. } => "LUT",
            Asset::Font { .. } => "Font",
        }
    }
}

/// A visual track containing an ordered sequence of clips and optional transitions.
#[derive(Deserialize, Debug, Clone)]
pub struct Track {
    pub id: String,
    #[serde(default)]
    pub start: f32,
    pub clips: Vec<Clip>,
    #[serde(default)]
    pub transitions: Vec<Transition>,
}

fn default_audio_volume() -> f32 {
    1.0
}

/// An audio track containing an ordered sequence of audio clips.
#[derive(Deserialize, Debug, Clone)]
pub struct AudioTrack {
    pub id: String,
    #[serde(default)]
    pub start: f32,
    #[serde(default = "default_audio_volume")]
    pub volume: f32,
    pub clips: Vec<AudioClip>,
}

/// A single audio clip referencing an audio or video asset.
#[derive(Deserialize, Debug, Clone)]
pub struct AudioClip {
    pub id: String,
    pub asset: String,
    pub duration: f32,
    #[serde(default)]
    pub offset: f32,
    #[serde(default)]
    pub trim_start: f32,
    #[serde(default = "default_audio_volume")]
    pub volume: f32,
    #[serde(default)]
    pub fade_in: f32,
    #[serde(default)]
    pub fade_out: f32,
    #[serde(rename = "loop", default)]
    pub loop_audio: bool,
}

/// Resolved audio clip ready for FFmpeg filtergraph generation.
#[derive(Debug, Clone)]
pub struct ResolvedAudioClip {
    pub path: String,
    pub start: f32,
    pub duration: f32,
    pub trim_start: f32,
    pub volume: f32,
    pub fade_in: f32,
    pub fade_out: f32,
    pub loop_audio: bool,
}

/// Discriminant for the kind of content a clip renders.
#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClipType {
    Media,
    Solid,
    Text,
    Effect,
}

/// Media clip scaling mode relative to the composition canvas.
#[derive(Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode {
    #[default]
    Fit,
    Fill,
    Natural,
    Stretch,
}

/// Porter-Duff / Photoshop-style blend mode applied when compositing a clip.
#[derive(Deserialize, Debug, Clone, Copy, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
}

impl BlendMode {
    pub fn as_u32(self) -> u32 {
        self as u32
    }
}

/// A single visual clip on a track.
#[derive(Deserialize, Debug, Clone)]
pub struct Clip {
    pub id: String,
    #[serde(rename = "type")]
    pub clip_type: ClipType,
    pub asset: Option<String>,
    pub duration: f32,
    #[serde(default)]
    pub offset: f32,
    #[serde(default)]
    pub trim_start: f32,
    #[serde(default)]
    pub scale_mode: Option<ScaleMode>,
    #[serde(default)]
    pub solid_params: Option<SolidParams>,
    #[serde(default)]
    pub text_params: Option<TextParams>,
    #[serde(default)]
    pub transform: Option<Transform>,
    #[serde(default)]
    pub effects: Vec<Effect>,
    #[serde(default)]
    pub shader: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub blend_mode: Option<BlendMode>,
    #[serde(default)]
    pub corner_radius: Option<serde_json::Value>,
    #[serde(default)]
    pub params: Option<HashMap<String, serde_json::Value>>,
}

/// Parameters for a solid-color clip (RGBA, each component 0.0–1.0).
#[derive(Deserialize, Debug, Clone)]
pub struct SolidParams {
    pub color: [f32; 4],
}

/// Parameters for a text clip including font selection and styling.
#[derive(Deserialize, Debug, Clone)]
pub struct TextParams {
    pub text: Option<String>,
    pub font: Option<String>,
    pub font_size: Option<serde_json::Value>,
    pub color: Option<[f32; 4]>,
    #[serde(default)]
    pub axes: Option<HashMap<String, serde_json::Value>>,
    #[serde(default)]
    pub shadow_color: Option<serde_json::Value>,
    #[serde(default)]
    pub shadow_offset: Option<serde_json::Value>,

    pub kind: Option<String>,
    pub body: Option<LayoutNode>,

    #[serde(default)]
    pub entrance: Option<TextTransition>,
    #[serde(default)]
    pub exit: Option<TextTransition>,
}

#[derive(Deserialize, Debug, Clone)]
pub struct TextTransition {
    #[serde(rename = "type")]
    pub transition_type: String,
    #[serde(default = "default_granularity")]
    pub granularity: std::borrow::Cow<'static, str>,
    #[serde(default)]
    pub delay: f32,
    pub duration: f32,
    #[serde(default)]
    pub easing: Easing,
    #[serde(default)]
    pub start_transform: Option<TextStartTransform>,
}

#[derive(Deserialize, Debug, Clone, Default)]
pub struct TextStartTransform {
    #[serde(default)]
    pub position_offset: Option<[f32; 2]>,
    #[serde(default)]
    pub scale: Option<serde_json::Value>,
    #[serde(default)]
    pub rotation: Option<f32>,
    #[serde(default)]
    pub opacity: Option<f32>,
}

fn default_granularity() -> std::borrow::Cow<'static, str> {
    std::borrow::Cow::Borrowed("letter")
}

/// A node in the text layout tree.
#[derive(Deserialize, Debug, Clone, Default)]
pub struct LayoutNode {
    #[serde(rename = "type", alias = "kind")]
    pub r#type: String,
    #[serde(default)]
    pub spacing: Option<serde_json::Value>,
    #[serde(default)]
    pub alignment: Option<String>,
    #[serde(default)]
    pub children: Option<Vec<LayoutNode>>,
    #[serde(default)]
    pub padding: Option<serde_json::Value>,
    #[serde(default)]
    pub size: Option<serde_json::Value>,
    #[serde(default)]
    pub width: Option<serde_json::Value>,
    #[serde(default)]
    pub height: Option<serde_json::Value>,
    #[serde(default)]
    pub background: Option<serde_json::Value>,
    #[serde(default)]
    pub corner_radius: Option<serde_json::Value>,
    #[serde(default)]
    pub border_width: Option<serde_json::Value>,
    #[serde(default)]
    pub border_color: Option<serde_json::Value>,
    #[serde(default)]
    pub text: Option<serde_json::Value>,
    #[serde(default)]
    pub font: Option<String>,
    #[serde(default)]
    pub font_size: Option<serde_json::Value>,
    #[serde(default)]
    pub color: Option<serde_json::Value>,
    #[serde(default)]
    pub shadow_color: Option<serde_json::Value>,
    #[serde(default)]
    pub shadow_offset: Option<serde_json::Value>,
    #[serde(default)]
    pub axes: Option<HashMap<String, serde_json::Value>>,
}

/// Spatial transform properties (position, scale, rotation, opacity).
#[derive(Deserialize, Debug, Clone)]
pub struct Transform {
    pub position: Option<serde_json::Value>,
    pub scale: Option<serde_json::Value>,
    pub rotation: Option<serde_json::Value>,
    pub opacity: Option<serde_json::Value>,
}

/// A named post-processing effect applied to a clip.
#[derive(Deserialize, Debug, Clone)]
pub struct Effect {
    #[serde(rename = "type")]
    pub effect_type: String,
    pub shader: Option<String>,
    #[serde(default)]
    pub preset: Option<String>,
    #[serde(default)]
    pub params: Option<HashMap<String, serde_json::Value>>,
}

/// A transition between two clips, driven by a shader.
#[derive(Deserialize, Debug, Clone)]
pub struct Transition {
    pub id: String,
    #[serde(rename = "type")]
    pub transition_type: String,
    pub shader: Option<String>,
    #[serde(default)]
    pub start: Option<f32>,
    pub duration: f32,
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub params: Option<HashMap<String, serde_json::Value>>,
}

/// GPU-side uniform block for the compositor shader.
///
/// **Alignment contract**: `#[repr(C)]` with `_padding` to maintain a
/// total size that is a multiple of 16 bytes (std140 / WGSL uniform layout).
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct CompositorParams {
    pub position: [f32; 2],
    pub scale: [f32; 2],
    pub rotation: f32,
    pub opacity: f32,
    pub clip_type: u32,
    pub blend_mode: u32,
    pub grayscale: u32,
    pub brightness: f32,
    pub corner_radius: f32,
    pub _padding: u32,
    pub solid_color: [f32; 4],
}

// ---------------------------------------------------------------------------
// Deduplicated clip start-time computation
// ---------------------------------------------------------------------------

trait HasDurationAndOffset {
    fn duration(&self) -> f32;
    fn offset(&self) -> f32;
}

impl HasDurationAndOffset for Clip {
    fn duration(&self) -> f32 {
        self.duration
    }
    fn offset(&self) -> f32 {
        self.offset
    }
}

impl HasDurationAndOffset for AudioClip {
    fn duration(&self) -> f32 {
        self.duration
    }
    fn offset(&self) -> f32 {
        self.offset
    }
}

fn compute_clip_start_times<T: HasDurationAndOffset>(start: f32, clips: &[T]) -> Vec<f32> {
    let mut start_times = Vec::with_capacity(clips.len());
    let mut current_time = start;
    for clip in clips {
        current_time += clip.offset().max(0.0);
        start_times.push(current_time);
        current_time += clip.duration();
    }
    start_times
}

impl Track {
    pub fn get_clip_start_times(&self) -> Vec<f32> {
        compute_clip_start_times(self.start, &self.clips)
    }

    pub fn resolve_transitions(&self) -> Vec<(Transition, f32)> {
        let clip_starts = self.get_clip_start_times();
        let mut resolved = Vec::new();
        for tr in &self.transitions {
            let implicit_start = self
                .clips
                .iter()
                .position(|c| c.id == tr.to)
                .map(|idx| clip_starts[idx] - tr.duration * 0.5);
            let Some(start_time) = tr.start.or(implicit_start) else {
                log::error!(
                    "Transition '{}' in track '{}' references unknown clip '{}'; skipping it",
                    tr.id,
                    self.id,
                    tr.to
                );
                continue;
            };
            resolved.push((tr.clone(), start_time));
        }
        resolved
    }
}

impl AudioTrack {
    pub fn get_clip_start_times(&self) -> Vec<f32> {
        compute_clip_start_times(self.start, &self.clips)
    }
}

// ---------------------------------------------------------------------------
// Effect parameter helper
// ---------------------------------------------------------------------------

fn read_effect_float(effect: &Effect, key: &str, ctx: EvalContext, default: f32) -> f32 {
    effect
        .params
        .as_ref()
        .and_then(|map| map.get(key))
        .map(|val| evaluate_float(val, ctx, default))
        .unwrap_or(default)
}

// ---------------------------------------------------------------------------
// RenderSpec validation, preset expansion, and queries
// ---------------------------------------------------------------------------

impl RenderSpec {
    /// Validates composition settings, encode settings, required clip fields,
    /// and every cross-reference (clip → asset, transition → clip,
    /// effect/clip → preset, text → font asset), reporting all problems at once.
    pub fn validate(&self) -> Result<()> {
        let mut errors = Vec::new();

        if self.composition.width == 0 || self.composition.height == 0 {
            errors.push(format!(
                "composition: width and height must be positive, got {}x{}",
                self.composition.width, self.composition.height
            ));
        }
        if self.composition.fps == 0 {
            errors.push("composition: fps must be positive, got 0".to_string());
        }
        if !self.composition.duration.is_finite() || self.composition.duration < 0.0 {
            errors.push(format!(
                "composition: duration must be a finite non-negative number, got {}",
                self.composition.duration
            ));
        }
        if self.output.path().trim().is_empty() {
            errors.push("output: path must not be empty".to_string());
        }

        if let Some(encode) = self.output.encode() {
            encode.collect_errors(&mut errors);
        }

        for track in &self.tracks {
            let clip_ids: HashSet<&str> = track.clips.iter().map(|c| c.id.as_str()).collect();

            for clip in &track.clips {
                let context = format!("track '{}', clip '{}'", track.id, clip.id);
                if !clip.duration.is_finite() || clip.duration <= 0.0 {
                    errors.push(format!(
                        "{context}: duration must be finite and positive, got {}",
                        clip.duration
                    ));
                }
                if !clip.offset.is_finite() || clip.offset < 0.0 {
                    errors.push(format!(
                        "{context}: offset must be finite and non-negative, got {}",
                        clip.offset
                    ));
                }
                if !clip.trim_start.is_finite() || clip.trim_start < 0.0 {
                    errors.push(format!(
                        "{context}: trim_start must be finite and non-negative, got {}",
                        clip.trim_start
                    ));
                }

                match clip.clip_type {
                    ClipType::Media => {
                        if clip.asset.is_none() {
                            errors.push(format!("{context}: media clip is missing `asset`"));
                        }
                    }
                    ClipType::Solid => {
                        if clip.solid_params.is_none() {
                            errors.push(format!("{context}: solid clip is missing `solid_params`"));
                        }
                    }
                    ClipType::Text => {
                        if clip.text_params.is_none() {
                            errors.push(format!("{context}: text clip is missing `text_params`"));
                        }
                    }
                    ClipType::Effect => {}
                }

                if let Some(asset_id) = &clip.asset {
                    match self.assets.get(asset_id) {
                        None => {
                            errors.push(format!("{context}: references unknown asset '{asset_id}'"))
                        }
                        Some(asset) => {
                            if clip.clip_type == ClipType::Media
                                && !matches!(asset, Asset::Video { .. } | Asset::Image { .. })
                            {
                                errors.push(format!(
                                    "{context}: media clip references asset '{asset_id}', which is not a video or image"
                                ));
                            }
                        }
                    }
                }
                if let Some(preset) = &clip.preset {
                    self.check_preset_ref(preset, &context, &mut errors, &mut Vec::new());
                }
                self.check_effect_presets(&clip.effects, &context, &mut errors, &mut Vec::new());
                if let Some(text) = &clip.text_params {
                    if let Some(font) = &text.font {
                        self.check_font_ref(font, &context, &mut errors);
                    }
                    if let Some(body) = &text.body {
                        self.check_layout_fonts(body, &context, &mut errors);
                    }
                }
            }

            for tr in &track.transitions {
                if !tr.duration.is_finite() || tr.duration <= 0.0 {
                    errors.push(format!(
                        "track '{}': transition '{}' duration must be finite and positive, got {}",
                        track.id, tr.id, tr.duration
                    ));
                }
                for (field, target) in [("from", &tr.from), ("to", &tr.to)] {
                    if !clip_ids.contains(target.as_str()) {
                        let listed: Vec<&str> = track.clips.iter().map(|c| c.id.as_str()).collect();
                        errors.push(format!(
                            "track '{}': transition '{}' `{field}` references unknown clip '{target}' (clips in track: {})",
                            track.id,
                            tr.id,
                            if listed.is_empty() {
                                "<none>".to_string()
                            } else {
                                listed.join(", ")
                            }
                        ));
                    }
                }
            }
        }

        if let Some(audio_tracks) = &self.audio_tracks {
            for track in audio_tracks {
                if !track.volume.is_finite() || track.volume < 0.0 {
                    errors.push(format!(
                        "audio track '{}': volume must be finite and non-negative, got {}",
                        track.id, track.volume
                    ));
                }
                for clip in &track.clips {
                    if !clip.duration.is_finite() || clip.duration <= 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': duration must be finite and positive, got {}",
                            track.id, clip.id, clip.duration
                        ));
                    }
                    if !clip.offset.is_finite() || clip.offset < 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': offset must be finite and non-negative, got {}",
                            track.id, clip.id, clip.offset
                        ));
                    }
                    if !clip.trim_start.is_finite() || clip.trim_start < 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': trim_start must be finite and non-negative, got {}",
                            track.id, clip.id, clip.trim_start
                        ));
                    }
                    if !clip.volume.is_finite() || clip.volume < 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': volume must be finite and non-negative, got {}",
                            track.id, clip.id, clip.volume
                        ));
                    }
                    if !clip.fade_in.is_finite() || clip.fade_in < 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': fade_in must be finite and non-negative, got {}",
                            track.id, clip.id, clip.fade_in
                        ));
                    }
                    if !clip.fade_out.is_finite() || clip.fade_out < 0.0 {
                        errors.push(format!(
                            "audio track '{}', clip '{}': fade_out must be finite and non-negative, got {}",
                            track.id, clip.id, clip.fade_out
                        ));
                    }
                    match self.assets.get(&clip.asset) {
                        None => errors.push(format!(
                            "audio track '{}', clip '{}': references unknown asset '{}'",
                            track.id, clip.id, clip.asset
                        )),
                        Some(Asset::Audio { .. }) | Some(Asset::Video { .. }) => {}
                        Some(_) => errors.push(format!(
                            "audio track '{}', clip '{}': asset '{}' is not an audio or video asset",
                            track.id, clip.id, clip.asset
                        )),
                    }
                }
            }
        }

        if let Some(presets) = &self.presets {
            for def in presets {
                self.check_effect_presets(
                    &def.filters,
                    &format!("preset '{}'", def.name),
                    &mut errors,
                    &mut vec![def.name.clone()],
                );
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(RenderError::Validation(format!(
                "Spec validation failed with {} error{}:\n  - {}",
                errors.len(),
                if errors.len() == 1 { "" } else { "s" },
                errors.join("\n  - ")
            )))
        }
    }

    fn check_font_ref(&self, font_id: &str, context: &str, errors: &mut Vec<String>) {
        if font_id.is_empty() {
            return;
        }
        match self.assets.get(font_id) {
            None => errors.push(format!(
                "{context}: references unknown font asset '{font_id}'"
            )),
            Some(Asset::Font { .. }) => {}
            Some(_) => errors.push(format!(
                "{context}: asset '{font_id}' is used as a font but is not a font asset"
            )),
        }
    }

    fn check_layout_fonts(&self, node: &LayoutNode, context: &str, errors: &mut Vec<String>) {
        if let Some(font) = &node.font {
            self.check_font_ref(font, context, errors);
        }
        if let Some(children) = &node.children {
            for child in children {
                self.check_layout_fonts(child, context, errors);
            }
        }
    }

    fn check_effect_presets(
        &self,
        effects: &[Effect],
        context: &str,
        errors: &mut Vec<String>,
        visiting: &mut Vec<String>,
    ) {
        for effect in effects {
            if effect.effect_type == "preset" || effect.preset.is_some() {
                let name = effect.preset.as_ref().unwrap_or(&effect.effect_type);
                self.check_preset_ref(name, context, errors, visiting);
            }
        }
    }

    fn check_preset_ref(
        &self,
        name: &str,
        context: &str,
        errors: &mut Vec<String>,
        visiting: &mut Vec<String>,
    ) {
        if visiting.iter().any(|n| n == name) {
            errors.push(format!(
                "{context}: preset cycle detected ({} → {name})",
                visiting.join(" → ")
            ));
            return;
        }
        if visiting.len() > 5 {
            errors.push(format!(
                "{context}: preset nesting deeper than 5 levels ({} → {name})",
                visiting.join(" → ")
            ));
            return;
        }
        let def = self
            .presets
            .as_ref()
            .and_then(|list| list.iter().find(|p| p.name == name));
        match def {
            None => {
                let known: Vec<&str> = self
                    .presets
                    .as_ref()
                    .map(|l| l.iter().map(|p| p.name.as_str()).collect())
                    .unwrap_or_default();
                errors.push(format!(
                    "{context}: references unknown preset '{name}'{}",
                    if known.is_empty() {
                        String::new()
                    } else {
                        format!(" (known presets: {})", known.join(", "))
                    }
                ));
            }
            Some(def) => {
                visiting.push(name.to_string());
                self.check_effect_presets(
                    &def.filters,
                    &format!("preset '{}'", def.name),
                    errors,
                    visiting,
                );
                visiting.pop();
            }
        }
    }

    /// Collects every shader pipeline id this spec can dispatch at render time.
    pub fn collect_required_shader_ids(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        for track in &self.tracks {
            for clip in &track.clips {
                let context = format!("track '{}', clip '{}'", track.id, clip.id);
                if clip.clip_type == ClipType::Effect {
                    if let Some(shader) = &clip.shader {
                        out.push((context.clone(), shader.clone()));
                    } else if let Some(preset) = &clip.preset {
                        self.collect_preset_shader_ids(preset, &context, &mut out, &mut Vec::new());
                    }
                }
                self.collect_effect_shader_ids(&clip.effects, &context, &mut out, &mut Vec::new());
            }
            for tr in &track.transitions {
                let id = tr
                    .shader
                    .clone()
                    .unwrap_or_else(|| tr.transition_type.clone());
                out.push((format!("track '{}', transition '{}'", track.id, tr.id), id));
            }
        }
        out
    }

    fn collect_effect_shader_ids(
        &self,
        effects: &[Effect],
        context: &str,
        out: &mut Vec<(String, String)>,
        visiting: &mut Vec<String>,
    ) {
        for effect in effects {
            if effect.effect_type == "preset" || effect.preset.is_some() {
                let name = effect.preset.as_ref().unwrap_or(&effect.effect_type);
                self.collect_preset_shader_ids(name, context, out, visiting);
            } else {
                let id = effect
                    .shader
                    .clone()
                    .unwrap_or_else(|| effect.effect_type.clone());
                out.push((context.to_string(), id));
            }
        }
    }

    fn collect_preset_shader_ids(
        &self,
        name: &str,
        context: &str,
        out: &mut Vec<(String, String)>,
        visiting: &mut Vec<String>,
    ) {
        if visiting.iter().any(|n| n == name) || visiting.len() > 5 {
            return;
        }
        let Some(def) = self
            .presets
            .as_ref()
            .and_then(|list| list.iter().find(|p| p.name == name))
        else {
            return;
        };
        visiting.push(name.to_string());
        self.collect_effect_shader_ids(&def.filters, context, out, visiting);
        visiting.pop();
    }

    /// Recursively expands all presets in a list of effects into concrete effects.
    pub fn expand_effects(
        &self,
        effects: &[Effect],
        ctx: EvalContext,
        depth: usize,
    ) -> Vec<Effect> {
        if depth > 5 {
            log::error!("Preset nesting exceeded depth 5; dropping the remaining effects");
            return Vec::new();
        }
        let mut expanded = Vec::new();
        for effect in effects {
            if effect.effect_type == "preset" || effect.preset.is_some() {
                let preset_name = effect.preset.as_ref().unwrap_or(&effect.effect_type);
                let preset_def = self
                    .presets
                    .as_ref()
                    .and_then(|list| list.iter().find(|p| &p.name == preset_name));
                if let Some(def) = preset_def {
                    let mut resolved_inputs = HashMap::new();
                    for input in &def.inputs {
                        let val = effect
                            .params
                            .as_ref()
                            .and_then(|p| p.get(&input.name))
                            .unwrap_or(&input.default_value);

                        let resolved_val = match input.input_type.as_str() {
                            "float" => serde_json::Value::from(evaluate_float(val, ctx, 0.0)),
                            "vec2" => {
                                let v = evaluate_vec2(val, ctx, [0.0, 0.0]);
                                serde_json::Value::from(v.to_vec())
                            }
                            _ => {
                                if let Some(f) = val.as_f64() {
                                    serde_json::Value::from(f)
                                } else {
                                    val.clone()
                                }
                            }
                        };
                        resolved_inputs.insert(input.name.clone(), resolved_val);
                    }

                    let mut sub_filters = Vec::new();
                    for filter in &def.filters {
                        let mut resolved_filter = filter.clone();
                        if let Some(ref params) = filter.params {
                            let mut resolved_params = HashMap::new();
                            for (key, val) in params {
                                let new_val = self.substitute_value(val, &resolved_inputs);
                                resolved_params.insert(key.clone(), new_val);
                            }
                            resolved_filter.params = Some(resolved_params);
                        }
                        sub_filters.push(resolved_filter);
                    }

                    let expanded_sub = self.expand_effects(&sub_filters, ctx, depth + 1);
                    expanded.extend(expanded_sub);
                } else {
                    log::error!("Preset '{}' not found in RenderSpec presets!", preset_name);
                }
            } else {
                expanded.push(effect.clone());
            }
        }
        expanded
    }

    fn substitute_value(
        &self,
        val: &serde_json::Value,
        resolved_inputs: &HashMap<String, serde_json::Value>,
    ) -> serde_json::Value {
        match val {
            serde_json::Value::String(s) => {
                if let Some(name) = s.strip_prefix('$') {
                    if let Some(resolved) = resolved_inputs.get(name) {
                        return resolved.clone();
                    }
                }
                // Replace `$name` tokens respecting identifier boundaries so a
                // short input like `$x` cannot corrupt a longer one like `$x_scale`.
                let mut out = String::with_capacity(s.len());
                let mut rest = s.as_str();
                while let Some(pos) = rest.find('$') {
                    out.push_str(&rest[..pos]);
                    let after_dollar = &rest[pos + 1..];
                    let ident_len = after_dollar
                        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                        .unwrap_or(after_dollar.len());
                    let ident = &after_dollar[..ident_len];
                    if let Some(resolved) = resolved_inputs.get(ident) {
                        match resolved {
                            serde_json::Value::String(inner_s) => out.push_str(inner_s),
                            _ => out.push_str(&resolved.to_string()),
                        }
                        rest = &after_dollar[ident_len..];
                    } else {
                        out.push('$');
                        rest = after_dollar;
                    }
                }
                out.push_str(rest);
                serde_json::Value::String(out)
            }
            serde_json::Value::Object(obj) => {
                let mut new_obj = serde_json::Map::new();
                for (k, v) in obj {
                    new_obj.insert(k.clone(), self.substitute_value(v, resolved_inputs));
                }
                serde_json::Value::Object(new_obj)
            }
            serde_json::Value::Array(arr) => {
                let mut new_arr = Vec::new();
                for item in arr {
                    new_arr.push(self.substitute_value(item, resolved_inputs));
                }
                serde_json::Value::Array(new_arr)
            }
            _ => val.clone(),
        }
    }

    pub fn get_input_path(&self) -> Option<String> {
        for track in &self.tracks {
            for clip in &track.clips {
                if clip.clip_type == ClipType::Media {
                    if let Some(ref asset_id) = clip.asset {
                        if let Some(Asset::Image { path } | Asset::Video { path }) =
                            self.assets.get(asset_id)
                        {
                            return Some(path.clone());
                        }
                    }
                }
            }
        }
        None
    }

    pub fn get_audio_clips(&self) -> Vec<ResolvedAudioClip> {
        let mut list = Vec::new();
        if let Some(ref tracks) = self.audio_tracks {
            for track in tracks {
                let start_times = track.get_clip_start_times();
                for (idx, clip) in track.clips.iter().enumerate() {
                    let absolute_start = start_times[idx];
                    match self.assets.get(&clip.asset) {
                        Some(Asset::Audio { path }) | Some(Asset::Video { path }) => {
                            list.push(ResolvedAudioClip {
                                path: path.clone(),
                                start: absolute_start,
                                duration: clip.duration,
                                trim_start: clip.trim_start,
                                volume: (track.volume * clip.volume).max(0.0),
                                fade_in: clip.fade_in.max(0.0),
                                fade_out: clip.fade_out.max(0.0),
                                loop_audio: clip.loop_audio,
                            });
                        }
                        Some(_) => log::warn!(
                            "Audio clip '{}' references asset '{}', which is not audio or video; skipping it",
                            clip.id,
                            clip.asset
                        ),
                        None => log::warn!(
                            "Audio clip '{}' references unknown asset '{}'; skipping it",
                            clip.id,
                            clip.asset
                        ),
                    }
                }
            }
        }
        list
    }

    pub fn get_spot_check_events(&self, registry: &ShaderRegistry) -> Vec<(f32, String)> {
        let mut events = Vec::new();
        let is_movie = self.output.is_movie();

        events.push((0.0, "Composition start".to_string()));
        events.push((self.composition.duration, "Composition end".to_string()));

        for track in &self.tracks {
            let start_times = track.get_clip_start_times();
            for (idx, clip) in track.clips.iter().enumerate() {
                let clip_start = start_times[idx];
                let clip_end = clip_start + clip.duration;

                events.push((
                    clip_start,
                    format!("Track '{}' - Clip '{}' starts", track.id, clip.id),
                ));
                events.push((
                    clip_end,
                    format!("Track '{}' - Clip '{}' ends", track.id, clip.id),
                ));

                if let Some(ref text) = clip.text_params {
                    if text.entrance.is_some() || text.exit.is_some() {
                        events.push((
                            clip_start + clip.duration * 0.5,
                            format!("Track '{}' - Clip '{}' - Midpoint", track.id, clip.id),
                        ));
                    }
                }

                if is_movie {
                    for effect in &clip.effects {
                        if let Some(meta) = registry.find_effect(&effect.effect_type) {
                            for check in &meta.spot_checks {
                                let mut t = check.time_start;
                                while t < clip.duration {
                                    let abs_time = clip_start + t;
                                    let ctx = EvalContext::new(
                                        abs_time,
                                        t,
                                        clip.duration,
                                        self.composition.width,
                                        self.composition.height,
                                    );
                                    let mut expl = check.format.clone();
                                    if let Some(ref param_name) = check.param_name {
                                        let default_val = meta
                                            .params
                                            .iter()
                                            .find(|p| &p.name == param_name)
                                            .map(|p| p.default)
                                            .unwrap_or(1.0);
                                        let val =
                                            read_effect_float(effect, param_name, ctx, default_val);
                                        let replacement = if val > 0.5 { "ON" } else { "OFF" };
                                        expl = expl.replace("{}", replacement);
                                    }
                                    events.push((
                                        abs_time,
                                        format!(
                                            "Track '{}' - Clip '{}' - {}",
                                            track.id, clip.id, expl
                                        ),
                                    ));
                                    t += check.time_step;
                                }
                            }
                        }
                    }
                }
            }

            for (tr, start_time) in track.resolve_transitions() {
                if is_movie {
                    let tr_shader = tr.shader.as_deref().unwrap_or(&tr.transition_type);
                    if let Some(meta) = registry.find_transition(tr_shader) {
                        for check in &meta.spot_checks {
                            let mut t = check.time_start;
                            while t < tr.duration {
                                let abs_time = start_time + t;
                                let ctx = EvalContext::new(
                                    abs_time,
                                    t,
                                    tr.duration,
                                    self.composition.width,
                                    self.composition.height,
                                );
                                let mut expl = check.format.clone();
                                if let Some(ref param_name) = check.param_name {
                                    let default_val = meta
                                        .params
                                        .iter()
                                        .find(|p| &p.name == param_name)
                                        .map(|p| p.default)
                                        .unwrap_or(1.0);
                                    let val = tr
                                        .params
                                        .as_ref()
                                        .and_then(|map| map.get(param_name))
                                        .map(|v| evaluate_float(v, ctx, default_val))
                                        .unwrap_or(default_val);
                                    let replacement = if val > 0.5 { "ON" } else { "OFF" };
                                    expl = expl.replace("{}", replacement);
                                }
                                events.push((
                                    abs_time,
                                    format!(
                                        "Track '{}' - Transition '{}' - {}",
                                        track.id, tr.id, expl
                                    ),
                                ));
                                t += check.time_step;
                            }
                        }
                    }
                }
            }
        }
        events.retain(|(t, _)| *t >= 0.0 && *t <= self.composition.duration);
        events
    }
}

// ---------------------------------------------------------------------------
// Clip evaluation methods
// ---------------------------------------------------------------------------

impl Clip {
    pub fn eval_position(&self, ctx: EvalContext) -> [f32; 2] {
        let center = [ctx.width as f32 * 0.5, ctx.height as f32 * 0.5];
        self.transform
            .as_ref()
            .and_then(|tr| tr.position.as_ref())
            .map(|v| evaluate_vec2(v, ctx, center))
            .unwrap_or(center)
    }

    pub fn eval_scale(&self, ctx: EvalContext) -> [f32; 2] {
        self.transform
            .as_ref()
            .and_then(|tr| tr.scale.as_ref())
            .map(|v| evaluate_vec2(v, ctx, [1.0, 1.0]))
            .unwrap_or([1.0, 1.0])
    }

    pub fn eval_rotation(&self, ctx: EvalContext) -> f32 {
        self.transform
            .as_ref()
            .and_then(|tr| tr.rotation.as_ref())
            .map(|v| evaluate_float(v, ctx, 0.0))
            .unwrap_or(0.0)
    }

    pub fn eval_opacity(&self, ctx: EvalContext) -> f32 {
        self.transform
            .as_ref()
            .and_then(|tr| tr.opacity.as_ref())
            .map(|v| evaluate_float(v, ctx, 1.0))
            .unwrap_or(1.0)
    }

    pub fn eval_corner_radius(&self, ctx: EvalContext) -> f32 {
        self.corner_radius
            .as_ref()
            .map(|v| evaluate_float(v, ctx, 0.0).max(0.0))
            .unwrap_or(0.0)
    }

    pub fn eval_compositor_params(&self, ctx: EvalContext) -> CompositorParams {
        let position = self.eval_position(ctx);
        let scale = self.eval_scale(ctx);
        let rotation = self.eval_rotation(ctx);
        let opacity = self.eval_opacity(ctx);
        let corner_radius = self.eval_corner_radius(ctx);
        let blend_mode_u32 = self.blend_mode.unwrap_or_default().as_u32();

        // Per-clip effects (including grayscale and brightness) are dispatched
        // uniformly via the effect pipeline so they apply in declared order
        // without double-applying in the compositor pass.
        CompositorParams {
            position,
            scale,
            rotation,
            opacity,
            clip_type: 0,
            blend_mode: blend_mode_u32,
            grayscale: 0,
            brightness: 1.0,
            corner_radius,
            _padding: 0,
            solid_color: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

/// Resolves the first asset id referenced by an effect whose metadata declares
/// a parameter of `param_type` (e.g. `"lut"` or `"depth_map"`).
pub fn get_typed_asset_id_from_effect(
    registry: &ShaderRegistry,
    effect: &Effect,
    param_type: &str,
) -> Option<String> {
    let meta = effect
        .shader
        .as_deref()
        .and_then(|id| registry.find_effect(id))
        .or_else(|| registry.find_effect(&effect.effect_type))?;
    let params = effect.params.as_ref()?;
    for param in &meta.params {
        if param.param_type == param_type {
            if let Some(s) = params.get(&param.name).and_then(|v| v.as_str()) {
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    fn spec_from(json: serde_json::Value) -> RenderSpec {
        serde_json::from_value(json).expect("test spec must deserialize")
    }

    fn base_spec(tracks: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "version": "1.0",
            "output": "out.png",
            "composition": { "width": 16, "height": 16, "fps": 30, "duration": 1.0 },
            "assets": {
                "img": { "type": "image", "path": "input.jpg" },
                "song": { "type": "audio", "path": "song.mp3" },
                "ttf": { "type": "font", "path": "font.ttf" }
            },
            "tracks": tracks
        })
    }

    #[test]
    fn valid_spec_passes() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [
                { "id": "a", "type": "media", "asset": "img", "duration": 1.0 },
                { "id": "b", "type": "media", "asset": "img", "duration": 1.0 }
            ],
            "transitions": [
                { "id": "t1", "type": "fade", "duration": 0.5, "from": "a", "to": "b" }
            ]
        }])));
        assert!(spec.validate().is_ok());
    }

    #[test]
    fn zero_dimensions_or_fps_fail_validation() {
        let mut json = base_spec(serde_json::json!([]));
        json["composition"] = serde_json::json!({
            "width": 0, "height": 16, "fps": 0, "duration": -1.0
        });
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(err.contains("width and height must be positive"), "{err}");
        assert!(err.contains("fps must be positive"), "{err}");
        assert!(
            err.contains("duration must be a finite non-negative"),
            "{err}"
        );
    }

    #[test]
    fn missing_clip_type_params_fail_validation() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [
                { "id": "m", "type": "media", "duration": 1.0 },
                { "id": "s", "type": "solid", "duration": 1.0 },
                { "id": "t", "type": "text", "duration": 1.0 }
            ]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("missing `asset`"), "{err}");
        assert!(err.contains("missing `solid_params`"), "{err}");
        assert!(err.contains("missing `text_params`"), "{err}");
    }

    #[test]
    fn unknown_clip_asset_fails() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{ "id": "a", "type": "media", "asset": "nope", "duration": 1.0 }]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(
            err.contains("clip 'a'") && err.contains("unknown asset 'nope'"),
            "{err}"
        );
    }

    #[test]
    fn transition_to_unknown_clip_fails() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{ "id": "a", "type": "media", "asset": "img", "duration": 1.0 }],
            "transitions": [
                { "id": "t1", "type": "fade", "duration": 0.5, "from": "a", "to": "ghost" }
            ]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(
            err.contains("transition 't1'") && err.contains("unknown clip 'ghost'"),
            "{err}"
        );
    }

    #[test]
    fn unknown_preset_fails() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{
                "id": "a", "type": "media", "asset": "img", "duration": 1.0,
                "effects": [{ "type": "preset", "preset": "ghost-preset" }]
            }]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("unknown preset 'ghost-preset'"), "{err}");
    }

    #[test]
    fn unknown_audio_asset_fails() {
        let mut json = base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{ "id": "a", "type": "media", "asset": "img", "duration": 1.0 }]
        }]));
        json["audio_tracks"] = serde_json::json!([{
            "id": "music",
            "clips": [{ "id": "m1", "asset": "ghost-song", "duration": 1.0 }]
        }]);
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(
            err.contains("audio track 'music'") && err.contains("unknown asset 'ghost-song'"),
            "{err}"
        );
    }

    #[test]
    fn audio_clip_on_non_audio_asset_fails() {
        let mut json = base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{ "id": "a", "type": "media", "asset": "img", "duration": 1.0 }]
        }]));
        json["audio_tracks"] = serde_json::json!([{
            "id": "music",
            "clips": [{ "id": "m1", "asset": "ttf", "duration": 1.0 }]
        }]);
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(err.contains("not an audio or video asset"), "{err}");
    }

    #[test]
    fn unknown_font_fails() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{
                "id": "a", "type": "text", "duration": 1.0,
                "text_params": { "text": "hi", "font": "ghost-font" }
            }]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("unknown font asset 'ghost-font'"), "{err}");
    }

    #[test]
    fn multiple_errors_reported_together() {
        let spec = spec_from(base_spec(serde_json::json!([{
            "id": "main",
            "clips": [
                { "id": "a", "type": "media", "asset": "nope", "duration": 1.0 },
                {
                    "id": "b", "type": "media", "asset": "img", "duration": 1.0,
                    "effects": [{ "type": "preset", "preset": "ghost" }]
                }
            ],
            "transitions": [
                { "id": "t1", "type": "fade", "duration": 0.5, "from": "a", "to": "ghost" }
            ]
        }])));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("3 errors"), "{err}");
    }

    #[test]
    fn cyclic_presets_are_reported() {
        let mut json = base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{
                "id": "a", "type": "media", "asset": "img", "duration": 1.0,
                "effects": [{ "type": "preset", "preset": "p1" }]
            }]
        }]));
        json["presets"] = serde_json::json!([
            { "name": "p1", "inputs": [], "filters": [{ "type": "preset", "preset": "p2" }] },
            { "name": "p2", "inputs": [], "filters": [{ "type": "preset", "preset": "p1" }] }
        ]);
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(err.contains("preset cycle detected"), "{err}");
    }

    #[test]
    fn deep_preset_nesting_is_reported() {
        let mut json = base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{
                "id": "a", "type": "media", "asset": "img", "duration": 1.0,
                "effects": [{ "type": "preset", "preset": "p0" }]
            }]
        }]));
        let presets: Vec<serde_json::Value> = (0..7)
            .map(|i| {
                let filters = if i < 6 {
                    serde_json::json!([{ "type": "preset", "preset": format!("p{}", i + 1) }])
                } else {
                    serde_json::json!([{ "type": "blur" }])
                };
                serde_json::json!({ "name": format!("p{i}"), "inputs": [], "filters": filters })
            })
            .collect();
        json["presets"] = serde_json::Value::Array(presets);
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(err.contains("preset nesting deeper than 5"), "{err}");
    }

    fn spec_with_encode(encode: serde_json::Value) -> RenderSpec {
        let mut json = base_spec(serde_json::json!([]));
        json["output"] = serde_json::json!({ "path": "out.mp4", "encode": encode });
        spec_from(json)
    }

    #[test]
    fn valid_encode_settings_pass() {
        let spec = spec_with_encode(serde_json::json!({
            "crf": 28, "preset": "slow", "max_bitrate": "12M"
        }));
        assert!(spec.validate().is_ok());
        let enc = spec.output.encode().unwrap();
        assert_eq!(enc.crf, Some(28));
        assert_eq!(enc.preset.as_deref(), Some("slow"));
    }

    #[test]
    fn encode_crf_out_of_range_fails() {
        let spec = spec_with_encode(serde_json::json!({ "crf": 60 }));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("crf must be 0–51"), "{err}");
    }

    #[test]
    fn encode_unknown_preset_fails() {
        let spec = spec_with_encode(serde_json::json!({ "preset": "warp" }));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("unknown preset 'warp'"), "{err}");
    }

    #[test]
    fn encode_bad_max_bitrate_fails() {
        let spec = spec_with_encode(serde_json::json!({ "max_bitrate": "fast" }));
        let err = spec.validate().unwrap_err().to_string();
        assert!(err.contains("'fast' is not a bitrate"), "{err}");
    }

    #[test]
    fn bitrate_parsing_units() {
        assert_eq!(parse_bitrate("8000k"), Some(8_000_000));
        assert_eq!(parse_bitrate("12M"), Some(12_000_000));
        assert_eq!(parse_bitrate("1.5M"), Some(1_500_000));
        assert_eq!(parse_bitrate("250000"), Some(250_000));
        assert_eq!(parse_bitrate("fast"), None);
        assert_eq!(parse_bitrate("-5M"), None);
        assert_eq!(parse_bitrate(""), None);
    }

    #[test]
    fn preset_substitution_does_not_corrupt_prefix_names() {
        let mut json = base_spec(serde_json::json!([{
            "id": "main",
            "clips": [{ "id": "a", "type": "media", "asset": "img", "duration": 1.0 }]
        }]));
        json["presets"] = serde_json::json!([{
            "name": "pair",
            "inputs": [
                { "name": "x", "type": "float", "defaultValue": 2.0 },
                { "name": "x_scale", "type": "float", "defaultValue": 10.0 }
            ],
            "filters": [{
                "type": "brightness",
                "params": {
                    "factor": { "expression": "$x + $x_scale" }
                }
            }]
        }]);
        let spec = spec_from(json);
        let effects = vec![Effect {
            effect_type: "preset".to_string(),
            shader: None,
            preset: Some("pair".to_string()),
            params: None,
        }];
        let ctx = EvalContext::clip_only(0.0, 1.0, 16, 16);
        let expanded = spec.expand_effects(&effects, ctx, 0);
        let factor = &expanded[0].params.as_ref().unwrap()["factor"];
        let evaluated = evaluate_float(factor, ctx, -1.0);
        assert!(
            (evaluated - 12.0).abs() < 1e-4,
            "expected $x + $x_scale = 12.0, got {evaluated} from {factor}"
        );
    }

    #[test]
    fn negative_audio_volume_and_fades_fail_validation() {
        let mut json = base_spec(serde_json::json!([]));
        json["assets"]["bgm"] = serde_json::json!({ "type": "audio", "path": "a.m4a" });
        json["audio_tracks"] = serde_json::json!([{
            "id": "t1",
            "volume": -0.5,
            "clips": [{
                "id": "a1",
                "asset": "bgm",
                "duration": 2.0,
                "offset": -1.0,
                "trim_start": -0.5,
                "volume": -1.0,
                "fade_in": -0.2,
                "fade_out": -0.1
            }]
        }]);
        let err = spec_from(json).validate().unwrap_err().to_string();
        assert!(err.contains("offset"), "{err}");
        assert!(err.contains("trim_start"), "{err}");
        assert!(err.contains("volume"), "{err}");
        assert!(err.contains("fade_in"), "{err}");
        assert!(err.contains("fade_out"), "{err}");
    }
}
