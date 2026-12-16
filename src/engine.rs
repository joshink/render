//! GPU render pipeline for the composition engine.
//!
//! This module owns the core render loop: it manages GPU textures, dispatches
//! compute shaders (compositor, built-in effects, and custom user shaders),
//! and reads the final pixel buffer back to the CPU for encoding.

use crate::config::{
    get_typed_asset_id_from_effect, Asset, Clip, ClipType, CompositorParams, Effect, RenderSpec,
    ScaleMode, ShaderRegistry, Transition,
};
use crate::error::{RenderError, Result};
use crate::eval::{evaluate_float, evaluate_vec2, EvalContext};
use log::error;

/// GPU-side uniform block for custom effect shaders.
///
/// Provides per-dispatch timing and composition metadata so that custom WGSL
/// shaders can animate based on global time, clip-local time, or normalised
/// progress. Padded to 16-byte alignment per the WGSL std140 layout rules.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct EngineParams {
    pub time: f32,
    pub clip_time: f32,
    pub progress: f32,
    pub width: u32,
    pub height: u32,
    pub _padding: [u32; 3],
}

/// GPU-side uniform block for custom transition shaders.
#[repr(C)]
#[derive(Copy, Clone, Debug, bytemuck::Pod, bytemuck::Zeroable)]
pub struct TransitionEngineParams {
    pub progress: f32,
    pub duration: f32,
    pub width: u32,
    pub height: u32,
}

