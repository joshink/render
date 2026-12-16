# render

Headless, GPU-accelerated video and image composition engine in Rust.

`render` takes a single declarative JSON or KDL specification — tracks, clips,
effects, transitions, text layouts, and audio — and renders a PNG/JPG still or
an H.264/AAC MP4 using WebGPU (`wgpu`) compute shaders.

> Experimental / educational codebase; not hardened for untrusted multi-tenant
> workloads or arbitrary untrusted WGSL shaders.

## Contents

- [Quick Start](#quick-start)
- [Input Formats](#input-formats)
- [Capabilities](#capabilities)
- [Server Mode](#server-mode)
- [Library Resolution](#library-resolution)
- [Credits & License](#credits--license)

## Quick Start

### Prerequisites

- Rust toolchain (`rustc` / `cargo`, ≥ 1.87)
- GPU backend: Metal (macOS), Vulkan (Linux/Windows), or DX12 (Windows)
- `ffmpeg` on `PATH` (only required for `.mp4` output)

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

| Area | Details | Reference |
| :--- | :--- | :--- |
| **Multi-track compositing** | Z-ordered tracks (`0` = back), sequential clips per track, 12 blend modes, animated transforms (`position`, `scale`, `rotation`, `opacity`). | [SPEC.md §3.5–3.7](./SPEC.md#35-tracks) |
| **Built-in effects** | 14 registered effects (`bloom`, `blur`, `brightness`, `contrast`, `crt`, `depth_blur`, `film_flicker`, `film_grain`, `flow`, `glow`, `grayscale`, `hue_rotate`, `lut`, `saturation`) plus 16 additional WGSL shaders in `library/effects/`. Per-clip effects run in isolated clip space before blending. | [SPEC.md §5.1](./SPEC.md#51-registered-effects) |
| **Custom WGSL shaders** | Load `.wgsl` files via `-I`/`--include` or `shader` assets. Shaders are validated and reflected by name via `naga` (fields may appear in any order) and compiled lazily with per-thread caching. | [SPEC.md §7](./SPEC.md#7-custom-shader-contract) |
| **Color LUTs** | 1D/3D `.cube` and HALD CLUT assets applied via the `lut` effect with GPU trilinear interpolation. | [SPEC.md §3.4](./SPEC.md#34-assets) |
| **Transitions** | `fade`, `wipe`, `flash_burn`, `focus_in`, `slide_switch`, or custom WGSL shaders between adjacent clips on a track. | [SPEC.md §5.2](./SPEC.md#52-built-in-transitions) |
| **Text & layout** | Simple text or `vstack`/`hstack`/`zstack`/`spacer` layouts, variable OpenType font axes (`swash`, bundled `library/fonts/Inter-VF.ttf`), and staggered `letter`/`word`/`line` entrance/exit transitions. | [SPEC.md §3.12](./SPEC.md#312-text) |
| **Dynamic values** | Every numeric property accepts constants, eased keyframes (`linear`, `ease_in`, `ease_out`, `ease_in_out`, or `[x1, y1, x2, y2]` cubic-bezier), or math expressions (`time`, `clip_time`, `clip.duration`, `comp.width`, `comp.height`, `pi`, math functions). | [SPEC.md §4](./SPEC.md#4-dynamic-values) |
| **Presets** | Reusable, parameterized effect chains with `$name` substitution (nested up to depth 5). | [SPEC.md §3.10](./SPEC.md#310-presets) |
| **Audio mixing** | Parallel `audio_tracks` with `trim_start` and per-clip offsets, muxed via FFmpeg at unity gain. | [SPEC.md §3.11](./SPEC.md#311-audio-tracks) |
| **Remote I/O** | `http(s)://` asset downloads cached with LRU eviction (`RENDER_CACHE_DIR`, `RENDER_CACHE_MAX_BYTES`, `RENDER_MAX_DOWNLOAD_BYTES`). Outputs to local disk, `s3://`, `gs://`, `mux://`, or signed `http(s)://` PUT URLs. | [SPEC.md §3.2](./SPEC.md#32-output) |
| **CLI overrides & debug** | `--width`, `--height`, `--fps`, `--duration`, `-o`, `--set key=value`, `--emit-json`, and `--debug <dir>` (writes `logs.txt`, `review.json`, and spot-check PNGs). | [SPEC.md §2](./SPEC.md#2-command-line-interface) |

```bash
# CLI overrides
render spec.json --width 1280 --height 720 --fps 60 -o out/720p.mp4
render spec.json --set composition.duration=10.0

# Debug run (spot-check frames + logs.txt + review.json)
render spec.json --debug ./debug
```

## Server Mode

`render serve` exposes the pipeline as an asynchronous HTTP job API backed by a
fixed pool of GPU render worker threads.

```bash
render serve --host 127.0.0.1 --port 8080 --concurrency 1 --queue-capacity 64
```

| Endpoint | Description |
| :--- | :--- |
| `POST /render` | Submit a spec (JSON, or KDL with `Content-Type` containing `kdl`). Returns `202` with `Location` header and `{id, status, status_url, events_url}`, or `503` (`Retry-After: 5`) when the queue is full. |
| `GET /render/{id}` | Current job status snapshot (`{id, status, progress?, output?, error?}`). |
| `GET /render/{id}/events` | SSE stream (`event: status`) using the same JSON shape; closes after a terminal state or on shutdown. |
| `GET /healthz` | Liveness probe (`{"status":"ok"}`). |

Server-mode guardrails reject specs with `422 Unprocessable Entity` if:
- `output` is a local path (must be `s3://`, `gs://`, `mux://`, or `http(s)://` PUT),
- any local asset resolves outside the bundled `library/` directory (remote `http(s)://` URLs are allowed), or
- composition bounds exceed `7680×7680`, `120 fps`, `3600s`, or `180,000` frames.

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
`initializing_gpu`, `compiling_shaders`, `rendering`, `uploading`) → `done` or
`failed`. Finished job state is retained for 15 minutes before eviction (connected
SSE streams are unaffected). On `SIGTERM`/`Ctrl-C`, active SSE streams close,
new connections stop, in-flight renders finish, and queued jobs fail cleanly.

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
