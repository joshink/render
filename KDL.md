# KDL Spec Front-End

`render` accepts `.kdl` files alongside `.json` specs (chosen by file extension,
or by `Content-Type` containing `kdl` in `render serve`). KDL transpiles
one-way into the JSON schema in [SPEC.md](./SPEC.md); all CLI overrides,
expressions, keyframes, and shader catalogs apply unchanged.

```bash
render timeline.kdl              # render directly
render timeline.kdl --emit-json  # inspect the transpiled JSON and exit
```

## Mapping Rules

| KDL | JSON |
| :--- | :--- |
| Node name | `type` discriminator (and flattens layout `children`) |
| First positional string on a clip/transition | `id` |
| First positional number on a clip | `duration` (or `dur=` / `duration=`) |
| `key=value` property | Scalar, string, or boolean field |
| Child node with positional args | Multi-component value (vector, padding) |
| `(expr)"..."` type annotation | `{ "expression": "..." }` |
| `"#rgb"`, `"#rrggbb"`, `"#rrggbbaa"` on color fields | `[r, g, b, a]` floats in `0.0–1.0` (`color`, `background`/`bg`, `border_color`, `shadow_color`) |
| `// ...` | Comment (dropped) |

Numbers are unitless seconds (`solid "a" 2.0`, `fade ... at=1.5 dur=1.0`).

## Document Structure

```kdl
composition width=800 height=800 fps=30 duration=8.0  // or: comp 800 800 30 8.0
output "out.mp4"                                       // or block form below

image "bg" path="bg.jpg"
font  "ui" path="fonts/Inter-VF.ttf"
// asset nodes: image, video, audio, shader, lut, font — or: asset "x" type="image" path="..."

track "main" {
    // sequential clips and transitions
}
```

`version` defaults to `"1.0"` (`version "1.0"` overrides it). `composition` and
`output` are required.

### Output Credentials & Encode Settings

```kdl
output "s3://bucket/out.mp4" {
    credentials key="AKIA..." secret="..." region="us-east-1"
    encode crf=28 preset="slow" max_bitrate="12M" hw=#false
}
```

