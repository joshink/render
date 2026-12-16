//! WGSL validation and uniform-struct reflection via `naga`.
//!
//! Every WGSL shader is parsed and validated with `naga` before it reaches
//! `wgpu::Device::create_shader_module`, so malformed user shaders return a
//! clean [`RenderError::Shader`] with line/column diagnostics instead of
//! panicking inside the GPU backend.
//!
//! At the same time we inspect the shader's custom-parameters uniform struct
//! (`@group(0) @binding(3)` for effects, `@group(0) @binding(4)` for
//! transitions) and record each member's exact byte offset and scalar/vector
//! type. Packing parameters by name against this reflected layout removes the
//! fragile alphabetical-ordering requirement and lets callers omit any subset
//! of parameters without misaligning subsequent fields.

use crate::config::EffectParamMetadata;
use crate::error::{RenderError, Result};
use crate::eval::{evaluate_float, evaluate_vec2, evaluate_vec3, evaluate_vec4, EvalContext};
use std::collections::HashMap;

/// Supported WGSL uniform member types for custom shader parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UniformFieldKind {
    F32,
    I32,
    U32,
    Vec2F32,
    Vec3F32,
    Vec4F32,
}

/// One reflected member inside a shader's custom-parameters uniform struct.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniformField {
    pub name: String,
    pub offset: usize,
    pub kind: UniformFieldKind,
}

/// Byte layout of a shader's custom-parameters uniform struct, derived
/// directly from the WGSL AST via `naga`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UniformStructLayout {
    pub fields: Vec<UniformField>,
    /// 16-byte-aligned buffer size in bytes (at least 16).
    pub buffer_size: usize,
}

fn is_padding_field(name: &str) -> bool {
    name.starts_with('_') || name.to_ascii_lowercase().contains("padding")
}

/// Parses and validates WGSL source code using `naga`, returning the compiled
/// IR module or a readable [`RenderError::Shader`].
pub fn parse_and_validate_wgsl(label: &str, source: &str) -> Result<naga::Module> {
    let module = naga::front::wgsl::parse_str(source).map_err(|e| {
        RenderError::Shader(format!(
            "WGSL parse error in '{}':\n{}",
            label,
            e.emit_to_string(source)
        ))
    })?;

    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    );
    validator
        .validate(&module)
        .map_err(|e| RenderError::Shader(format!("WGSL validation error in '{}': {}", label, e)))?;

    Ok(module)
}

/// Extracts the custom-parameters uniform struct layout from a validated WGSL
/// module. Looks for `@group(0) @binding(expected_binding)` in `Uniform`
/// address space, returning `Ok(None)` for shaders that declare no custom
/// uniform block (e.g. `fade.wgsl`).
pub fn reflect_custom_params_layout(
    label: &str,
    module: &naga::Module,
    expected_binding: u32,
    max_buffer_size: usize,
) -> Result<Option<UniformStructLayout>> {
    let custom_var = module.global_variables.iter().find(|(_, gv)| {
        gv.space == naga::AddressSpace::Uniform
            && gv
                .binding
                .as_ref()
                .is_some_and(|b| b.group == 0 && b.binding == expected_binding)
    });

    let Some((_, gv)) = custom_var else {
        return Ok(None);
    };

    let ty = &module.types[gv.ty];
    let naga::TypeInner::Struct { members, span } = &ty.inner else {
        return Err(RenderError::Shader(format!(
            "Shader '{}': uniform at @group(0) @binding({}) must be a struct",
            label, expected_binding
        )));
    };

    let buffer_size = ((*span as usize) + 15) & !15;
    let buffer_size = buffer_size.max(16);
    if buffer_size > max_buffer_size {
        return Err(RenderError::Shader(format!(
            "Shader '{}': CustomParams struct size ({} bytes) exceeds maximum uniform buffer size ({} bytes)",
            label, buffer_size, max_buffer_size
        )));
    }

    let mut fields = Vec::with_capacity(members.len());
    for member in members {
        let Some(name) = member.name.clone() else {
            continue;
        };
        if is_padding_field(&name) {
            continue;
        }
        let member_ty = &module.types[member.ty];
        let kind = match member_ty.inner {
            naga::TypeInner::Scalar(scalar) => match (scalar.kind, scalar.width) {
                (naga::ScalarKind::Float, 4) => UniformFieldKind::F32,
                (naga::ScalarKind::Sint, 4) => UniformFieldKind::I32,
                (naga::ScalarKind::Uint, 4) => UniformFieldKind::U32,
                _ => {
                    return Err(RenderError::Shader(format!(
                        "Shader '{}': unsupported scalar type for CustomParams field '{}'",
                        label, name
                    )))
                }
            },
            naga::TypeInner::Vector { size, scalar }
                if scalar.kind == naga::ScalarKind::Float && scalar.width == 4 =>
            {
                match size {
                    naga::VectorSize::Bi => UniformFieldKind::Vec2F32,
                    naga::VectorSize::Tri => UniformFieldKind::Vec3F32,
                    naga::VectorSize::Quad => UniformFieldKind::Vec4F32,
                }
            }
            _ => {
                return Err(RenderError::Shader(format!(
                    "Shader '{}': unsupported type for CustomParams field '{}' (supported: f32, i32, u32, vec2<f32>, vec3<f32>, vec4<f32>)",
                    label, name
                )))
            }
        };

        fields.push(UniformField {
            name,
            offset: member.offset as usize,
            kind,
        });
    }

    Ok(Some(UniformStructLayout {
        fields,
        buffer_size,
    }))
}