/// Serialises a JSON parameter map into a tightly-packed byte buffer for GPU
/// upload as a custom uniform block.
///
/// **Limitations:**
/// - Parameters are sorted **alphabetically by key name**, so the shader
///   author must declare their uniform fields in the same order.
/// - Type detection is best-effort: JSON `f64` → `f32`, `bool` → `u32
///   (0 or 1), `i64` → `i32`. Other JSON types (strings, arrays, objects)
///   are silently skipped.
/// - The returned buffer is zero-padded to **16-byte alignment** to satisfy
///   WGSL uniform block requirements.
/// - If the map is empty (or all values are skipped), a 16-byte zeroed
///   buffer is returned so the GPU never receives a zero-length binding.
pub fn pack_custom_params(
    params: &std::collections::HashMap<String, serde_json::Value>,
    ctx: EvalContext,
) -> Vec<u8> {
    let mut keys: Vec<&String> = params.keys().collect();
    keys.sort(); // Naga reflection replaces this fallback path when shader layout is known

    let mut buffer = Vec::new();
    for key in keys {
        let val = &params[key];

        // 1. Detect vec2
        let is_vec2 = if let Some(arr) = val.as_array() {
            if arr.len() == 2 && arr[0].as_f64().is_some() && arr[1].as_f64().is_some() {
                true
            } else if !arr.is_empty() && arr[0].is_object() && arr[0].get("time").is_some() {
                // Keyframe array. Check if value is an array of length 2
                arr[0]
                    .get("value")
                    .and_then(|v| v.as_array())
                    .map(|v_arr| v_arr.len() == 2)
                    .unwrap_or(false)
            } else {
                false
            }
        } else if let Some(obj) = val.as_object() {
            if let Some(expr_val) = obj.get("expression") {
                if let Some(expr_str) = expr_val.as_str() {
                    expr_str.starts_with('[') && expr_str.ends_with(']')
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        // 2. Detect bool
        let is_bool = if val.is_boolean() {
            true
        } else if let Some(arr) = val.as_array() {
            if !arr.is_empty() && arr[0].is_object() && arr[0].get("time").is_some() {
                arr[0].get("value").map(|v| v.is_boolean()).unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };

        // 3. Detect integer
        let is_int = if val.is_i64() {
            true
        } else if let Some(arr) = val.as_array() {
            if !arr.is_empty() && arr[0].is_object() && arr[0].get("time").is_some() {
                arr[0].get("value").map(|v| v.is_i64()).unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };

        // 4. Evaluate and pack based on type
        if is_vec2 {
            // WGSL std140 requires vec2<f32> to start on an 8-byte boundary.
            // Insert padding so the shader's struct field lands where it
            // expects, rather than 4 bytes early after an odd scalar run.
            if !buffer.len().is_multiple_of(8) {
                buffer.resize(buffer.len() + 4, 0);
            }
            let v = evaluate_vec2(val, ctx, [0.0, 0.0]);
            buffer.extend_from_slice(bytemuck::bytes_of(&v[0]));
            buffer.extend_from_slice(bytemuck::bytes_of(&v[1]));
        } else if is_bool {
            let f = evaluate_float(val, ctx, 0.0);
            let val_u32 = if f > 0.5 { 1u32 } else { 0u32 };
            buffer.extend_from_slice(bytemuck::bytes_of(&val_u32));
        } else if is_int {
            let f = evaluate_float(val, ctx, 0.0);
            let val_i32 = f.round() as i32;
            buffer.extend_from_slice(bytemuck::bytes_of(&val_i32));
        } else {
            let f = evaluate_float(val, ctx, 0.0);
            buffer.extend_from_slice(bytemuck::bytes_of(&f));
        }
    }
    align_uniform_buffer(&mut buffer);
    buffer
}

fn align_uniform_buffer(buf: &mut Vec<u8>) {
    let aligned = (buf.len() + 15) & !15;
    buf.resize(aligned.max(16), 0);
}

pub fn pack_effect_params(registry: &ShaderRegistry, effect: &Effect, ctx: EvalContext) -> Vec<u8> {
    if let Some(meta) = registry.find_effect(&effect.effect_type) {
        let mut sorted_params = meta.params.clone();
        sorted_params.sort_by(|a, b| a.target_name().cmp(b.target_name()));

        let mut buffer = Vec::new();
        for param in sorted_params {
            if param.param_type == "depth_map" || param.param_type == "lut" {
                let mut has_asset = 0i32;
                if let Some(ref map) = effect.params {
                    if let Some(val) = map.get(&param.name) {
                        if let Some(s) = val.as_str() {
                            if !s.is_empty() {
                                has_asset = 1;
                            }
                        }
                    }
                }
                buffer.extend_from_slice(bytemuck::bytes_of(&has_asset));
            } else {
                let default_val = param.default;
                let val_f32 = effect
                    .params
                    .as_ref()
                    .and_then(|map| map.get(&param.name))
                    .map(|val| evaluate_float(val, ctx, default_val))
                    .unwrap_or(default_val);

                if param.param_type == "bool" {
                    let val_i32 = if val_f32 > 0.5 { 1i32 } else { 0i32 };
                    buffer.extend_from_slice(bytemuck::bytes_of(&val_i32));
                } else {
                    buffer.extend_from_slice(bytemuck::bytes_of(&val_f32));
                }
            }
        }

        align_uniform_buffer(&mut buffer);
        buffer
    } else if let Some(ref p) = effect.params {
        pack_custom_params(p, ctx)
    } else {
        vec![0u8; 16]
    }
}

pub fn pack_transition_params(
    registry: &ShaderRegistry,
    tr: &Transition,
    ctx: EvalContext,
) -> Vec<u8> {
    let shader_id = tr.shader.as_deref().unwrap_or(&tr.transition_type);
    if let Some(meta) = registry.find_transition(shader_id) {
        let mut sorted_params = meta.params.clone();
        sorted_params.sort_by(|a, b| a.target_name().cmp(b.target_name()));

        let mut buffer = Vec::new();
        for param in sorted_params {
            let default_val = param.default;
            let val_f32 = tr
                .params
                .as_ref()
                .and_then(|map| map.get(&param.name))
                .map(|val| evaluate_float(val, ctx, default_val))
                .unwrap_or(default_val);

            if param.param_type == "bool" {
                let val_i32 = if val_f32 > 0.5 { 1i32 } else { 0i32 };
                buffer.extend_from_slice(bytemuck::bytes_of(&val_i32));
            } else {
                buffer.extend_from_slice(bytemuck::bytes_of(&val_f32));
            }
        }

        align_uniform_buffer(&mut buffer);
        buffer
    } else if let Some(ref p) = tr.params {
        pack_custom_params(p, ctx)
    } else {
        vec![0u8; 16]
    }
}

/// Creates a texture view with the default descriptor.
///
/// A small helper that reduces visual noise at bind group construction sites
/// where every texture needs a view with no special configuration.
fn create_default_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor::default())
}

/// Timeline data derived once from the immutable spec and reused for every
/// frame. `get_clip_start_times` and `resolve_transitions` are pure functions
/// of the spec — and the latter clones every [`Transition`] on each call — so
/// deriving them per-frame is wasted work that scales with the frame count.
pub struct Timeline {
    tracks: Vec<TrackTimeline>,
}

struct TrackTimeline {
    /// Absolute start time of each clip, parallel to the track's `clips`.
    start_times: Vec<f32>,
    /// Resolved `(transition, start_time)` pairs for the track.
    resolved_transitions: Vec<(Transition, f32)>,
}

impl Timeline {
    /// Builds the per-track timeline once from the spec.
    pub fn build(spec: &RenderSpec) -> Self {
        let tracks = spec
            .tracks
            .iter()
            .map(|track| TrackTimeline {
                start_times: track.get_clip_start_times(),
                resolved_transitions: track.resolve_transitions(),
            })
            .collect();
        Timeline { tracks }
    }
}

/// Holds all persistent GPU resources for the render pipeline.
///
/// A single `RenderContext` is created at startup and reused across every
/// frame in the composition.
///
/// # Ping-pong textures
///
/// `texture_a` and `texture_b` form a **ping-pong pair**: each compute
/// dispatch reads from one ("current input") and writes to the other
/// ("current output"), then the references are swapped so the previous
/// output becomes the next input. This avoids read-after-write hazards
/// without ever allocating intermediate textures.
///
/// `texture_c` and `texture_d` are a separate scratch pair used only while a
/// transition is active: the transition's `from` and `to` clips are each
/// rendered off-screen into them before the transition shader blends the two
/// results (see `render_frame_with_timeline`).
///
/// # Feedback textures
///
/// `feedback_texture_a` and `feedback_texture_b` are a second ping-pong
/// pair reserved for **temporal effects** (e.g. optical flow displacement).
/// They carry state across frames so that each frame can read the previous
/// frame's feedback output while writing a new one.
pub struct RenderContext {
    pub(crate) device: std::sync::Arc<wgpu::Device>,
    pub(crate) queue: std::sync::Arc<wgpu::Queue>,
    pub(crate) registry: ShaderRegistry,
    pub(crate) gpu_textures: std::collections::HashMap<String, wgpu::Texture>,
    pub(crate) font_assets: std::collections::HashMap<String, Vec<u8>>,
    pub(crate) transparent_texture: wgpu::Texture,
    pub(crate) text_scratch_texture: wgpu::Texture,
    pub(crate) texture_a: wgpu::Texture,
    pub(crate) texture_b: wgpu::Texture,
    pub(crate) texture_c: wgpu::Texture,
    pub(crate) texture_d: wgpu::Texture,
    pub(crate) clip_scratch_a: wgpu::Texture,
    pub(crate) clip_scratch_b: wgpu::Texture,
    pub(crate) feedback_texture_a: wgpu::Texture,
    pub(crate) feedback_texture_b: wgpu::Texture,
    pub(crate) compositor_params_buffer: wgpu::Buffer,
    pub(crate) engine_params_buffer: wgpu::Buffer,
    pub(crate) custom_params_buffer: wgpu::Buffer,
    pub(crate) transition_engine_params_buffer: wgpu::Buffer,
    pub(crate) transition_custom_params_buffer: wgpu::Buffer,
    pub(crate) compositor_pipeline: wgpu::ComputePipeline,
    pub(crate) compositor_bind_group_layout: wgpu::BindGroupLayout,
    pub(crate) custom_shader_pipelines: std::collections::HashMap<String, wgpu::ComputePipeline>,
    pub(crate) effect_bind_group_layout: wgpu::BindGroupLayout,
    pub(crate) transition_bind_group_layout: wgpu::BindGroupLayout,
    pub(crate) readback_buffer: wgpu::Buffer,
    pub(crate) bytes_per_row: u32,
    pub(crate) texture_size: wgpu::Extent3d,
    pub(crate) workgroups_x: u32,
    pub(crate) workgroups_y: u32,
}

impl RenderContext {
    /// Renders a media, solid, or text clip onto `(input, output)`.
    fn render_clip_to_texture<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        spec: &RenderSpec,
        input: &mut &'a wgpu::Texture,
        output: &mut &'a wgpu::Texture,
    ) -> Result<()> {
        let expanded_effects = spec.expand_effects(&clip.effects, ctx, 0);

        if expanded_effects.is_empty() {
            match clip.clip_type {
                ClipType::Media | ClipType::Solid => {
                    self.composite_media_clip(clip, ctx, input, output, false);
                }
                ClipType::Text => {
                    self.composite_text_clip(clip, ctx, input, output, false);
                }
                ClipType::Effect => {}
            }
            return Ok(());
        }

        let mut clip_in = &self.clip_scratch_a;
        let mut clip_out = &self.clip_scratch_b;
        self.clear_canvas(clip_in);

        match clip.clip_type {
            ClipType::Media | ClipType::Solid => {
                self.composite_media_clip(clip, ctx, &mut clip_in, &mut clip_out, true);
            }
            ClipType::Text => {
                self.composite_text_clip(clip, ctx, &mut clip_in, &mut clip_out, true);
            }
            ClipType::Effect => return Ok(()),
        }

        self.dispatch_expanded_effects(
            &expanded_effects,
            ctx,
            spec.composition.fps,
            &mut clip_in,
            &mut clip_out,
        )?;

        self.composite_full_frame_layer(clip, ctx, clip_in, input, output);
        Ok(())
    }

    /// Renders a single frame, deriving the timeline from `spec` on the fly.
    pub fn render_frame(&self, time: f32, spec: &RenderSpec) -> Result<Vec<u8>> {
        let timeline = Timeline::build(spec);
        self.render_frame_with_timeline(time, spec, &timeline)
    }

    /// Renders a single frame of the composition at `time` (seconds) using a
    /// precomputed [`Timeline`], returning straight-alpha RGBA8 pixels.
    pub fn render_frame_with_timeline(
        &self,
        time: f32,
        spec: &RenderSpec,
        timeline: &Timeline,
    ) -> Result<Vec<u8>> {
        let mut current_input = &self.texture_a;
        let mut current_output = &self.texture_b;

        self.clear_canvas(current_input);

        let comp_w = spec.composition.width;
        let comp_h = spec.composition.height;
        let comp_fps = spec.composition.fps;

        // Process tracks from bottom to top (Z-order)
        for (track_idx, track) in spec.tracks.iter().enumerate() {
            let track_timeline = &timeline.tracks[track_idx];
            let start_times = &track_timeline.start_times;
            let mut active_clip_info = None;
            for (idx, clip) in track.clips.iter().enumerate() {
                let absolute_start = start_times[idx];
                if time >= absolute_start && time <= absolute_start + clip.duration {
                    active_clip_info = Some((clip, time - absolute_start));
                    break;
                }
            }

            let active_transition = track_timeline
                .resolved_transitions
                .iter()
                .find(|(tr, start)| time >= *start && time <= *start + tr.duration);

            if let Some((tr, start)) = active_transition {
                let from_pos = track.clips.iter().position(|c| c.id == tr.from);
                let to_pos = track.clips.iter().position(|c| c.id == tr.to);
                if let (Some(from_idx), Some(to_idx)) = (from_pos, to_pos) {
                    let from_clip = &track.clips[from_idx];
                    let to_clip = &track.clips[to_idx];
                    let clip_time_a = (time - start_times[from_idx]).clamp(0.0, from_clip.duration);
                    let clip_time_b = (time - start_times[to_idx]).clamp(0.0, to_clip.duration);

                    let ctx_a =
                        EvalContext::new(time, clip_time_a, from_clip.duration, comp_w, comp_h);
                    let ctx_b =
                        EvalContext::new(time, clip_time_b, to_clip.duration, comp_w, comp_h);

                    let mut sub_input_a = &self.texture_c;
                    let mut sub_output_a = &self.texture_d;
                    self.copy_texture(current_input, sub_input_a);
                    self.render_clip_to_texture(
                        from_clip,
                        ctx_a,
                        spec,
                        &mut sub_input_a,
                        &mut sub_output_a,
                    )?;
                    self.copy_texture(sub_input_a, current_output);

                    let mut sub_input_b = &self.texture_c;
                    let mut sub_output_b = &self.texture_d;
                    self.copy_texture(current_input, sub_input_b);
                    self.render_clip_to_texture(
                        to_clip,
                        ctx_b,
                        spec,
                        &mut sub_input_b,
                        &mut sub_output_b,
                    )?;

                    let transition_dest = sub_output_b;
                    let progress = ((time - *start).max(0.0) / tr.duration).clamp(0.0, 1.0);
                    let tr_ctx =
                        EvalContext::new(time, progress * tr.duration, tr.duration, comp_w, comp_h);

                    self.dispatch_transition(
                        tr,
                        progress,
                        tr_ctx,
                        current_output,
                        sub_input_b,
                        transition_dest,
                    )?;

                    self.copy_texture(transition_dest, current_output);
                    std::mem::swap(&mut current_input, &mut current_output);
                } else {
                    error!(
                        "Transition '{}' references missing clip '{}' or '{}' in track '{}'; skipping it",
                        tr.id, tr.from, tr.to, track.id
                    );
                }
            } else if let Some((clip, clip_time)) = active_clip_info {
                let ctx = EvalContext::new(time, clip_time, clip.duration, comp_w, comp_h);
                match clip.clip_type {
                    ClipType::Media | ClipType::Solid | ClipType::Text => {
                        self.render_clip_to_texture(
                            clip,
                            ctx,
                            spec,
                            &mut current_input,
                            &mut current_output,
                        )?;
                    }
                    ClipType::Effect => {
                        let expanded_effects = if let Some(ref shader_id) = clip.shader {
                            vec![Effect {
                                effect_type: "custom_shader".to_string(),
                                shader: Some(shader_id.clone()),
                                preset: None,
                                params: clip.params.clone(),
                            }]
                        } else if clip.preset.is_some() {
                            let temp_effect = Effect {
                                effect_type: "preset".to_string(),
                                shader: None,
                                preset: clip.preset.clone(),
                                params: clip.params.clone(),
                            };
                            spec.expand_effects(&[temp_effect], ctx, 0)
                        } else {
                            spec.expand_effects(&clip.effects, ctx, 0)
                        };

                        self.dispatch_expanded_effects(
                            &expanded_effects,
                            ctx,
                            comp_fps,
                            &mut current_input,
                            &mut current_output,
                        )?;
                    }
                }
            }
        }

        self.readback_pixels(current_input, spec)
    }

    /// Clears the given texture to transparent black (`rgba(0,0,0,0)`) using
    /// a GPU render pass.
    ///
    /// This is always the first step of each frame so that the composition
    /// starts from a clean slate.
    fn clear_canvas(&self, texture: &wgpu::Texture) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Clear Base Texture"),
            });
        {
            let _render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Clear Render Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &create_default_view(texture),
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
        self.queue.submit(Some(encoder.finish()));
    }

    /// Shared compositor compute pass dispatch: uploads `comp_params`, binds
    /// `(current_input, media_texture, current_output)`, dispatches the
    /// compositor shader, and swaps the ping-pong pointers.
    fn dispatch_compositor_pass<'a>(
        &self,
        label: &str,
        media_texture: &wgpu::Texture,
        comp_params: &CompositorParams,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
    ) {
        self.queue.write_buffer(
            &self.compositor_params_buffer,
            0,
            bytemuck::bytes_of(comp_params),
        );

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout: &self.compositor_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(
                        current_input,
                    )),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(
                        media_texture,
                    )),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(
                        current_output,
                    )),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.compositor_params_buffer.as_entire_binding(),
                },
            ],
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor { label: Some(label) });
        {
            let mut compute_pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(label),
                timestamp_writes: None,
            });
            compute_pass.set_pipeline(&self.compositor_pipeline);
            compute_pass.set_bind_group(0, &bind_group, &[]);
            compute_pass.dispatch_workgroups(self.workgroups_x, self.workgroups_y, 1);
        }
        self.queue.submit(Some(encoder.finish()));
        std::mem::swap(current_input, current_output);
    }

    /// Composites a media or solid-colour clip onto the current canvas.
    fn composite_media_clip<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
        isolate_for_effects: bool,
    ) {
        let mut comp_params = clip.eval_compositor_params(ctx);
        if isolate_for_effects {
            comp_params.opacity = 1.0;
            comp_params.blend_mode = 0;
        }

        let media_texture_ref = clip
            .asset
            .as_ref()
            .and_then(|asset_id| self.gpu_textures.get(asset_id))
            .unwrap_or(&self.transparent_texture);

        let mut final_scale = comp_params.scale;
        let comp_width = ctx.width as f32;
        let comp_height = ctx.height as f32;
        if clip.clip_type == ClipType::Media {
            let clip_width = media_texture_ref.width() as f32;
            let clip_height = media_texture_ref.height() as f32;
            let base_scale = match clip.scale_mode.unwrap_or_default() {
                ScaleMode::Stretch => [comp_width / clip_width, comp_height / clip_height],
                ScaleMode::Fit => {
                    let s = (comp_width / clip_width).min(comp_height / clip_height);
                    [s, s]
                }
                ScaleMode::Fill => {
                    let s = (comp_width / clip_width).max(comp_height / clip_height);
                    [s, s]
                }
                ScaleMode::Natural => [1.0, 1.0],
            };
            final_scale = [
                comp_params.scale[0] * base_scale[0],
                comp_params.scale[1] * base_scale[1],
            ];
        } else if clip.clip_type == ClipType::Solid {
            final_scale = [
                comp_params.scale[0] * comp_width,
                comp_params.scale[1] * comp_height,
            ];
        }

        let (clip_type_u32, solid_color) = match clip.clip_type {
            ClipType::Solid => {
                let color = clip
                    .solid_params
                    .as_ref()
                    .map(|p| p.color)
                    .unwrap_or([0.0, 0.0, 0.0, 1.0]);
                (1u32, color)
            }
            _ => (0u32, [0.0, 0.0, 0.0, 1.0]),
        };

        comp_params.scale = final_scale;
        comp_params.clip_type = clip_type_u32;
        comp_params.solid_color = solid_color;

        self.dispatch_compositor_pass(
            "Compositor (Media/Solid)",
            media_texture_ref,
            &comp_params,
            current_input,
            current_output,
        );
    }

    /// Composites a full-canvas layer texture onto `(current_input, current_output)`
    /// at 1:1 placement, applying the clip's opacity and blend mode.
    fn composite_full_frame_layer<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        layer_texture: &wgpu::Texture,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
    ) {
        let comp_params = CompositorParams {
            position: [ctx.width as f32 * 0.5, ctx.height as f32 * 0.5],
            scale: [1.0, 1.0],
            rotation: 0.0,
            opacity: clip.eval_opacity(ctx),
            clip_type: 0,
            blend_mode: clip.blend_mode.unwrap_or_default().as_u32(),
            grayscale: 0,
            brightness: 1.0,
            _padding: [0, 0],
            solid_color: [0.0, 0.0, 0.0, 1.0],
        };

        self.dispatch_compositor_pass(
            "Compositor (Effected Clip)",
            layer_texture,
            &comp_params,
            current_input,
            current_output,
        );
    }

    /// Composites a text overlay layout clip.
    fn composite_text_clip<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
        isolate_for_effects: bool,
    ) {
        if let Some(ref text_params) = clip.text_params {
            let root_node = if let Some(ref kind) = text_params.kind {
                if kind == "layout" {
                    match text_params.body.clone() {
                        Some(body) => body,
                        None => {
                            log::error!("Text clip kind='layout' but body is missing, skipping");
                            return;
                        }
                    }
                } else {
                    Self::simple_to_layout(text_params)
                }
            } else if let Some(ref body) = text_params.body {
                body.clone()
            } else {
                Self::simple_to_layout(text_params)
            };

            let mut resolved = crate::layout::resolve_layout_node(&root_node, ctx);

            resolved.measure(ctx.width as f32, ctx.height as f32, &self.font_assets);
            resolved.arrange(0.0, 0.0, ctx.width as f32, ctx.height as f32);

            let mut dest_img =
                image::ImageBuffer::from_pixel(ctx.width, ctx.height, image::Rgba([0, 0, 0, 0]));
            resolved.rasterize(
                &mut dest_img,
                &self.font_assets,
                ctx,
                text_params.entrance.as_ref(),
                text_params.exit.as_ref(),
            );

            self.queue.write_texture(
                wgpu::ImageCopyTexture {
                    texture: &self.text_scratch_texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                &dest_img,
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(4 * ctx.width),
                    rows_per_image: Some(ctx.height),
                },
                self.texture_size,
            );

            let mut comp_params = clip.eval_compositor_params(ctx);
            if isolate_for_effects {
                comp_params.opacity = 1.0;
                comp_params.blend_mode = 0;
            }

            self.dispatch_compositor_pass(
                "Compositor (Text)",
                &self.text_scratch_texture,
                &comp_params,
                current_input,
                current_output,
            );
        }
    }

    fn simple_to_layout(params: &crate::config::TextParams) -> crate::config::LayoutNode {
        crate::config::LayoutNode {
            r#type: "text".to_string(),
            spacing: None,
            alignment: None,
            children: None,
            padding: None,
            size: None,
            text: params
                .text
                .as_ref()
                .map(|s| serde_json::Value::String(s.clone())),
            font: params.font.clone(),
            font_size: params.font_size.clone(),
            color: params
                .color
                .as_ref()
                .map(|c| serde_json::Value::from(c.to_vec())),
            axes: params.axes.clone(),
        }
    }

    /// Dispatches an effect (either built-in or custom) using the unified compute layout.
    fn dispatch_effect<'a>(
        &self,
        effect: &Effect,
        shader_id: &str,
        ctx: EvalContext,
        fps: u32,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
    ) -> Result<()> {
        let Some(pipeline) = self.custom_shader_pipelines.get(shader_id) else {
            return Err(RenderError::Shader(format!(
                "Effect '{}' requires shader pipeline '{}', which was not compiled (available: {})",
                effect.effect_type,
                shader_id,
                self.known_pipeline_ids()
            )));
        };

        let progress = (ctx.clip_time / ctx.duration.max(f32::EPSILON)).clamp(0.0, 1.0);
        let engine_params = EngineParams {
            time: ctx.time,
            clip_time: ctx.clip_time,
            progress,
            width: ctx.width,
            height: ctx.height,
            _padding: [0, 0, 0],
        };
        self.queue.write_buffer(
            &self.engine_params_buffer,
            0,
            bytemuck::bytes_of(&engine_params),
        );

        let custom_params_data = pack_effect_params(&self.registry, effect, ctx);
        self.queue
            .write_buffer(&self.custom_params_buffer, 0, &custom_params_data);

        let depth_texture_ref = get_typed_asset_id_from_effect(&self.registry, effect, "depth_map")
            .and_then(|asset_id| self.gpu_textures.get(&asset_id))
            .unwrap_or(&self.transparent_texture);
        let depth_view = create_default_view(depth_texture_ref);

        let lut_texture_ref = get_typed_asset_id_from_effect(&self.registry, effect, "lut")
            .and_then(|asset_id| self.gpu_textures.get(&asset_id))
            .unwrap_or(&self.transparent_texture);
        let lut_view = create_default_view(lut_texture_ref);

        let frame_idx = (ctx.time * fps as f32).round() as u32;
        let (feedback_in, feedback_out) = if frame_idx.is_multiple_of(2) {
            (&self.feedback_texture_a, &self.feedback_texture_b)
        } else {
            (&self.feedback_texture_b, &self.feedback_texture_a)
        };
        let feedback_in_view = create_default_view(feedback_in);
        let feedback_out_view = create_default_view(feedback_out);

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&format!("Effect Bind Group: {}", shader_id)),
            layout: &self.effect_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(
                        current_input,
                    )),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(
                        current_output,
                    )),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.engine_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.custom_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::TextureView(&depth_view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&feedback_in_view),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&feedback_out_view),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::TextureView(&lut_view),
                },
            ],
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some(&format!("Effect Dispatch: {}", shader_id)),
            });
        {
            let mut compute_pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(&format!("Effect Compute Pass: {}", shader_id)),
                timestamp_writes: None,
            });
            compute_pass.set_pipeline(pipeline);
            compute_pass.set_bind_group(0, &bind_group, &[]);
            compute_pass.dispatch_workgroups(self.workgroups_x, self.workgroups_y, 1);
        }
        self.queue.submit(Some(encoder.finish()));
        std::mem::swap(current_input, current_output);
        Ok(())
    }

    /// Verifies that every shader id the spec can dispatch exists in the
    /// compiled pipeline set and that every `lut` / `depth_map` effect param
    /// references a valid declared asset.
    pub fn validate_shader_references(&self, spec: &RenderSpec) -> Result<()> {
        let mut missing: Vec<String> = spec
            .collect_required_shader_ids()
            .into_iter()
            .filter(|(_, id)| !self.custom_shader_pipelines.contains_key(id))
            .map(|(context, id)| format!("{context}: shader '{id}'"))
            .collect();
        if !missing.is_empty() {
            missing.sort_unstable();
            missing.dedup();
            return Err(RenderError::Shader(format!(
                "Spec references {} shader pipeline(s) that were not compiled:\n  - {}\nAvailable pipelines: {}",
                missing.len(),
                missing.join("\n  - "),
                self.known_pipeline_ids()
            )));
        }

        // Validate LUT and depth_map asset references inside effects.
        let mut bad_assets = Vec::new();
        for track in &spec.tracks {
            for clip in &track.clips {
                let context = format!("track '{}', clip '{}'", track.id, clip.id);
                let dummy_ctx = EvalContext::clip_only(
                    0.0,
                    clip.duration,
                    spec.composition.width,
                    spec.composition.height,
                );
                let expanded = spec.expand_effects(&clip.effects, dummy_ctx, 0);
                for effect in &expanded {
                    if let Some(lut_id) =
                        get_typed_asset_id_from_effect(&self.registry, effect, "lut")
                    {
                        match spec.assets.get(&lut_id) {
                            None => bad_assets.push(format!(
                                "{context}: effect '{}' references unknown LUT asset '{lut_id}'",
                                effect.effect_type
                            )),
                            Some(Asset::Lut { .. }) => {}
                            Some(_) => bad_assets.push(format!(
                                "{context}: effect '{}' references asset '{lut_id}', which is not a lut asset",
                                effect.effect_type
                            )),
                        }
                    }
                    if let Some(depth_id) =
                        get_typed_asset_id_from_effect(&self.registry, effect, "depth_map")
                    {
                        match spec.assets.get(&depth_id) {
                            None => bad_assets.push(format!(
                                "{context}: effect '{}' references unknown depth_map asset '{depth_id}'",
                                effect.effect_type
                            )),
                            Some(Asset::Image { .. } | Asset::Video { .. }) => {}
                            Some(_) => bad_assets.push(format!(
                                "{context}: effect '{}' references depth_map asset '{depth_id}', which is not an image/video asset",
                                effect.effect_type
                            )),
                        }
                    }
                }
            }
        }
        if !bad_assets.is_empty() {
            return Err(RenderError::Validation(format!(
                "Spec has {} invalid effect asset reference(s):\n  - {}",
                bad_assets.len(),
                bad_assets.join("\n  - ")
            )));
        }

        Ok(())
    }

    fn known_pipeline_ids(&self) -> String {
        let mut known: Vec<&str> = self
            .custom_shader_pipelines
            .keys()
            .map(|s| s.as_str())
            .collect();
        known.sort_unstable();
        known.join(", ")
    }

    fn dispatch_expanded_effects<'a>(
        &self,
        effects: &[Effect],
        ctx: EvalContext,
        fps: u32,
        current_input: &mut &'a wgpu::Texture,
        current_output: &mut &'a wgpu::Texture,
    ) -> Result<()> {
        for effect in effects {
            let shader_id = effect.shader.as_ref().unwrap_or(&effect.effect_type);
            self.dispatch_effect(effect, shader_id, ctx, fps, current_input, current_output)?;
        }
        Ok(())
    }

    fn dispatch_transition(
        &self,
        tr: &Transition,
        progress: f32,
        ctx: EvalContext,
        tex_from: &wgpu::Texture,
        tex_to: &wgpu::Texture,
        output_tex: &wgpu::Texture,
    ) -> Result<()> {
        let shader_id = tr.shader.as_deref().unwrap_or(&tr.transition_type);
        let Some(pipeline) = self.custom_shader_pipelines.get(shader_id) else {
            return Err(RenderError::Shader(format!(
                "Transition '{}' requires shader pipeline '{}', which was not compiled (available: {})",
                tr.id,
                shader_id,
                self.known_pipeline_ids()
            )));
        };

        let transition_params = TransitionEngineParams {
            progress,
            duration: tr.duration,
            width: ctx.width,
            height: ctx.height,
        };
        self.queue.write_buffer(
            &self.transition_engine_params_buffer,
            0,
            bytemuck::bytes_of(&transition_params),
        );

        let custom_params_data = pack_transition_params(&self.registry, tr, ctx);
        self.queue.write_buffer(
            &self.transition_custom_params_buffer,
            0,
            &custom_params_data,
        );

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&format!("Transition Bind Group: {}", shader_id)),
            layout: &self.transition_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(tex_from)),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(tex_to)),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&create_default_view(output_tex)),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: self.transition_engine_params_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: self.transition_custom_params_buffer.as_entire_binding(),
                },
            ],
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some(&format!("Transition Dispatch: {}", shader_id)),
            });
        {
            let mut compute_pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(&format!("Transition Compute Pass: {}", shader_id)),
                timestamp_writes: None,
            });
            compute_pass.set_pipeline(pipeline);
            compute_pass.set_bind_group(0, &bind_group, &[]);
            compute_pass.dispatch_workgroups(self.workgroups_x, self.workgroups_y, 1);
        }
        self.queue.submit(Some(encoder.finish()));
        Ok(())
    }

    fn copy_texture(&self, source: &wgpu::Texture, destination: &wgpu::Texture) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Copy Texture"),
            });
        encoder.copy_texture_to_texture(
            wgpu::ImageCopyTexture {
                texture: source,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyTexture {
                texture: destination,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            self.texture_size,
        );
        self.queue.submit(Some(encoder.finish()));
    }

    /// Copies the final composited texture back to the CPU and returns the
    /// pixel data as a flat `Vec<u8>` in RGBA order.
    ///
    /// # Row-pitch unpadding
    ///
    /// WebGPU requires `bytes_per_row` to be a multiple of 256. If the
    /// composition width is not a multiple of 64 pixels (64 × 4 bytes = 256),
    /// the mapped buffer contains padding bytes at the end of each row that
    /// must be stripped before the pixel data is usable.
    ///
    /// # Alpha
    ///
    /// The shader pipeline works in **straight (un-associated) alpha** and
    /// this method preserves it: pixels are returned exactly as composited,
    /// with `R`, `G`, `B` independent of `A`. That is what PNG (and the
    /// `image` crate's RGBA encoders) expect — premultiplying here would
    /// darken every semi-transparent pixel in the saved file.
    ///
    /// The video path premultiplies separately (see
    /// `premultiply_alpha_on_black` in `pipeline.rs`) because ffmpeg drops the
    /// alpha channel when converting to an opaque pixel format, and
    /// premultiplied RGB is exactly the result of flattening onto black.
    fn readback_pixels(
        &self,
        source_texture: &wgpu::Texture,
        spec: &RenderSpec,
    ) -> Result<Vec<u8>> {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Readback Encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: source_texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &self.readback_buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(self.bytes_per_row),
                    rows_per_image: Some(spec.composition.height),
                },
            },
            self.texture_size,
        );
        self.queue.submit(Some(encoder.finish()));

        let buffer_slice = self.readback_buffer.slice(..);
        let (sender, receiver) = std::sync::mpsc::channel();
        buffer_slice.map_async(wgpu::MapMode::Read, move |v| {
            let _ = sender.send(v);
        });

        self.device.poll(wgpu::Maintain::Wait);

        match receiver.recv() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                return Err(RenderError::Gpu(format!(
                    "Failed to map GPU readback buffer: {e} (usually device loss or a validation error)"
                )))
            }
            Err(_) => {
                return Err(RenderError::Gpu(
                    "GPU readback callback never fired (device lost while polling?)".to_string(),
                ))
            }
        }

        let data = buffer_slice.get_mapped_range();
        let total_pixels = (spec.composition.width * spec.composition.height * 4) as usize;
        let mut unpadded_pixels = vec![0u8; total_pixels];
        let mut dest_idx = 0;
        for row in 0..spec.composition.height {
            let start = (row * self.bytes_per_row) as usize;
            let end = start + (spec.composition.width * 4) as usize;
            let row_data = &data[start..end];

            // Copy straight (un-premultiplied) alpha through unchanged.
            unpadded_pixels[dest_idx..dest_idx + row_data.len()].copy_from_slice(row_data);
            dest_idx += row_data.len();
        }
        drop(data);
        self.readback_buffer.unmap();
        Ok(unpadded_pixels)
    }
}

