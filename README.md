# render

Headless, GPU-accelerated video and image composition engine in Rust.

`render` takes a single declarative JSON or KDL specification — tracks, clips,
effects, transitions, text layouts, and audio — and renders PNG/JPG stills,
H.264/AAC `.mp4` (software or hardware-encoded), alpha-preserving ProRes 4444
`.mov` and VP9 `.webm`, or animated `.gif` using WebGPU (`wgpu`) compute shaders.

> Experimental / educational codebase; not hardened for untrusted multi-tenant
> workloads or arbitrary untrusted WGSL shaders.

## Contents

- [Quick Start](#quick-start)
- [Showcase Demo](#showcase-demo)
- [Input Formats](#input-formats)
- [Capabilities](#capabilities)
- [Server Mode](#server-mode)
- [Library Resolution](#library-resolution)
- [Credits & License](#credits--license)

## Quick Start

### Prerequisites

- Rust toolchain (`rustc` / `cargo`, ≥ 1.88)
- GPU backend: Metal (macOS), Vulkan (Linux/Windows), or DX12 (Windows)
- `ffmpeg` and `ffprobe` on `PATH` (required for `video` assets and animated outputs: `.mp4`, `.mov`, `.webm`, `.gif`)

### Build & Run

```bash
git clone https://github.com/joshink/render.git
cd render
cargo build --release

# Render a bundled fixture → tests/fixtures/outputs/01_identity.png
cargo run --release -- tests/fixtures/01_identity.json
```

### Install

```bash
./install.sh                      # installs to ~/.local (no sudo)
./install.sh --prefix /usr/local  # system-wide
./install.sh --uninstall
```

`install.sh` places the binary alongside `library/` under `$PREFIX/lib/render/`
and symlinks `$PREFIX/bin/render`, so executable-relative library resolution
works from any working directory.

### Test

```bash
cargo test --lib --test shaders        # unit + WGSL validation tests (no GPU required)
cargo test --release --test integration # end-to-end GPU & FFmpeg suite
```

## Showcase Demo

[![Nocturne showcase preview](./examples/showcase/preview.jpg)](./examples/showcase/demo.mp4)

[Watch rendered output (`examples/showcase/demo.mp4`, 913 KB)](./examples/showcase/demo.mp4)

A 10-second 720p reel in [examples/showcase/showcase.kdl](./examples/showcase/showcase.kdl)
combining multi-track compositing, `screen` blending, a 3D `.cube` LUT, a
reusable preset, `bloom`, `film_grain`, `chromatic_aberration`, `hue_rotate`, a
custom naga-reflected WGSL shader ([vignette_grade.wgsl](./examples/showcase/shaders/vignette_grade.wgsl)),
`flash_burn` and `slide_switch` transitions, nested `vstack`/`hstack`/`spacer`
text layouts with animated variable-font weight and staggered letter/word/line
transitions, keyframes, expressions, H.264 encode caps, and two-track audio
mixing.

```bash
cargo run --release -- examples/showcase/showcase.kdl
# → examples/showcase/output.mp4
```

## Input Formats

`render` accepts `.json` specs ([SPEC.md](./SPEC.md)) and `.kdl` specs
([KDL.md](./KDL.md)). KDL transpiles one-way into the same spec JSON; pass
`--emit-json` to inspect the resolved output.

Minimal JSON spec:

```json
{
  "version": "1.0",
  "output": "output.mp4",
  "composition": { "width": 1920, "height": 1080, "fps": 30, "duration": 5.0 },
  "assets": {
    "bg": { "type": "image", "path": "input.jpg" }
  },
  "tracks": [
    {
      "id": "background",
      "clips": [
        { "id": "bg_clip", "type": "media", "asset": "bg", "duration": 5.0, "scale_mode": "fill" }
      ]
    }
  ]
}
```

Equivalent KDL spec (`version` defaults to `"1.0"`):

```kdl
composition width=1920 height=1080 fps=30 duration=5.0
output "output.mp4"

image "bg" path="input.jpg"

track "background" {
    media "bg_clip" 5.0 asset="bg" scale_mode="fill"
}
```

## Capabilities

### Multi-track compositing

Z-ordered tracks (`0` is backmost) with sequential clips, 12 blend modes,
anti-aliased `corner_radius` masking, and animated transforms (`position`,
`scale`, `rotation`, `opacity`).

```kdl
track "bg" {
    media "backdrop" 5.0 asset="bg" scale_mode="fill"
}
track "overlay" start=1.0 {
    media "logo" 4.0 asset="logo" scale_mode="fit" blend_mode="screen" {
        transform {
            position 960 540
            scale 0.4
            rotation 12.0
        }
    }
}
```

[SPEC.md §3.5–3.7](./SPEC.md#35-tracks) · [KDL.md](./KDL.md#clips)

### Built-in effects

14 registered effects (`bloom`, `blur`, `brightness`, `contrast`, `crt`,
`depth_blur`, `film_flicker`, `film_grain`, `flow`, `glow`, `grayscale`,
`hue_rotate`, `lut`, `saturation`) plus 16 additional WGSL shaders in
`library/effects/`. Per-clip effects run in isolated clip space before blending.

```kdl
media "clip" 5.0 asset="bg" scale_mode="fill" {
    fx {
        glow intensity=1.2 radius=4.0 threshold=0.4
        crt scanlineIntensity=0.35 barrelDistortion=0.15
    }
}
```

[SPEC.md §5.1](./SPEC.md#51-registered-effects) · [SPEC.md §5.3](./SPEC.md#53-additional-library-effects)

### Custom WGSL shaders

Load `.wgsl` files via `-I`/`--include` or `shader` assets. Shaders are
validated and reflected by name via `naga` (struct fields may appear in any
order) and compiled lazily with per-thread caching.

```kdl
shader "wave" path="shaders/custom_wave.wgsl"

track "main" {
    media "clip" 5.0 asset="bg" {
        fx {
            custom_shader shader="wave" amplitude=0.05 frequency=10.0
        }
    }
}
```

[SPEC.md §7](./SPEC.md#7-custom-shader-contract)

### Color LUTs

1D/3D `.cube` and HALD CLUT assets applied via the `lut` effect with GPU
trilinear interpolation.

```kdl
lut "grade" path="luts/teal_orange.cube"

track "main" {
    media "clip" 5.0 asset="bg" {
        fx {
            lut lut="grade" amount=0.8
        }
    }
}
```

[SPEC.md §3.4](./SPEC.md#34-assets) · [SPEC.md §5.1](./SPEC.md#51-registered-effects)

### Transitions

Built-in `fade`, `wipe`, `flash_burn`, `focus_in`, and `slide_switch`
transitions, or custom WGSL transition shaders, between clips on the same track.

```kdl
track "main" {
    solid "a" 2.0 color="#CC3333"
    solid "b" 2.0 color="#33CC33"
    slide_switch "swap" from="a" to="b" dur=1.0 direction=1.0 gap_size=0.12
}
```

[SPEC.md §5.2](./SPEC.md#52-built-in-transitions) · [KDL.md](./KDL.md#transitions)

### Text & layout

Simple text or `vstack`/`hstack`/`zstack`/`box`/`spacer` layouts with rounded
fills, borders, text drop shadows, variable OpenType font axes (`swash`, bundled
`library/fonts/Inter-VF.ttf`), and staggered `letter`/`word`/`line`
entrance/exit transitions.

```kdl
font "ui" path="fonts/Inter-VF.ttf"

track "titles" {
    text "headline" 4.0 {
        enter "rise" granularity="letter" delay=0.04 dur=0.5 easing="ease_out" {
            from opacity=0.0 { offset 0 32 }
        }
        vstack spacing=12 align="center" {
            text "HELLO" font="ui" size=72 color="#FFFFFF" {
                axes wght=(expr)"300 + 400 * (0.5 + 0.5 * sin(clip_time * 3))"
            }
        }
    }
}
```

[SPEC.md §3.12](./SPEC.md#312-text) · [KDL.md](./KDL.md#text--layout)

### Dynamic values

Numeric properties accept constants, eased keyframes (`linear`, `ease_in`,
`ease_out`, `ease_in_out`, `cubic-bezier(x1, y1, x2, y2)`, or `[x1, y1, x2, y2]`),
or math expressions (`time`, `clip_time`, `clip.duration`, `comp.width`,
`comp.height`, `pi`, and `sin cos tan abs sqrt pow min max clamp`).

```kdl
transform {
    position (expr)"[comp.width * 0.5 + 50 * sin(clip_time * 2), comp.height * 0.5]"
    opacity {
        key 0.0 0.0 ease="ease_out"
        key 1.0 1.0
    }
}
```

[SPEC.md §4](./SPEC.md#4-dynamic-values) · [KDL.md](./KDL.md#dynamic-values)

### Presets

Reusable, parameterized effect chains with `$name` substitution (nested up to
depth 5).

```kdl
preset "dreamy_glow" {
    input "strength" type="float" default=1.0
    glow intensity="$strength" radius=4.0 threshold=0.4
}

track "main" {
    media "clip" 5.0 asset="bg" {
        fx {
            preset preset="dreamy_glow" strength=1.5
        }
    }
}
```

[SPEC.md §3.10](./SPEC.md#310-presets) · [KDL.md](./KDL.md#audio--presets)

### Audio mixing

Parallel `audio_tracks` with per-track/clip `volume`, `fade_in`, `fade_out`,
`loop`, `trim_start`, per-clip offsets, and soft brickwall limiting on multi-clip
mixes via FFmpeg.

```kdl
audio "bgm" path="music.mp3"

audio_track "music" start=0.0 volume=0.8 {
    clip "intro" asset="bgm" dur=5.0 trim_start=2.0 fade_in=0.5 fade_out=0.8 loop=#true
}
```

[SPEC.md §3.11](./SPEC.md#311-audio-tracks) · [KDL.md](./KDL.md#audio--presets)

### Remote I/O & output formats

`http(s)://` asset downloads cached with LRU eviction (`RENDER_CACHE_DIR`,
`RENDER_CACHE_MAX_BYTES`, `RENDER_MAX_DOWNLOAD_BYTES`). Outputs write `.mp4`
(with optional `hw` hardware encoding), alpha-preserving `.mov` (ProRes 4444)
and `.webm` (VP9), animated `.gif`, or `.png`/`.jpg` stills to local disk,
`s3://`, `gs://`, `mux://`, or signed `http(s)://` PUT URLs.

```kdl
image "bg" path="https://example.com/bg.jpg"

output "s3://my-bucket/renders/out.mp4" {
    credentials region="us-east-1"
    encode crf=24 max_bitrate="12M"
}
```

[SPEC.md §3.2](./SPEC.md#32-output) · [SPEC.md §3.4](./SPEC.md#34-assets)

### CLI overrides & debug

Override spec fields from the command line (`--width`, `--height`, `--fps`,
`--duration`, `-o`, `--set key=value`), preview any frame with `--at` and
`--watch`, inspect shaders with `render shaders`, or capture `logs.txt`,
`review.json`, and spot-check PNGs with `--debug <dir>`.

```bash
render timeline.kdl --width 1280 --height 720 --fps 60 -o out/720p.mp4
render timeline.kdl --at 5.0 -o frame.png --watch
render timeline.kdl --set composition.duration=10.0 --debug ./debug
render shaders --json
```

[SPEC.md §2](./SPEC.md#2-command-line-interface) · [SPEC.md §6.2](./SPEC.md#62-debug-run-layout)

## Server Mode

`render serve` exposes the pipeline as an asynchronous HTTP job API backed by a
fixed pool of GPU render worker threads.

```bash
render serve --host 127.0.0.1 --port 8080 --concurrency 1 --queue-capacity 64 --api-key "$RENDER_API_KEY"
```

| Endpoint | Description |
| :--- | :--- |
| `POST /render` | Submit a spec (JSON, or KDL with `Content-Type` containing `kdl`). Optional completion callback via `X-Webhook-Url` header or `?webhook_url=...`. Returns `202` with `Location` header and `{id, status, status_url, events_url}`, or `503` (`Retry-After: 5`) when the queue is full. |
| `GET /render/{id}` | Current job status snapshot (`{id, status, progress?, output?, error?}`). |
| `DELETE /render/{id}` | Cancel a job (`200` with `cancelled` snapshot if still queued, `202` if running, `409` if already finished). |
| `GET /render/{id}/events` | SSE stream (`event: status`) using the same JSON shape; closes after a terminal state or on shutdown. |
| `GET /healthz` | Liveness probe (`{"status":"ok"}`; always unauthenticated). |

Server-mode guardrails:
- When `--api-key` (or `RENDER_API_KEY`) is set, all `/render*` routes require `Authorization: Bearer <key>` (`401 Unauthorized` otherwise).
- SSRF protection rejects private, loopback, link-local/metadata (`169.254.0.0/16`, `fe80::/10`), CGNAT, ULA, and local hostnames in remote asset URLs, signed PUT outputs, and webhooks (including redirect hops); pass `--allow-private-urls` only for local dev/testing.
- Rejects specs with `422 Unprocessable Entity` if `output` is a local path, any local asset resolves outside `library/`, or composition bounds exceed `7680×7680`, `120 fps`, `3600s`, or `180,000` frames.

```bash
# Submit a job
curl -s -X POST localhost:8080/render \
  -H 'Content-Type: application/json' \
  --data @spec.json
# {"id":"...","status":"queued","status_url":"/render/...","events_url":"/render/.../events"}

# Stream progress
curl -N localhost:8080/render/<id>/events
# event: status
# data: {"id":"...","status":"running","progress":{"stage":"rendering","frame":12,"total_frames":150}}
#
# event: status
# data: {"id":"...","status":"done","output":"s3://bucket/out.mp4"}
```

Job lifecycle: `queued` → `running` (`fetching_assets`, `loading_assets`,
`initializing_gpu`, `compiling_shaders`, `rendering`, `uploading`) → `done`,
`failed`, or `cancelled`. When a webhook URL is provided, the server POSTs the
terminal `JobState` JSON asynchronously (with bounded timeouts and retries).
Finished job state is retained for 15 minutes before eviction (connected SSE
streams are unaffected). On `SIGTERM`/`Ctrl-C`, active SSE streams close, new
connections stop, in-flight renders finish, and queued jobs fail cleanly.

## Library Resolution

At runtime, `render` locates `library/` (compositor, effect/transition shaders,
fonts, LUTs) in order:

1. `RENDER_LIBRARY_PATH` environment variable (if set to an existing directory).
2. `./library` in the current working directory (if it contains `compositor.wgsl`).
3. Executable-relative: walking up parent directories from the binary for a
   `library/` directory containing `compositor.wgsl`.

See [SPEC.md §2.5](./SPEC.md#25-library--asset-resolution) for per-asset path
resolution rules.

## Credits & License

Several effect and transition shaders were adapted from or inspired by
[basementstudio/shader-lab](https://github.com/basementstudio/shader-lab).

Licensed under MIT — see [LICENSE](./LICENSE).