/// Packs spec parameters into a GPU uniform buffer using the shader's
/// naga-reflected [`UniformStructLayout`] and optional shader metadata defaults.
///
/// Fields are matched **by name**, written directly at their reflected WGSL
/// byte offset, so declaration order in `CustomParams` never causes silent
/// misalignment and omitted fields cleanly receive their metadata default (or
/// `0.0`).
pub fn pack_shader_params(
    layout: Option<&UniformStructLayout>,
    params_meta: Option<&[EffectParamMetadata]>,
    raw_params: Option<&HashMap<String, serde_json::Value>>,
    ctx: EvalContext,
) -> Vec<u8> {
    let Some(layout) = layout else {
        return vec![0u8; 16];
    };

    let mut buffer = vec![0u8; layout.buffer_size];

    for field in &layout.fields {
        // Look up optional metadata entry targeting this struct field (handles
        // target aliases such as `lut -> has_lut` and `depth_map -> use_map`).
        let meta = params_meta.and_then(|list| {
            list.iter()
                .find(|m| m.target_name() == field.name || m.name == field.name)
        });

        // Special case: asset-presence flags (`lut` / `depth_map`) encode 1
        // when a non-empty asset id string is supplied, else 0.
        if let Some(m) = meta {
            if m.param_type == "lut" || m.param_type == "depth_map" {
                let present = raw_params
                    .and_then(|map| map.get(&m.name))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty());
                let flag: i32 = if present { 1 } else { 0 };
                match field.kind {
                    UniformFieldKind::I32 => {
                        write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&flag));
                    }
                    UniformFieldKind::U32 => {
                        let u = flag as u32;
                        write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&u));
                    }
                    UniformFieldKind::F32 => {
                        let f = flag as f32;
                        write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&f));
                    }
                    _ => {}
                }
                continue;
            }
        }

        let default_f32 = meta.map(|m| m.default).unwrap_or(0.0);
        let raw_val = raw_params.and_then(|map| {
            meta.and_then(|m| map.get(&m.name))
                .or_else(|| map.get(&field.name))
        });

        match field.kind {
            UniformFieldKind::F32 => {
                let v = raw_val
                    .map(|val| evaluate_float(val, ctx, default_f32))
                    .unwrap_or(default_f32);
                write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&v));
            }
            UniformFieldKind::I32 => {
                let f = raw_val
                    .map(|val| evaluate_float(val, ctx, default_f32))
                    .unwrap_or(default_f32);
                let is_bool = meta.is_some_and(|m| m.param_type == "bool")
                    || raw_val.is_some_and(|v| v.is_boolean());
                let v = if is_bool {
                    if f > 0.5 {
                        1i32
                    } else {
                        0i32
                    }
                } else {
                    f.round() as i32
                };
                write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&v));
            }
            UniformFieldKind::U32 => {
                let f = raw_val
                    .map(|val| evaluate_float(val, ctx, default_f32))
                    .unwrap_or(default_f32);
                let is_bool = meta.is_some_and(|m| m.param_type == "bool")
                    || raw_val.is_some_and(|v| v.is_boolean());
                let v = if is_bool {
                    if f > 0.5 {
                        1u32
                    } else {
                        0u32
                    }
                } else {
                    f.max(0.0).round() as u32
                };
                write_bytes(&mut buffer, field.offset, bytemuck::bytes_of(&v));
            }
            UniformFieldKind::Vec2F32 => {
                let v = raw_val
                    .map(|val| evaluate_vec2(val, ctx, [default_f32; 2]))
                    .unwrap_or([default_f32; 2]);
                write_bytes(&mut buffer, field.offset, bytemuck::cast_slice(&v));
            }
            UniformFieldKind::Vec3F32 => {
                let v = raw_val
                    .map(|val| evaluate_vec3(val, ctx, [default_f32; 3]))
                    .unwrap_or([default_f32; 3]);
                write_bytes(&mut buffer, field.offset, bytemuck::cast_slice(&v));
            }
            UniformFieldKind::Vec4F32 => {
                let v = raw_val
                    .map(|val| evaluate_vec4(val, ctx, [default_f32; 4]))
                    .unwrap_or([default_f32; 4]);
                write_bytes(&mut buffer, field.offset, bytemuck::cast_slice(&v));
            }
        }
    }

    buffer
}