`path` may be passed either as the argument to `output` or as a `path "..."`
child node. Output format follows the extension (`.mp4`, `.mov` ProRes 4444
with alpha, `.webm` VP9 with alpha, `.gif`, or still `.png`/`.jpg`).
`credentials` and `encode` are optional (see [SPEC.md §3.2](./SPEC.md#32-output)).

## Clips

Inside `track`, the clip node names are `media`, `solid`, `text`, and `effect`.
Any other node name inside a track is parsed as a transition.

```kdl
track "main" {
    media "bg"   10.0 asset="ocean" scale_mode="fill" blend_mode="screen"
    solid "card"  2.0 color="#1E1E2E"
    text  "title" 5.0 text="Hello" font="ui" size=72 color="#FFFFFF"
}
```

Clip properties: `dur`/`duration`, `asset`, `offset`, `trim_start`,
`scale_mode`, `blend_mode`, `corner_radius`, `shader`, `preset` (plus `color` on
`solid`/`text`, and `text`/`font`/`size`/`font_size`/`shadow_color` on simple
`text`). Other properties become `params` entries.

### Transform, Effects, and Params

```kdl
media "logo" 10.0 asset="logo" {
    transform {
        position (expr)"[comp.width * 0.85, comp.height * 0.15]"
        scale 0.15
        opacity {
            key 0.0  0.0 ease="ease_out"
            key 1.0  0.8
            key 9.0  0.8 ease="ease_in"
            key 10.0 0.0
        }
    }
    fx {
        grayscale
        brightness factor=1.3
        glow intensity=1.0 radius=4.0 threshold=0.4
    }
}
```

- `transform` — properties or child nodes for dynamic values.
- `corner_radius` — inline property or child node (for expressions/keyframes).
- `fx` (alias `effects`) — each child is an effect (node name = `type`,
  `shader`/`preset` kept at effect level, remaining properties/children become `params`).
- `params { ... }` — vector or keyframe params for a clip's `shader`/`preset`.

## Transitions

Node name is the transition `type`. An explicit string id is optional
(auto-generated as `<type>_<index>` when omitted).

```kdl
track "main" {
    solid "a" 2.0 color="#CC3333"
    solid "b" 2.0 color="#33CC33"
    solid "c" 2.0 color="#3333CC"

    fade from="a" to="b" at=1.5 dur=1.0
    slide_switch "swap" from="b" to="c" at=3.5 dur=1.0 direction=1.0 gap_size=0.12
}
```

`at`/`start` → `start`, `dur`/`duration` → `duration`, `from`/`to` required.
Scalar params go inline; vector/keyframe params go in child nodes or a `params`
block.

## Text & Layout

A `text` clip uses simple mode unless it contains a `vstack`, `hstack`,
`zstack`, `box`, or `rect` child (`kind: "layout"`).

```kdl
// Simple mode
text "t" 5.0 text="Ocean Voyage" font="ui" size=48 color="#FFFFFF" shadow_color="#000000B0" {
    axes wght=600
    shadow_offset 0 4
}

// Layout mode
text "t" 5.0 {
    enter use="rise"
    vstack spacing=10 align="center" {
        padding 100 60 100 60
        box bg="#000000B0" corner_radius=16 border_width=2 border_color="#FFFFFF66" {
            padding 14 28
            text "Title" font="ui" size=72 color="#F2E633" shadow_color="#000000CC" {
                shadow_offset 0 4
            }
        }
        spacer 60   // fixed extent; bare `spacer` is flexible
        text "Subtitle" font="ui" size=44 color="#FFFFFFE6"
    }
}
```

Layout nodes: `vstack`, `hstack`, `zstack`, `box`/`rect`, `text`, `spacer`.
Aliases: `align`/`alignment`, `bg`/`background`, `size`/`font_size`/`size_px`
(on `text`). Any layout node accepts `background`/`bg`, `corner_radius`,
`border_width`, and `border_color`.

### Entrance & Exit

```kdl
enter "rise" granularity="letter" delay=0.05 dur=0.6 easing="ease_out" {
    from opacity=0.0 scale=0.8 rotation=10 {
        offset 0 40
    }
}
exit "fade" dur=0.4 { from opacity=0.0 }
```

Aliases: `enter`/`entrance`, `ease`/`easing`, `from`/`start_transform`, `offset`/`position_offset`.

## Dynamic Values

| Form | KDL | JSON |
| :--- | :--- | :--- |
| Constant scalar | `scale=1.2` or `scale 1.2` | `1.2` |
| Constant vector | `position 400 400` | `[400, 400]` |
| Expression | `opacity=(expr)"clip_time * 2"` or `position (expr)"[x, y]"` | `{"expression": "..."}` |
| Keyframes | `opacity { key 0.0 0.0 ease="ease_out"; key 1.5 1.0 }` | `[{"time":0,"value":0,"easing":"ease_out"},...]` |

`key <time> <value...>` produces a scalar for one value argument or an array
for multiple; `ease=` (alias `easing=`) sets segment easing (`ease_out`,
`cubic-bezier(0.22, 1.0, 0.36, 1.0)`, or a child `ease 0.22 1.0 0.36 1.0`).

## Reuse: `def` / `use`

`def "name" { <node> }` defines a reusable block anywhere at top level. Any
matching block (`transform`, effect, `enter`/`exit`) with `use="name"` inherits
it with local properties overriding via deep merge. Cycles and nesting deeper
than 16 fail with a parse error.

```kdl
def "reveal_in" {
    enter "reveal" granularity="letter" dur=0.2 easing="linear" {
        from opacity=0.0
    }
}

track "t" {
    text "a" 2.0 { enter use="reveal_in";            vstack { text "One" font="ui" size=48 } }
    text "b" 2.0 { enter use="reveal_in" delay=0.05; vstack { text "Two" font="ui" size=48 } }
}
```

## Audio & Presets

```kdl
audio "music" path="track.mp3"

audio_track "bgm" start=0.0 volume=0.8 {
    clip "m1" asset="music" dur=8.0 trim_start=2.0 fade_in=0.5 fade_out=1.0 loop=#true
}

preset "Dreamy Glow" {
    input "glow_intensity" type="float" default=1.0
    glow intensity="$glow_intensity" radius=4.0 threshold=0.4
}
```

## Worked Examples

- [tests/fixtures/17_dynamic_transitions_kdl.kdl](./tests/fixtures/17_dynamic_transitions_kdl.kdl) — solids and transitions.
- [tests/fixtures/16_layout_kdl.kdl](./tests/fixtures/16_layout_kdl.kdl) — nested layout, `def`/`use` reuse, and an animated variable-font axis.
