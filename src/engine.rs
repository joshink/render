//! GPU render pipeline for the composition engine.
//!
//! This module owns the core render loop: it manages GPU textures, dispatches
//! compute shaders (compositor, built-in effects, and custom user shaders),
//! and reads the final pixel buffer back to the CPU for encoding.

use crate::config::{
    get_typed_asset_id_from_effect, Asset, Clip, ClipType, CompositorParams, Effect,
    EffectParamMetadata, RenderSpec, ScaleMode, ShaderRegistry, Transition,
};
use crate::error::{RenderError, Result};
use crate::eval::EvalContext;
use crate::shader_layout::{pack_shader_params, UniformStructLayout};
use crate::video::VideoPool;
use log::error;
use std::cell::RefCell;
use std::sync::Arc;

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

/// A GPU texture paired with its default `TextureView` so hot-loop compute
/// passes reuse the view instead of allocating one per dispatch.
pub(crate) struct RenderTexture {
    pub(crate) texture: wgpu::Texture,
    pub(crate) view: wgpu::TextureView,
}

impl RenderTexture {
    pub(crate) fn new(texture: wgpu::Texture) -> Self {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        Self { texture, view }
    }
}

/// A compiled custom effect/transition shader paired with its naga-reflected
/// `CustomParams` uniform layout and optional metadata defaults.
#[derive(Clone)]
pub(crate) struct CompiledShader {
    pub(crate) pipeline: Arc<wgpu::ComputePipeline>,
    pub(crate) layout: Option<UniformStructLayout>,
    pub(crate) params_meta: Option<Vec<EffectParamMetadata>>,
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
    pub(crate) device: Arc<wgpu::Device>,
    pub(crate) queue: Arc<wgpu::Queue>,
    pub(crate) registry: ShaderRegistry,
    pub(crate) gpu_textures: std::collections::HashMap<String, RenderTexture>,
    pub(crate) video_pool: RefCell<VideoPool>,
    pub(crate) font_assets: std::collections::HashMap<String, Vec<u8>>,
    pub(crate) transparent_texture: RenderTexture,
    pub(crate) text_scratch_texture: RenderTexture,
    pub(crate) texture_a: RenderTexture,
    pub(crate) texture_b: RenderTexture,
    pub(crate) texture_c: RenderTexture,
    pub(crate) texture_d: RenderTexture,
    pub(crate) clip_scratch_a: RenderTexture,
    pub(crate) clip_scratch_b: RenderTexture,
    pub(crate) feedback_texture_a: RenderTexture,
    pub(crate) feedback_texture_b: RenderTexture,
    pub(crate) compositor_params_buffer: wgpu::Buffer,
    pub(crate) engine_params_buffer: wgpu::Buffer,
    pub(crate) custom_params_buffer: wgpu::Buffer,
    pub(crate) transition_engine_params_buffer: wgpu::Buffer,
    pub(crate) transition_custom_params_buffer: wgpu::Buffer,
    pub(crate) compositor_pipeline: Arc<wgpu::ComputePipeline>,
    pub(crate) compositor_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    pub(crate) custom_shader_pipelines: std::collections::HashMap<String, CompiledShader>,
    pub(crate) known_shader_ids: Vec<String>,
    pub(crate) effect_bind_group_layout: Arc<wgpu::BindGroupLayout>,
    pub(crate) transition_bind_group_layout: Arc<wgpu::BindGroupLayout>,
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
        input: &mut &'a RenderTexture,
        output: &mut &'a RenderTexture,
    ) -> Result<()> {
        let expanded_effects = spec.expand_effects(&clip.effects, ctx, 0);

        if expanded_effects.is_empty() {
            match clip.clip_type {
                ClipType::Media | ClipType::Solid => {
                    self.composite_media_clip(clip, ctx, input, output, false)?;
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
                self.composite_media_clip(clip, ctx, &mut clip_in, &mut clip_out, true)?;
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
    fn clear_canvas(&self, texture: &RenderTexture) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Clear Base Texture"),
            });
        {
            let _render_pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("Clear Render Pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &texture.view,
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
        media_texture: &RenderTexture,
        comp_params: &CompositorParams,
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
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
                    resource: wgpu::BindingResource::TextureView(&current_input.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&media_texture.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&current_output.view),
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

    /// Uploads the decoded frame for a streaming `Asset::Video` into its GPU
    /// texture when the requested `(stream_key, frame)` differs from what is
    /// already uploaded. No-op for still images.
    fn sync_video_texture(&self, stream_key: &str, asset_id: &str, source_time: f32) -> Result<()> {
        let mut pool = self.video_pool.borrow_mut();
        if let Some((width, height, rgba)) =
            pool.fetch_frame_if_changed(stream_key, asset_id, source_time)?
        {
            if let Some(tex) = self.gpu_textures.get(asset_id) {
                self.queue.write_texture(
                    wgpu::ImageCopyTexture {
                        texture: &tex.texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    rgba,
                    wgpu::ImageDataLayout {
                        offset: 0,
                        bytes_per_row: Some(4 * width),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        Ok(())
    }

    /// Composites a media or solid-colour clip onto the current canvas.
    fn composite_media_clip<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
        isolate_for_effects: bool,
    ) -> Result<()> {
        if clip.clip_type == ClipType::Media {
            if let Some(ref asset_id) = clip.asset {
                let stream_key = format!("clip:{}:{}", clip.id, asset_id);
                let source_time = clip.trim_start + ctx.clip_time;
                self.sync_video_texture(&stream_key, asset_id, source_time)?;
            }
        }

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
            let clip_width = media_texture_ref.texture.width() as f32;
            let clip_height = media_texture_ref.texture.height() as f32;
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
        Ok(())
    }

    /// Composites a full-canvas layer texture onto `(current_input, current_output)`
    /// at 1:1 placement, applying the clip's opacity and blend mode.
    fn composite_full_frame_layer<'a>(
        &self,
        clip: &Clip,
        ctx: EvalContext,
        layer_texture: &RenderTexture,
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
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
            corner_radius: 0.0,
            _padding: 0,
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
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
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
            let (root_x, root_y, root_w, root_h) = match &resolved.r#type {
                crate::layout::ResolvedNodeType::Box { width, height, .. }
                    if width.is_some() || height.is_some() =>
                {
                    let w = width.unwrap_or(ctx.width as f32);
                    let h = height.unwrap_or(ctx.height as f32);
                    (
                        (ctx.width as f32 - w) * 0.5,
                        (ctx.height as f32 - h) * 0.5,
                        w,
                        h,
                    )
                }
                _ => (0.0, 0.0, ctx.width as f32, ctx.height as f32),
            };
            resolved.arrange(root_x, root_y, root_w, root_h);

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
                    texture: &self.text_scratch_texture.texture,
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
            shadow_color: params.shadow_color.clone(),
            shadow_offset: params.shadow_offset.clone(),
            axes: params.axes.clone(),
            ..Default::default()
        }
    }

    /// Dispatches an effect (either built-in or custom) using the unified compute layout.
    fn dispatch_effect<'a>(
        &self,
        effect: &Effect,
        shader_id: &str,
        ctx: EvalContext,
        fps: u32,
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
    ) -> Result<()> {
        let Some(compiled) = self.custom_shader_pipelines.get(shader_id) else {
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

        let custom_params_data = pack_shader_params(
            compiled.layout.as_ref(),
            compiled.params_meta.as_deref(),
            effect.params.as_ref(),
            ctx,
        );
        self.queue
            .write_buffer(&self.custom_params_buffer, 0, &custom_params_data);

        let depth_asset_id = get_typed_asset_id_from_effect(&self.registry, effect, "depth_map");
        if let Some(ref asset_id) = depth_asset_id {
            let stream_key = format!("depth:{}", asset_id);
            self.sync_video_texture(&stream_key, asset_id, ctx.clip_time)?;
        }
        let depth_texture_ref = depth_asset_id
            .as_deref()
            .and_then(|asset_id| self.gpu_textures.get(asset_id))
            .unwrap_or(&self.transparent_texture);

        let lut_texture_ref = get_typed_asset_id_from_effect(&self.registry, effect, "lut")
            .and_then(|asset_id| self.gpu_textures.get(&asset_id))
            .unwrap_or(&self.transparent_texture);

        let frame_idx = (ctx.time * fps as f32).round() as u32;
        let (feedback_in, feedback_out) = if frame_idx.is_multiple_of(2) {
            (&self.feedback_texture_a, &self.feedback_texture_b)
        } else {
            (&self.feedback_texture_b, &self.feedback_texture_a)
        };

        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(&format!("Effect Bind Group: {}", shader_id)),
            layout: &self.effect_bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&current_input.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&current_output.view),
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
                    resource: wgpu::BindingResource::TextureView(&depth_texture_ref.view),
                },
                wgpu::BindGroupEntry {
                    binding: 5,
                    resource: wgpu::BindingResource::TextureView(&feedback_in.view),
                },
                wgpu::BindGroupEntry {
                    binding: 6,
                    resource: wgpu::BindingResource::TextureView(&feedback_out.view),
                },
                wgpu::BindGroupEntry {
                    binding: 7,
                    resource: wgpu::BindingResource::TextureView(&lut_texture_ref.view),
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
            compute_pass.set_pipeline(&compiled.pipeline);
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
        self.known_shader_ids.join(", ")
    }

    fn dispatch_expanded_effects<'a>(
        &self,
        effects: &[Effect],
        ctx: EvalContext,
        fps: u32,
        current_input: &mut &'a RenderTexture,
        current_output: &mut &'a RenderTexture,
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
        tex_from: &RenderTexture,
        tex_to: &RenderTexture,
        output_tex: &RenderTexture,
    ) -> Result<()> {
        let shader_id = tr.shader.as_deref().unwrap_or(&tr.transition_type);
        let Some(compiled) = self.custom_shader_pipelines.get(shader_id) else {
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

        let custom_params_data = pack_shader_params(
            compiled.layout.as_ref(),
            compiled.params_meta.as_deref(),
            tr.params.as_ref(),
            ctx,
        );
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
                    resource: wgpu::BindingResource::TextureView(&tex_from.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&tex_to.view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&output_tex.view),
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
            compute_pass.set_pipeline(&compiled.pipeline);
            compute_pass.set_bind_group(0, &bind_group, &[]);
            compute_pass.dispatch_workgroups(self.workgroups_x, self.workgroups_y, 1);
        }
        self.queue.submit(Some(encoder.finish()));
        Ok(())
    }

    fn copy_texture(&self, source: &RenderTexture, destination: &RenderTexture) {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Copy Texture"),
            });
        encoder.copy_texture_to_texture(
            wgpu::ImageCopyTexture {
                texture: &source.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyTexture {
                texture: &destination.texture,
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
        source_texture: &RenderTexture,
        spec: &RenderSpec,
    ) -> Result<Vec<u8>> {
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("Readback Encoder"),
            });
        encoder.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: &source_texture.texture,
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
mod timeline_tests {
    use super::*;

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