fn write_bytes(dst: &mut [u8], offset: usize, src: &[u8]) {
    if offset + src.len() <= dst.len() {
        dst[offset..offset + src.len()].copy_from_slice(src);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNORDERED_SHADER: &str = r#"
@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;

struct CustomParams {
    zeta: f32,
    alpha_vec: vec2<f32>,
    enabled: i32,
    tint: vec4<f32>,
    _pad: u32,
}
@group(0) @binding(3) var<uniform> params: CustomParams;

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    let c = textureLoad(input_tex, vec2<i32>(id.xy), 0);
    let _u = params.zeta + params.alpha_vec.x + f32(params.enabled) + params.tint.r;
    textureStore(output_tex, vec2<i32>(id.xy), c);
}
"#;

    #[test]
    fn reflects_non_alphabetical_struct_with_std140_offsets() {
        let module = parse_and_validate_wgsl("unordered", UNORDERED_SHADER).unwrap();
        let layout = reflect_custom_params_layout("unordered", &module, 3, 1024)
            .unwrap()
            .expect("expected CustomParams layout");

        // WGSL offsets:
        //   zeta (f32): offset 0
        //   alpha_vec (vec2<f32>, align 8): offset 8
        //   enabled (i32): offset 16
        //   tint (vec4<f32>, align 16): offset 32
        //   _pad (skipped): offset 48, struct span padded to 64
        assert_eq!(layout.fields.len(), 4);
        assert_eq!(layout.fields[0].name, "zeta");
        assert_eq!(layout.fields[0].offset, 0);
        assert_eq!(layout.fields[0].kind, UniformFieldKind::F32);

        assert_eq!(layout.fields[1].name, "alpha_vec");
        assert_eq!(layout.fields[1].offset, 8);
        assert_eq!(layout.fields[1].kind, UniformFieldKind::Vec2F32);

        assert_eq!(layout.fields[2].name, "enabled");
        assert_eq!(layout.fields[2].offset, 16);
        assert_eq!(layout.fields[2].kind, UniformFieldKind::I32);

        assert_eq!(layout.fields[3].name, "tint");
        assert_eq!(layout.fields[3].offset, 32);
        assert_eq!(layout.fields[3].kind, UniformFieldKind::Vec4F32);

        assert_eq!(layout.buffer_size, 64);

        // Passing only a subset of params still puts each value at its exact
        // reflected offset (zeta omitted -> 0.0, alpha_vec -> [2, 3], enabled -> 1, tint -> [1, 0.5, 0.25, 1]).
        let mut raw = HashMap::new();
        raw.insert("alpha_vec".to_string(), serde_json::json!([2.0, 3.0]));
        raw.insert("enabled".to_string(), serde_json::json!(true));
        raw.insert("tint".to_string(), serde_json::json!([1.0, 0.5, 0.25, 1.0]));

        let ctx = EvalContext::clip_only(0.0, 1.0, 100, 100);
        let buf = pack_shader_params(Some(&layout), None, Some(&raw), ctx);
        assert_eq!(buf.len(), 64);
        assert_eq!(&buf[0..4], bytemuck::bytes_of(&0.0f32));
        assert_eq!(&buf[8..12], bytemuck::bytes_of(&2.0f32));
        assert_eq!(&buf[12..16], bytemuck::bytes_of(&3.0f32));
        assert_eq!(&buf[16..20], bytemuck::bytes_of(&1i32));
        assert_eq!(&buf[32..48], bytemuck::bytes_of(&[1.0f32, 0.5, 0.25, 1.0]));
    }

    #[test]
    fn metadata_target_alias_and_defaults_bind_by_name() {
        let lut_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/library/effects/lut.wgsl"
        ))
        .unwrap();
        let meta_json = crate::config::extract_metadata(&lut_src).unwrap();
        let meta: crate::config::EffectMetadata = serde_json::from_str(&meta_json).unwrap();
        let module = parse_and_validate_wgsl("lut", &lut_src).unwrap();
        let layout = reflect_custom_params_layout("lut", &module, 3, 1024)
            .unwrap()
            .unwrap();

        // Omit `amount` (default 1.0) and supply `lut: "grade"` (sets `has_lut = 1`).
        let mut raw = HashMap::new();
        raw.insert("lut".to_string(), serde_json::json!("grade"));
        let ctx = EvalContext::clip_only(0.0, 1.0, 100, 100);
        let buf = pack_shader_params(Some(&layout), Some(&meta.params), Some(&raw), ctx);

        assert_eq!(&buf[0..4], bytemuck::bytes_of(&1.0f32));
        assert_eq!(&buf[4..8], bytemuck::bytes_of(&1i32));
    }

    #[test]
    fn invalid_wgsl_returns_shader_error() {
        let err = parse_and_validate_wgsl("broken", "fn main( { syntax error").unwrap_err();
        assert!(
            matches!(err, RenderError::Shader(_)),
            "expected Shader error, got {:?}",
            err
        );
        assert!(err.to_string().contains("WGSL parse error"));
    }

    #[test]
    fn shader_without_custom_params_returns_none_layout() {
        let fade_src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/library/transitions/fade.wgsl"
        ))
        .unwrap();
        let module = parse_and_validate_wgsl("fade", &fade_src).unwrap();
        let layout = reflect_custom_params_layout("fade", &module, 4, 1024).unwrap();
        assert!(layout.is_none());

        let buf = pack_shader_params(None, None, None, EvalContext::clip_only(0.0, 1.0, 100, 100));
        assert_eq!(buf, vec![0u8; 16]);
    }

    #[test]
    fn all_library_effects_and_transitions_reflect_cleanly() {
        let lib = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("library");
        for (subdir, binding) in [("effects", 3u32), ("transitions", 4u32)] {
            for entry in std::fs::read_dir(lib.join(subdir)).unwrap() {
                let path = entry.unwrap().path();
                if path.extension().and_then(|e| e.to_str()) != Some("wgsl") {
                    continue;
                }
                let src = std::fs::read_to_string(&path).unwrap();
                let label = path.file_stem().unwrap().to_str().unwrap();
                let module = parse_and_validate_wgsl(label, &src).unwrap();
                reflect_custom_params_layout(label, &module, binding, 1024)
                    .unwrap_or_else(|e| panic!("reflection failed for {:?}: {}", path, e));
            }
        }
    }
}