#[cfg(test)]
mod pack_tests {
    use super::*;

    #[test]
    fn vec2_is_padded_to_eight_byte_alignment() {
        // Sorted keys: "a" (scalar, offset 0..4), then "z" (vec2). std140
        // requires the vec2 at offset 8, so bytes 4..8 must be padding.
        let mut params = std::collections::HashMap::new();
        params.insert("a".to_string(), serde_json::json!(1.0));
        params.insert("z".to_string(), serde_json::json!([2.0, 3.0]));

        let buf = pack_custom_params(&params, EvalContext::clip_only(0.0, 1.0, 100, 100));

        assert_eq!(
            &buf[0..4],
            bytemuck::bytes_of(&1.0f32),
            "scalar at offset 0"
        );
        assert_eq!(&buf[4..8], &[0u8; 4], "padding before vec2");
        assert_eq!(
            &buf[8..12],
            bytemuck::bytes_of(&2.0f32),
            "vec2.x at offset 8"
        );
        assert_eq!(
            &buf[12..16],
            bytemuck::bytes_of(&3.0f32),
            "vec2.y at offset 12"
        );
    }

    /// `Timeline::build` must preserve per-track order and produce exactly the
    /// same start times and resolved transitions the per-track methods do — the
    /// invariant that lets the frame loop reuse it instead of re-deriving (and
    /// re-cloning every transition) each frame.
    #[test]
    fn timeline_matches_per_track_derivation() {
        let spec_json = serde_json::json!({
            "version": "1.0",
            "output": "out.mp4",
            "assets": {},
            "audio_tracks": null,
            "composition": { "width": 100, "height": 100, "fps": 30, "duration": 10.0 },
            "tracks": [
                {
                    "id": "t0",
                    "clips": [
                        { "id": "a", "type": "solid", "asset": null, "duration": 2.0 },
                        { "id": "b", "type": "solid", "asset": null, "duration": 3.0 }
                    ],
                    "transitions": [
                        { "id": "x", "type": "fade", "duration": 1.0, "from": "a", "to": "b" }
                    ]
                },
                {
                    "id": "t1",
                    "start": 1.5,
                    "clips": [
                        { "id": "c", "type": "solid", "asset": null, "duration": 4.0 }
                    ]
                }
            ]
        });
        let spec: RenderSpec = serde_json::from_value(spec_json).expect("valid spec");

        let timeline = Timeline::build(&spec);
        assert_eq!(timeline.tracks.len(), spec.tracks.len());

        for (track, tl) in spec.tracks.iter().zip(&timeline.tracks) {
            assert_eq!(tl.start_times, track.get_clip_start_times());
            let expected = track.resolve_transitions();
            assert_eq!(tl.resolved_transitions.len(), expected.len());
            for ((tr, start), (etr, estart)) in tl.resolved_transitions.iter().zip(&expected) {
                assert_eq!(tr.id, etr.id);
                assert_eq!(start, estart);
            }
        }

        // Track 0: clips at 0.0 and 2.0; the (start-less) transition centers on
        // the second clip's start, i.e. 2.0 - 0.5 * 1.0 = 1.5.
        assert_eq!(timeline.tracks[0].start_times, vec![0.0, 2.0]);
        assert_eq!(timeline.tracks[0].resolved_transitions[0].1, 1.5);
        // Track 1 honours its 1.5s track-level start offset.
        assert_eq!(timeline.tracks[1].start_times, vec![1.5]);
    }
}
