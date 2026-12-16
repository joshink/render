// Custom post-processing shader demonstrating naga uniform reflection:
// CustomParams fields are intentionally declared in non-alphabetical order
// and mix f32 with vec3<f32>.

@group(0) @binding(0) var input_tex: texture_2d<f32>;
@group(0) @binding(1) var output_tex: texture_storage_2d<rgba8unorm, write>;

struct EngineParams {
    time: f32,
    clip_time: f32,
    progress: f32,
    width: u32,
    height: u32,
}
@group(0) @binding(2) var<uniform> engine: EngineParams;

struct CustomParams {
    vignette_strength: f32,
    feather: f32,
    letterbox: f32,
    tint: vec3<f32>,
}
@group(0) @binding(3) var<uniform> params: CustomParams;

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= engine.width || id.y >= engine.height) {
        return;
    }

    let coord = vec2<i32>(id.xy);
    let uv = (vec2<f32>(id.xy) + 0.5) / vec2<f32>(f32(engine.width), f32(engine.height));
    let src = textureLoad(input_tex, coord, 0);

    // Subtle cinema letterbox bars when `letterbox > 0.0`.
    let bar = clamp(params.letterbox, 0.0, 0.25);
    if (bar > 0.0001 && (uv.y < bar || uv.y > 1.0 - bar)) {
        textureStore(output_tex, coord, vec4<f32>(0.02, 0.02, 0.03, src.a));
        return;
    }

    // Aspect-aware radial vignette.
    let centered = (uv - 0.5) * vec2<f32>(1.15, 1.0);
    let dist = length(centered);
    let soft = max(params.feather, 0.05);
    let vig = 1.0 - smoothstep(0.45, 0.45 + soft, dist) * clamp(params.vignette_strength, 0.0, 1.0);

    // Multiplicative tint (defaults to neutral white when tint == 0).
    let has_tint = params.tint.x + params.tint.y + params.tint.z;
    let grade = select(vec3<f32>(1.0), params.tint, has_tint > 0.001);

    let graded = clamp(src.rgb * grade * vig, vec3<f32>(0.0), vec3<f32>(1.0));
    textureStore(output_tex, coord, vec4<f32>(graded, src.a));
}
