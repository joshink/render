# Render Specification

Normative reference for the `render` CLI, JSON schema, dynamic value system,
built-in shader catalogs, and custom WGSL contract.

Unless noted otherwise, numeric fields accept any [Dynamic Value](#4-dynamic-values)
(constant, keyframe array, or expression object).

---

## 1. Overview

`render` reads one declarative specification (`.json` or `.kdl`), resolves its
assets, evaluates tracks and shaders on the GPU via `wgpu`, and writes a still
image (`.png`/`.jpg`), H.264/AAC `.mp4`, ProRes 4444 `.mov`, VP9 `.webm`, or
animated `.gif`.

```text
spec.json | spec.kdl ─┐
                      ├─▶ render (wgpu) ─▶ .png / .jpg / .mp4 / .mov / .webm / .gif ─▶ local | s3:// | gs:// | mux:// | http(s):// PUT
assets ───────────────┘
```

---

## 2. Command-Line Interface

### 2.1 Synopsis

```bash
render [OPTIONS] <SPEC_PATH>
render serve [OPTIONS]
render shaders [--json] [-I PATH]...
```

### 2.2 Options

One-shot mode (requires `<SPEC_PATH>` or `-i/--input`):

| Flag | Argument | Default | Description |
| :--- | :--- | :--- | :--- |
| `<SPEC_PATH>` | path | — | Positional path to a `.json` or `.kdl` spec. |
| `-i`, `--input` | path | — | Spec path (takes precedence over positional arg). |
| `-o`, `--output` | string | — | Overrides `output` (or `output.path` when `output` is an object). |
| `--width` | int | — | Overrides `composition.width`. |
| `--height` | int | — | Overrides `composition.height`. |
| `--fps` | int | — | Overrides `composition.fps`. |
| `--duration` | float | — | Overrides `composition.duration`. |
| `--set` | `key=value` | — | Overrides an arbitrary dotted JSON path. Repeatable. |
| `--emit-json` | flag | false | Prints resolved spec JSON to `stdout` and exits without rendering. |
| `--at` | float | `0.0` | Timestamp in seconds for still-image outputs. |
| `--watch` | flag | false | Watches the spec and referenced local files, re-rendering on save. |
| `--debug` | dir | — | Writes a numbered debug run folder under `dir` (§6.2). |
| `-I`, `--include` | path | — | Extra directory or `.wgsl` file for custom shaders. Repeatable. Global. |
| `--aws-key`, `--aws-secret` | string | — | S3 credential overrides. Global. |
| `--gcs-key`, `--gcs-secret` | string | — | GCS HMAC credential overrides. Global. |
| `--mux-token-id`, `--mux-token-secret` | string | — | Mux API credential overrides. Global. |

`render serve` options (also accepts the global flags above):

| Flag | Argument | Default | Description |
| :--- | :--- | :--- | :--- |
| `--host` | string | `127.0.0.1` | Bind address. |
| `--port` | u16 | `8080` | Listen port. |
| `--concurrency` | usize | `1` | Render worker thread count. |
| `--queue-capacity` | usize | `64` | Max queued jobs before returning `503`. |
| `--api-key` | string | `$RENDER_API_KEY` | Require `Authorization: Bearer <key>` on `/render*` routes (`/healthz` stays open). |
| `--allow-private-urls` | flag | `false` | Opt out of SSRF blocking for private/loopback/link-local IP URLs (dev/test only). |

### 2.3 Overrides

Overrides apply to the parsed JSON before deserialization and validation.
`--set key=value` splits on the first `=`, walks/creates intermediate objects
along `.`-separated keys, and coerces values in order: integer → float →
boolean → `null` → string. Values wrapped in `"..."` or `'...'` stay strings.

### 2.4 Exit Codes & Logging

- `0`: render and any remote upload succeeded.
- `1`: any failure (bad arguments, spec parse/validation error, missing asset/font/LUT/shader, WGSL error, GPU error, FFmpeg failure, or upload failure).

Diagnostic logs write to `stderr` (and to `logs.txt` under `--debug`), keeping
`stdout` clean for `--emit-json` and `mux://` asset IDs. Log filtering follows
`RUST_LOG` (default `info`, with `wgpu`, `wgpu_core`, `wgpu_hal`, `naga`,
`ureq`, and `rustls` dampened to `warn` unless raised explicitly).

### 2.5 Library & Asset Resolution

`library/` is resolved in order:

1. `RENDER_LIBRARY_PATH` (if set to an existing directory).
2. `./library` (if it contains `compositor.wgsl`).
3. Executable-relative: walking parent directories from the binary for
   `library/compositor.wgsl`.

Local asset paths are checked as-is, then under `library/`, then with a leading
`library/` or `fonts/` prefix stripped against `library/` or `library/fonts/`.

### 2.6 Server HTTP API (`render serve`)

| Endpoint | Behavior |
| :--- | :--- |
| `POST /render` | Accepts JSON (or KDL when `Content-Type` contains `kdl`). Optional completion callback via `X-Webhook-Url` header or `?webhook_url=...`. Returns `202` with `Location` and `{id, status, status_url, events_url}`, `422` on guardrail violation, or `503` (`Retry-After: 5`) when the queue is full. |
| `GET /render/{id}` | Returns the current `JobState` snapshot (`{id, status, progress?, output?, error?}`), or `404`. |
| `DELETE /render/{id}` | Cancels a job (`200` with `cancelled` state if queued, `202` if running, `409` if already terminal, `404` if unknown). |
| `GET /render/{id}/events` | SSE stream (`event: status`) emitting `JobState` updates until terminal (`done`, `failed`, `cancelled`) or shutdown. |
| `GET /healthz` | Liveness probe (`{"status":"ok"}`); always unauthenticated. |

When `--api-key` (or `RENDER_API_KEY`) is set, `/render*` routes require
`Authorization: Bearer <key>` (`401 Unauthorized` otherwise). Unless
`--allow-private-urls` is passed, remote asset URLs, signed PUT outputs, and
webhooks are SSRF-checked at validation and TCP connect time (blocking private,
loopback, link-local/metadata, CGNAT, ULA, and local hosts, plus unsafe
redirects). Terminal webhooks are delivered asynchronously by a bounded worker
pool with retries on 5xx/transport errors.

---

## 3. Render Specification (JSON)

### 3.1 Root Object

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `version` | string | yes | Schema version (`"1.0"`). |
| `output` | string \| [Output](#32-output) | yes | Destination path/URI, plus optional credentials and encode settings. |
| `composition` | [Composition](#33-composition) | yes | Canvas size, frame rate, and duration. |
| `assets` | map<string, [Asset](#34-assets)> | yes | Named external inputs keyed by id. |
| `tracks` | [Track](#35-tracks)[] | yes | Z-ordered visual layers (`0` = backmost). |
| `presets` | [Preset](#310-presets)[] | no | Reusable compound effects. |
| `audio_tracks` | [AudioTrack](#311-audio-tracks)[] | no | Parallel audio tracks. |

### 3.2 Output

String path/URI, or object:

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `path` | string | yes | Destination path or URI. Must be non-empty. |
| `credentials` | object | no | `{ "key", "secret", "region" }` (all optional). |
| `encode` | [Encode](#encode-settings) | no | Video encode settings (`.mp4`, `mux://`, and `.webm` CRF/bitrate). |

Schemes and credential lookup order (spec `credentials` → CLI flags → env vars):

| Scheme | Behavior & Env Fallback |
| :--- | :--- |
| *(none)* | Local filesystem path. Rejected (`422`) in `render serve`. |
| `s3://bucket/key` | S3 streaming PUT. Env: `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_REGION` / `AWS_DEFAULT_REGION` (default `us-east-1`). |
| `gs://bucket/key` | GCS S3-interop PUT. Env: `GCS_*` → `GCP_*` → `AWS_*` (region default `auto`). |
| `http://`, `https://` | Signed-URL HTTP `PUT`. |
| `mux://...` | Mux Direct Upload API. `key` = token ID, `secret` = token secret; env: `MUX_TOKEN_ID`, `MUX_TOKEN_SECRET`. Always encodes video; returns Mux asset ID (or `upload:<id>` if still pending) on `stdout` / job `output`. |

Format is chosen from `path` (ignoring query strings):

- `.mp4` or `mux://` — H.264 (`libx264`, or hardware encoder when `encode.hw: true`), `yuv420p`, `-movflags +faststart`, AAC audio (opaque; alpha flattened onto black).
- `.mov` — Apple ProRes 4444 (`prores_ks -profile:v 4 -pix_fmt yuva444p10le`), `+faststart`, AAC audio, preserves straight alpha for NLE overlays.
- `.webm` — VP9 (`libvpx-vp9 -pix_fmt yuva420p`), Opus audio, preserves straight alpha for web overlays.
- `.gif` — animated GIF with transparent palette (`palettegen`/`paletteuse`), loops forever (audio ignored).
- Any other extension (`.png`, `.jpg`, …) — single still frame at `--at` (default `t = 0`).

#### Encode Settings

All fields are optional (defaults: x264 CRF 23, preset `medium`, uncapped):

| Field | Type | Validation | Description |
| :--- | :--- | :--- | :--- |
| `crf` | int | `0..=51` | Constant Rate Factor (lower = higher quality / larger file; also applies to `.webm` VP9 and maps to `-q:v` / `-cq` when `hw: true`). |
| `preset` | string | x264 preset name | `ultrafast`, `superfast`, `veryfast`, `faster`, `fast`, `medium`, `slow`, `slower`, `veryslow`, `placebo` (software `.mp4` only). |
| `max_bitrate` | string | positive number + optional `k`/`M` | Peak bitrate cap (`-maxrate` with 2× `-bufsize`), e.g. `"12M"`, `"8000k"`. |
| `hw` | bool | `true` / `false` | Opt in to platform hardware H.264 encoding (`h264_videotoolbox` on macOS, `h264_nvenc` on Linux/Windows) for `.mp4`. |

Per-frame noise effects (`film_grain`, animated dithering) defeat H.264
inter-frame compression and can produce very large files; cap them with `crf`
and/or `max_bitrate`. The engine logs final file size and bitrate after
encoding and warns when bitrate is unusually high for the resolution and fps.

### 3.3 Composition

| Field | Type | Constraints | Description |
| :--- | :--- | :--- | :--- |
| `width` | int | `> 0` (serve: `<= 7680`) | Canvas width in pixels. |
| `height` | int | `> 0` (serve: `<= 7680`) | Canvas height in pixels. |
| `fps` | int | `> 0` (serve: `<= 120`) | Frames per second. |
| `duration` | float | finite, `>= 0` (serve: `<= 3600`, frames `<= 180000`) | Composition length in seconds. |

### 3.4 Assets

Discriminated by `type`:

| `type` | Fields | Notes |
| :--- | :--- | :--- |
| `image` | `path` | Still image. |
| `video` | `path` | Decoded frame-by-frame via `ffmpeg`/`ffprobe` (respecting `trim_start` and display-matrix rotation); audio is usable via `audio_tracks`. |
| `audio` | `path` | Audio source for `audio_tracks`. |
| `shader` | `path` | `.wgsl` file compiled as an effect or transition shader keyed by asset id. |
| `lut` | `path` | `.cube` (1D or 3D) or HALD CLUT image for the `lut` effect. |
| `font` | `path` | `.ttf` / `.otf` file. |

Any `http://` or `https://` `path` is downloaded and cached locally before
rendering:
- Cache dir: `RENDER_CACHE_DIR` → `$XDG_CACHE_HOME/render` → `$HOME/.cache/render` → `<tmp>/render-cache`.
- Total cache cap (LRU eviction): `RENDER_CACHE_MAX_BYTES` (default 10 GiB).
- Single-download cap: `RENDER_MAX_DOWNLOAD_BYTES` (default 512 MiB).

### 3.5 Tracks

| Field | Type | Required | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `id` | string | yes | — | Track id. |
| `start` | float | no | `0.0` | Start offset in seconds. |
| `clips` | [Clip](#36-clips)[] | yes | — | Sequential, non-overlapping clips. |
| `transitions` | [Transition](#39-transitions)[] | no | `[]` | Transitions between clips on this track. |

Clip start time is `track.start + Σ(previous durations) + Σ(offsets)`. Place
overlapping layers on higher-indexed tracks.

### 3.6 Clips

| Field | Type | Required | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `id` | string | yes | — | Unique clip id within its track. |
| `type` | enum | yes | — | `media`, `solid`, `text`, or `effect`. |
| `duration` | float | yes | — | Duration in seconds (finite, `> 0`). |
| `offset` | float | no | `0.0` | Gap before clip start in seconds (`>= 0`). |
| `trim_start` | float | no | `0.0` | Source in-point in seconds (`>= 0`). |
| `asset` | string | for `media` | — | Asset id (`image` or `video`). |
| `scale_mode` | enum | no | `"fit"` | `fit`, `fill`, `natural`, or `stretch` (§3.7). |
| `solid_params` | object | for `solid` | — | `{ "color": [r, g, b, a] }` (`0.0–1.0`). |
| `text_params` | [TextParams](#312-text) | for `text` | — | Text content or layout tree. |
| `transform` | [Transform](#313-transform) | no | — | Position, scale, rotation, opacity. |
| `effects` | [Effect](#38-effects)[] | no | `[]` | Post-processing chain applied in clip space. |
| `blend_mode` | enum | no | `"normal"` | Compositing blend mode (§3.7). |
| `corner_radius` | Dynamic | no | `0.0` | Anti-aliased rounded-corner radius in output pixels. |
| `shader` | string | no | — | Shader id for `effect` clips. |
| `preset` | string | no | — | Preset name for `effect` clips. |
| `params` | map | no | — | Parameters for an `effect` clip's `shader` / `preset`. |

### 3.7 Enumerations

- **`scale_mode`**: `fit` (uniform fit / letterbox), `fill` (uniform cover / crop), `natural` (1:1 pixels, centered), `stretch` (non-uniform fill).
- **`blend_mode`**: `normal`, `multiply`, `screen`, `overlay`, `darken`, `lighten`, `color_dodge`, `color_burn`, `hard_light`, `soft_light`, `difference`, `exclusion`.

### 3.8 Effects

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `type` | string | yes | Registered effect id (§5.1), library/custom shader id (§5.3), or `"preset"`. |
| `shader` | string | no | Explicit shader id overriding `type`. |
| `preset` | string | no | Preset name when invoking a preset. |
| `params` | map<string, Dynamic> | no | Effect parameters. |

Effects on `media`, `solid`, and `text` clips run in isolated clip space before
blending onto lower tracks. `effect` clips act as adjustment layers over the
accumulated canvas.

### 3.9 Transitions

| Field | Type | Required | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `id` | string | yes | — | Transition id. |
| `type` | string | yes | — | Transition shader id (§5.2), or `"custom_shader"` with `shader`. |
| `shader` | string | no | — | Explicit shader id overriding `type`. |
| `from` | string | yes | — | Outgoing clip id on the same track. |
| `to` | string | yes | — | Incoming clip id on the same track. |
| `duration` | float | yes | — | Overlap length in seconds (`> 0`). |
| `start` | float | no | `to.start - duration / 2` | Absolute timeline start in seconds. |
| `params` | map<string, Dynamic> | no | — | Shader uniforms. |

### 3.10 Presets

| Field | Type | Required | Description |
| :--- | :--- | :--- | :--- |
| `name` | string | yes | Preset identifier. |
| `inputs` | object[] | yes | `{ "name", "type", "defaultValue" }` (`type`: `"float"`, `"vec2"`, or passthrough). |
| `filters` | [Effect](#38-effects)[] | yes | Effects to expand. `$name` (identifier-bounded) substitutes an input value. |

Presets may nest up to depth 5; cycles and deeper nesting fail validation.

### 3.11 Audio Tracks

| Field | Type | Required | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `id` | string | yes | — | Audio track id. |
| `start` | float | no | `0.0` | Track start offset in seconds. |
| `volume` | float | no | `1.0` | Track-wide linear gain multiplier (`>= 0.0`). |
| `clips` | object[] | yes | — | `{ id, asset, duration, offset?, trim_start?, volume?, fade_in?, fade_out?, loop? }`; `asset` must be `audio` or `video`. |

Per-clip audio controls: `volume` (default `1.0`, multiplied by `track.volume`),
`fade_in` / `fade_out` (seconds, default `0.0`), and `loop` (bool, default
`false`, loops source audio to fill `duration`). Multi-clip mixes preserve
explicit levels (`normalize=0`) and apply a soft brickwall limiter
(`alimiter=limit=0.98`) to prevent digital clipping.

### 3.12 Text

`text_params` operates in **simple mode** (default) or **layout mode**
(`kind: "layout"` with `body` set to a `LayoutNode` tree). Both accept optional
`entrance` and `exit` transitions.

Simple mode fields: `text` (string), `font` (font asset id), `font_size`
(Dynamic, default `16`), `color` (`[r, g, b, a]`, default white), `shadow_color`
(Dynamic `[r, g, b, a]`), `shadow_offset` (Dynamic `[dx, dy]`, default `[0, 4]`),
`axes` (map of 4-char OpenType variation tags like `"wght"` to Dynamic values).

#### 3.12a Layout Nodes

| Field | Type | Description |
| :--- | :--- | :--- |
| `type` (alias `kind`) | string | `vstack`, `hstack`, `zstack`, `box` (alias `rect`), `spacer`, or `text`. |
| `children` | LayoutNode[] | Child nodes for stacks and `box`/`rect`. |
| `spacing` | Dynamic | Gap between children (stacks). |
| `alignment` | string | `left`, `center`, `right`, `top`, `bottom`, `top_left`, `top_right`, `bottom_left`, `bottom_right` (case-insensitive; hyphen or underscore). |
| `padding` | Dynamic | `[top, right, bottom, left]`, `[v, h]`, or scalar. |
| `size` | Dynamic | Fixed extent for `spacer` (omit for flexible spacer). |
| `width` / `height` | Dynamic | Optional explicit dimensions for `box`/`rect`. |
| `background` | Dynamic | `[r, g, b, a]` background fill (any layout node). |
| `corner_radius` | Dynamic | Anti-aliased corner radius in pixels (any layout node). |
| `border_width` / `border_color` | Dynamic | Optional inner border thickness (px) and `[r, g, b, a]` color. |
| `text` | Dynamic | String content for `text` node. |
| `font` | string | Font asset id. |
| `font_size` | Dynamic | Type size in pixels. |
| `color` | Dynamic | `[r, g, b, a]` in `0.0–1.0`. |
| `shadow_color` | Dynamic | Optional `[r, g, b, a]` drop shadow rendered behind glyphs. |
| `shadow_offset` | Dynamic | `[dx, dy]` drop-shadow pixel offset (default `[0, 4]`). |
| `axes` | map<string, Dynamic> | OpenType variation axes. |

#### 3.12b Text Transitions

| Field | Type | Required | Default | Description |
| :--- | :--- | :--- | :--- | :--- |
| `type` | string | yes | — | Transition label. |
| `granularity` | string | no | `"letter"` | `letter` / `character`, `word`, or `line`. |
| `delay` | float | no | `0.0` | Per-unit stagger in seconds. |
| `duration` | float | yes | — | Per-unit animation duration in seconds. |
| `easing` | string \| `[f32; 4]` | no | `"linear"` | Named easing or cubic-bezier control points (§4.2). |
| `start_transform` | object | no | — | `{ position_offset?: [dx, dy], scale?: f32 \| [sx, sy], rotation?: f32, opacity?: f32 }`. |

Entrance and exit combine independently across the clip timeline: progress `0`
sits at `start_transform`, progress `1` sits at natural layout.

### 3.13 Transform

All fields are dynamic:

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `position` | vec2 | `[width/2, height/2]` | Center position in pixels. |
| `scale` | vec2 \| float | `1.0` | `[sx, sy]` or uniform multiplier. |
| `rotation` | float | `0.0` | Degrees. |
| `opacity` | float | `1.0` | `0.0–1.0`. |

---

## 4. Dynamic Values

### 4.1 Forms

1. **Constant**: `1.2`, `[400.0, 400.0]`, `[1.0, 1.0, 1.0, 1.0]` (vector fields also accept per-element dynamic values or a scalar broadcast).
2. **Keyframe array** (sorted by `time`, relative to clip start; clamps before first / after last):
   ```json
   [
     { "time": 0.0, "value": 0.0, "easing": "ease_out" },
     { "time": 1.5, "value": 1.0 }
   ]
   ```
   `easing` applies to the segment starting at that keyframe.
3. **Expression**: `{ "expression": "comp.width * 0.5 + 50.0 * sin(clip_time * 2.0)" }`. Vector expressions use bracketed comma-separated components: `"[exprX, exprY]"`.

### 4.2 Easing

Accepts a named curve, a CSS `"cubic-bezier(x1, y1, x2, y2)"` string, or a
numeric array `[x1, y1, x2, y2]` (endpoints `(0,0)` and `(1,1)`):

| Name | Curve |
| :--- | :--- |
| `linear` | `t` (fallback for unknown names) |
| `ease_in` / `ease-in` | `t²` |
| `ease_out` / `ease-out` | `t·(2 − t)` |
| `ease_in_out` / `ease-in-out` | `t²·(3 − 2t)` |

### 4.3 Expression DSL

Evaluated via `evalexpr`.

- **Operators**: `+`, `-`, `*`, `/`, `%`, comparison and boolean operators (use `pow(x, y)` for exponentiation).
- **Constant**: `pi`.
- **Functions**: `sin(x)`, `cos(x)`, `tan(x)`, `abs(x)`, `sqrt(x)`, `pow(x, y)`, `min(x, y)`, `max(x, y)`, `clamp(x, lo, hi)`.
- **Variables**:

| Variable | Alias | Meaning |
| :--- | :--- | :--- |
| `time` | — | Absolute timeline time (seconds). |
| `clip_time` | `clip.time` | Clip-relative time (seconds). |
| `clip_duration` | `clip.duration` | Enclosing clip duration (seconds). |
| `comp_width` | `comp.width` | Canvas width (pixels). |
| `comp_height` | `comp.height` | Canvas height (pixels). |

Parse/evaluation errors log a warning once per unique expression and fall back
to the property's default.

---

## 5. Built-in Catalogs

### 5.1 Registered Effects

Ship in `library/effects/` with `EFFECTS_METADATA` defaults:

| `type` | Parameters (default) | Description |
| :--- | :--- | :--- |
| `bloom` | `bloomIntensity` (0.0), `bloomKnee` (0.5), `bloomRadius` (0.0), `bloomThreshold` (0.7), `highlightDrive` (1.0) | Soft-knee thresholded bloom. |
| `blur` | `radius` (0.0) | Gaussian blur. |
| `brightness` | `factor` (1.0) | Exposure multiplier. |
| `contrast` | `factor` (1.0) | Contrast multiplier. |
| `crt` | `barrelDistortion` (0.0), `brightness` (1.0), `cellSize` (3.0), `chromaticAberration` (0.0), `crtMode` (0.0), `flickerIntensity` (0.0), `maskIntensity` (0.0), `scanlineIntensity` (0.0), `signalArtifacts` (0.0), `vignetteIntensity` (0.0) | CRT phosphor mask, scanlines, and barrel distortion. |
| `depth_blur` | `far_blur` (0.0), `focus_radius` (0.2), `focus_x` (0.5), `focus_y` (0.5), `near_blur` (0.0), `depth_map` (asset id) | Depth-of-field blur driven by optional `depth_map` image asset. |
| `film_flicker` | `amount` (0.0), `speed` (1.0) | Brightness flicker. |
| `film_grain` | `amount` (0.0), `size` (1.0), `speed` (1.0) | Animated film grain. |
| `flow` | `amount` (0.0), `decay` (0.95), `speed` (1.0) | Feedback-buffer flow displacement. |
| `glow` | `intensity` (0.0), `radius` (0.0), `threshold` (0.5) | Thresholded glow. |
| `grayscale` | `enabled` (1.0) | Luminance conversion (`> 0.5` enables). |
| `hue_rotate` | `angle` (0.0) | Hue rotation in degrees. |
| `lut` | `amount` (1.0), `lut` (asset id) | 1D/3D `.cube` or HALD color look-up table. |
| `saturation` | `factor` (1.0) | Saturation multiplier. |

### 5.2 Built-in Transitions

Ship in `library/transitions/`:

| `type` | Parameters (default) | Description |
| :--- | :--- | :--- |
| `fade` | — | Linear cross-fade. |
| `flash_burn` | `burn_intensity` (1.0), `flash_intensity` (0.8) | Exposure flash with film burn-in. |
| `focus_in` | `max_blur` (20.0) | Defocus/refocus with breathing zoom. |
| `slide_switch` | `direction` (0.0), `flicker_intensity` (0.15), `gap_size` (0.1) | 35 mm slide projector swap (`direction`: `0.0` horizontal, `1.0` vertical). |
| `wipe` | `direction` (0.0) | Directional wipe (`0.0` horizontal, `1.0` vertical). |

### 5.3 Additional Library Effects

Ship in `library/effects/` without metadata headers (omitted parameters default
to `0.0`):

| `type` | Reflected `f32` Parameters |
| :--- | :--- |
| `chromatic_aberration` | `angle`, `centerX`, `centerY`, `direction`, `intensity` |
| `circuit_bent` | `colorMode`, `invert`, `lineAngle`, `linePitch`, `lineThickness`, `monoColorR/G/B`, `noiseAmount`, `noiseMode`, `presenceSoftness`, `presenceThreshold`, `scrollSpeed`, `signalBlackPoint`, `signalGamma`, `signalWhitePoint` |
| `directional_blur` | `angle`, `strength` |
| `displacement_map` | `scale`, `speed`, `strength` |
| `dithering` | `algorithm`, `animate`, `chromaticSplit`, `colorMode`, `dotScale`, `highlightColorR/G/B`, `monoColorR/G/B`, `pixelSize`, `shadowColorR/G/B`, `speed`, `spread` |
| `edge_detect` | `bgColorR/G/B`, `colorMode`, `invert`, `lineColorR/G/B`, `strength`, `threshold` |
| `fluted_glass` | `amplitude`, `angle`, `frequency`, `irregularity`, `preset`, `warp` |
| `halftone` | `angle`, `colorMode`, `dotSize` |
| `ink` | `intensity`, `threshold` |
| `magnify_lens` | `centerX`, `centerY`, `magnification`, `radius`, `refraction` |
| `pixelation` | `aspectRatio`, `cellSize` |
| `posterize` | `gamma`, `levels`, `mode` |
| `slice` | `count`, `direction`, `offset` |
| `smear` | `angle`, `strength` |
| `threshold` | `invert`, `threshold` |
| `voxel` | `aspectRatio`, `voxelSize` |

---

## 6. Output & Debug Layout

### 6.1 Formats

- **Still** (`.png`, `.jpg`, …): frame at `t = 0` written with straight alpha.
- **Video** (`.mp4` / `mux://`): straight-alpha pixels are premultiplied onto
  black and piped to FFmpeg (`yuv420p` H.264 + AAC). Remote destinations render
  to a temporary file before upload.

### 6.2 Debug Run Layout

`--debug <dir>` creates `<specname>_render_NNNN/`:

```text
<specname>_render_0001/
├── logs.txt        # execution log (mirrored to stderr)
├── review.json     # [{ frame, timestamp, file, explanation }, ...]
└── frames/
    ├── frame_0000.png
    └── ...         # spot-checks at clip boundaries, transitions, and effects
```

---

## 7. Custom-Shader Contract

Entry point: `@compute @workgroup_size(16, 16) fn main(...)`.

### Bindings

- **Effects**:
  - `@group(0) @binding(0)`: `texture_2d<f32>` (input)
  - `@group(0) @binding(1)`: `texture_storage_2d<rgba8unorm, write>` (output)
  - `@group(0) @binding(2)`: `var<uniform>` `EngineParams { time: f32, clip_time: f32, progress: f32, width: u32, height: u32 }`
  - `@group(0) @binding(3)`: `var<uniform>` custom params struct (optional)
  - `@group(0) @binding(4)`: `texture_2d<f32>` (depth map; fallback 1×1 transparent)
  - `@group(0) @binding(5)`: `texture_2d<f32>` (feedback in)
  - `@group(0) @binding(6)`: `texture_storage_2d<rgba8unorm, write>` (feedback out)
  - `@group(0) @binding(7)`: `texture_2d<f32>` (LUT strip atlas; fallback 1×1 transparent)
- **Transitions**:
  - `@group(0) @binding(0)`: `texture_2d<f32>` (`from` clip)
  - `@group(0) @binding(1)`: `texture_2d<f32>` (`to` clip)
  - `@group(0) @binding(2)`: `texture_storage_2d<rgba8unorm, write>` (output)
  - `@group(0) @binding(3)`: `var<uniform>` `TransitionEngineParams { progress: f32, duration: f32, width: u32, height: u32 }`
  - `@group(0) @binding(4)`: `var<uniform>` custom params struct (optional)

### Validation & Uniform Reflection

Every shader is parsed and validated with `naga` before GPU pipeline creation;
syntax/validation errors return a clean shader error rather than panicking.

1. **Name-matched packing**: members of the custom uniform struct (`@binding(3)`
   for effects, `@binding(4)` for transitions) are matched by name and written
   at their `naga`-reflected byte offsets. Declaration order does not matter, and
   omitted keys receive their metadata default or `0.0`.
2. **Supported field types**: `f32`, `i32`, `u32`, `vec2<f32>`, `vec3<f32>`,
   `vec4<f32>` (each supports literals, keyframes, and expressions). Fields
   starting with `_` or containing `padding` are zero-filled automatically.
3. **Buffer size**: 16-byte-aligned, minimum 16 bytes, maximum 1024 bytes.

---

## 8. Reference Example

```json
{
  "version": "1.0",
  "output": {
    "path": "outputs/voyage.mp4",
    "encode": { "crf": 24, "max_bitrate": "12M" }
  },
  "composition": { "width": 1920, "height": 1080, "fps": 30, "duration": 15.0 },
  "assets": {
    "ocean_bg":       { "type": "image", "path": "assets/ocean.jpg" },
    "watermark_logo": { "type": "image", "path": "assets/logo.png" },
    "title_font":     { "type": "font",  "path": "fonts/Inter-VF.ttf" }
  },
  "presets": [
    {
      "name": "Dreamy Glow",
      "inputs": [
        { "name": "glow_intensity", "type": "float", "defaultValue": 1.0 }
      ],
      "filters": [
        { "type": "glow", "params": { "intensity": "$glow_intensity", "radius": 4.0, "threshold": 0.4 } }
      ]
    }
  ],
  "tracks": [
    {
      "id": "background",
      "clips": [
        {
          "id": "bg",
          "type": "media",
          "asset": "ocean_bg",
          "duration": 15.0,
          "scale_mode": "fill",
          "effects": [ { "type": "preset", "preset": "Dreamy Glow" } ]
        }
      ]
    },
    {
      "id": "overlay",
      "start": 2.0,
      "clips": [
        {
          "id": "watermark",
          "type": "media",
          "asset": "watermark_logo",
          "duration": 10.0,
          "scale_mode": "fit",
          "blend_mode": "screen",
          "transform": {
            "position": { "expression": "[comp.width * 0.85, comp.height * 0.15]" },
            "scale": 0.15,
            "opacity": [
              { "time": 0.0, "value": 0.0, "easing": "ease_out" },
              { "time": 1.0, "value": 0.8 },
              { "time": 9.0, "value": 0.8, "easing": "ease_in" },
              { "time": 10.0, "value": 0.0 }
            ]
          }
        }
      ]
    },
    {
      "id": "title",
      "start": 3.0,
      "clips": [
        {
          "id": "title_text",
          "type": "text",
          "duration": 5.0,
          "text_params": {
            "kind": "layout",
            "body": {
              "type": "vstack",
              "spacing": 10.0,
              "children": [
                {
                  "type": "text",
                  "text": "Ocean Voyage",
                  "font": "title_font",
                  "font_size": 48.0,
                  "color": [1.0, 1.0, 1.0, 1.0],
                  "axes": { "wght": { "expression": "300.0 + 400.0 * (0.5 + 0.5 * sin(clip_time * 2.0))" } }
                }
              ]
            },
            "entrance": {
              "type": "rise",
              "granularity": "letter",
              "delay": 0.05,
              "duration": 0.6,
              "easing": "ease_out",
              "start_transform": { "position_offset": [0.0, 40.0], "opacity": 0.0 }
            }
          }
        }
      ]
    }
  ]
}
```
