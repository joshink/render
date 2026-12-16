---
name: render
description: Author render specs, produce videos/stills with the headless GPU render engine, or debug render output.
---

# render

Headless GPU compositor (`wgpu`/WGSL). Takes one `.json` or `.kdl` spec and
outputs a PNG/JPG still or H.264/AAC MP4.

```bash
cargo run --release -- spec.json                  # render
cargo run --release -- timeline.kdl --emit-json   # inspect transpiled JSON
cargo test --lib --test shaders                   # unit + WGSL checks (no GPU)
cargo test --release --test integration           # GPU + FFmpeg suite
```

Schema: `SPEC.md`. KDL syntax: `KDL.md`. Fixtures: `tests/fixtures/`.

## Minimal Spec

```json
{
  "version": "1.0",
  "output": "out.mp4",
  "composition": { "width": 1280, "height": 720, "fps": 30, "duration": 4.0 },
  "assets": {
    "bg":    { "type": "image", "path": "input.jpg" },
    "title": { "type": "font",  "path": "fonts/Inter-VF.ttf" }
  },
  "tracks": [
    {
      "id": "bg",
      "clips": [
        {
          "id": "bg1",
          "type": "media",
          "asset": "bg",
          "duration": 4.0,
          "scale_mode": "fill",
          "effects": [ { "type": "glow", "params": { "intensity": 1.0, "radius": 4.0 } } ]
        }
      ]
    },
    {
      "id": "fg",
      "clips": [
        {
          "id": "headline",
          "type": "text",
          "duration": 4.0,
          "text_params": { "text": "HELLO", "font": "title", "font_size": 72, "color": [1, 1, 1, 1] },
          "transform": {
            "opacity": [
              { "time": 0.0, "value": 0.0, "easing": "ease_out" },
              { "time": 1.0, "value": 1.0 }
            ]
          }
        }
      ]
    }
  ]
}
```

Clip types: `media`, `solid`, `text`, `effect`. Numeric fields accept constants,
keyframe arrays, or `{ "expression": "..." }` with `time`, `clip_time`,
`clip.duration`, `comp.width`, `comp.height`, `pi`, and `sin cos tan abs sqrt
pow min max clamp`.

## Iterating

- **Output formats**: `.mp4`/`mux://` (H.264 + AAC; opt in to hardware H.264
  with `encode.hw: true`), `.mov` (ProRes 4444 with straight alpha), `.webm`
  (VP9 with straight alpha + Opus), `.gif` (palette-transparent loop), or any
  image extension (`.png`, `.jpg`) for a single still frame at `--at` (default
  `t = 0`). Combine `--at <sec> -o frame.png --watch` for fast live iteration.
- **Discover shaders**: `render shaders` (or `render shaders --json`) lists all
  built-in and `-I` shaders with their reflected parameter names and defaults.
- **`--debug ./debug`** writes `logs.txt`, `review.json`, and spot-check PNGs
  at clip boundaries, transitions, and effect events.
- **KDL debugging**: KDL is one-way; run `--emit-json` to verify what a `.kdl`
  spec expands to.

## Gotchas

- **Library resolution**: searches `RENDER_LIBRARY_PATH`, `./library`, then
  parent directories of the executable. Missing `library/` exits with code `1`.
- **Logging & exit codes**: all failures exit with code `1`. Diagnostic logs go
  to `stderr` (configured via `RUST_LOG`); `stdout` stays clean for
  `--emit-json` and `mux://` asset IDs.
- **FFmpeg required for `.mp4`**: failed encodes fail the render before upload.
- **Sequential tracks**: clips on one track cannot overlap; start times are
  `track.start + Σdurations + Σoffsets`. Use separate tracks to layer (`0` =
  backmost).
- **Transitions**: cross-blend clips on the same track (`from`/`to`); `start`
  defaults to `to.start - duration / 2`.
- **`video` assets**: decoded frame-by-frame via `ffmpeg`/`ffprobe` (honoring `trim_start` and rotation metadata; holds the last frame past EOF). Audio streams work on `audio_tracks`.
- **Bad expressions**: log one `[WARN]` per unique expression and fall back to
  the field's default. Use `pow(x, y)` (no `^` operator).
- **Keyframe times**: relative to clip start, not absolute timeline.
- **Default-off effects**: `bloom`, `blur`, `depth_blur`, `film_flicker`,
  `film_grain`, `flow`, `glow` default to `0.0` intensity/radius — pass explicit
  `params`.
- **Per-frame noise & MP4 size**: `film_grain` and animated dithering break
  inter-frame compression and inflate `.mp4` bitrates. Cap via `output.encode`:
  `"encode": { "crf": 28, "max_bitrate": "12M" }` (KDL: `encode crf=28
  max_bitrate="12M"`).
- **Units**: colors are `0.0–1.0` `[r, g, b, a]`, rotation is degrees, default
  position is canvas center.
- **Custom WGSL shaders**: validated and reflected by name via `naga`
  (`f32`, `i32`, `u32`, `vec2/3/4<f32>`). Struct fields may be in any order;
  omitted params get metadata defaults or `0.0`. Invalid WGSL returns a shader
  error before GPU compilation (`SPEC.md` §7).
- **Audio controls**: `audio_track` accepts `volume`; audio `clip` accepts
  `volume`, `fade_in`, `fade_out`, and `loop`. Multi-clip mixes apply a soft
  limiter (`alimiter`) so overlapping clips don't clip.
- **Motion-graphics primitives**: clips accept dynamic `corner_radius`; layout
  trees support `box`/`rect` containers plus `background`/`bg`, `corner_radius`,
  `border_width`, `border_color` on any layout node, `shadow_color`/
  `shadow_offset` on text, and `cubic-bezier(x1, y1, x2, y2)` easing strings.

## Server Mode

```bash
render serve --port 8080 --concurrency 1 --api-key "$RENDER_API_KEY"
curl -s -X POST localhost:8080/render -H 'Content-Type: application/json' -H "Authorization: Bearer $RENDER_API_KEY" --data @spec.json
curl -N -H "Authorization: Bearer $RENDER_API_KEY" localhost:8080/render/<id>/events
curl -X DELETE -H "Authorization: Bearer $RENDER_API_KEY" localhost:8080/render/<id>
```

- Rejects (`422`) local outputs, local assets outside `library/`, private/
  loopback/metadata URLs (unless `--allow-private-urls`), and compositions over
  `7680×7680`, `120 fps`, `3600s`, or `180,000` frames.
- `POST /render` accepts optional `X-Webhook-Url` (or `?webhook_url=`) for
  async terminal status callbacks, returns `202` with `Location`, or `503`
  (`Retry-After: 5`) when full. `DELETE /render/{id}` cancels queued/running
  jobs. Finished jobs evict after 15 minutes (`404`).

## Engine Internals

- GPU readback rows are 256-byte aligned and must be unpadded on CPU.
- Uniform structs require std140 16-byte alignment (`#[repr(C)]`, explicit
  padding, `bytemuck::Pod`).
- GPU passes for each frame batch into one `CommandEncoder` via dynamic-offset
  uniform slots (256 KiB slab) and pipe frames to FFmpeg on a bounded async
  writer thread.
