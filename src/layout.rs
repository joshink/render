use crate::config::LayoutNode;
use crate::eval::{
    evaluate_float, evaluate_padding, evaluate_scale_vec2, evaluate_vec2, evaluate_vec4,
    EvalContext,
};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Layout data types
// ---------------------------------------------------------------------------

/// Cross-axis alignment for stack layouts and text.
#[derive(Clone, Debug, PartialEq)]
pub enum Alignment {
    Left,
    Center,
    Right,
    Top,
    Bottom,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl Alignment {
    /// Parses an alignment string (case-insensitive) into an enum variant,
    /// falling back to `default` for unrecognised values.
    pub fn from_str_or(s: &str, default: Alignment) -> Alignment {
        match s.to_ascii_lowercase().as_str() {
            "left" => Alignment::Left,
            "center" => Alignment::Center,
            "right" => Alignment::Right,
            "top" => Alignment::Top,
            "bottom" => Alignment::Bottom,
            "top_left" | "top-left" | "topleft" => Alignment::TopLeft,
            "top_right" | "top-right" | "topright" => Alignment::TopRight,
            "bottom_left" | "bottom-left" | "bottomleft" => Alignment::BottomLeft,
            "bottom_right" | "bottom-right" | "bottomright" => Alignment::BottomRight,
            other => {
                log::warn!("Unknown alignment '{}', using {:?}", other, default);
                default
            }
        }
    }
}

/// Optional box-model painting style (rounded background fill and inner border).
#[derive(Clone, Copy, Debug, Default)]
pub struct BoxStyle {
    pub background: Option<[f32; 4]>,
    pub corner_radius: f32,
    pub border_width: f32,
    pub border_color: Option<[f32; 4]>,
}

impl BoxStyle {
    fn has_paint(&self) -> bool {
        let has_fill = self.background.is_some_and(|c| c[3] > 0.0);
        let has_border = self.border_width > 0.0 && self.border_color.is_some_and(|c| c[3] > 0.0);
        has_fill || has_border
    }
}

/// Fully evaluated layout tree for a specific frame time.
pub struct ResolvedNode {
    pub r#type: ResolvedNodeType,
    pub padding: [f32; 4],   // [top, right, bottom, left]
    pub style: BoxStyle,     // optional background/border styling
    pub frame: Rect,         // calculated outer rect (x, y, width, height) relative to parent
    pub measured_size: Size, // preferred outer size of this node
}

pub enum ResolvedNodeType {
    VStack {
        spacing: f32,
        alignment: Alignment,
        children: Vec<ResolvedNode>,
    },
    HStack {
        spacing: f32,
        alignment: Alignment,
        children: Vec<ResolvedNode>,
    },
    ZStack {
        alignment: Alignment,
        children: Vec<ResolvedNode>,
    },
    Box {
        width: Option<f32>,
        height: Option<f32>,
        alignment: Alignment,
        children: Vec<ResolvedNode>,
    },
    Spacer {
        size: Option<f32>,
    },
    Text {
        font: String,
        font_size: f32,
        color: [f32; 4],
        shadow_color: Option<[f32; 4]>,
        shadow_offset: [f32; 2],
        axes: HashMap<String, f32>,
        alignment: Alignment,
        lines: Vec<String>, // pre-calculated wrapped lines
        ascent: f32,        // font ascent in pixels
        line_height: f32,   // font line height in pixels
        normalized_coords: Vec<swash::NormalizedCoord>, // cached variation coords
    },
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}

/// Computes normalized coordinates for OpenType variation axes.
pub fn compute_normalized_coords(
    font: &swash::FontRef,
    axes_map: &HashMap<String, f32>,
) -> Vec<swash::NormalizedCoord> {
    let variations_iter = font.variations();
    let mut coords = vec![0i16; variations_iter.len()];
    for (i, axis) in font.variations().enumerate() {
        let tag_bytes = axis.tag().to_be_bytes();
        let tag_str = String::from_utf8_lossy(&tag_bytes).to_string();
        let user_val = axes_map
            .get(&tag_str)
            .copied()
            .unwrap_or(axis.default_value());
        let clamped = user_val.clamp(axis.min_value(), axis.max_value());
        let default = axis.default_value();

        let f = if clamped == default {
            0.0
        } else {
            let denom = if clamped < default {
                default - axis.min_value()
            } else {
                axis.max_value() - default
            };
            if denom > 0.0 {
                (clamped - default) / denom
            } else {
                0.0
            }
        };
        coords[i] = (f * 16384.0).round().clamp(-16384.0, 16383.0) as i16;
    }
    coords
}

/// Converts a string into a swash::Tag.
pub fn to_swash_tag(s: &str) -> swash::Tag {
    let mut bytes = [0u8; 4];
    let s_bytes = s.as_bytes();
    for i in 0..4 {
        if i < s_bytes.len() {
            bytes[i] = s_bytes[i];
        } else {
            bytes[i] = b' ';
        }
    }
    u32::from_be_bytes(bytes)
}

// ---------------------------------------------------------------------------
// Resolution (JSON → layout tree)
// ---------------------------------------------------------------------------

/// Recursively resolves child layout nodes for a given timestamp.
fn resolve_children(node: &LayoutNode, ctx: EvalContext) -> Vec<ResolvedNode> {
    node.children
        .as_ref()
        .map(|list| {
            list.iter()
                .map(|child| resolve_layout_node(child, ctx))
                .collect()
        })
        .unwrap_or_default()
}

/// Recursively resolves raw layout nodes to resolved layout nodes for a given timestamp.
pub fn resolve_layout_node(node: &LayoutNode, ctx: EvalContext) -> ResolvedNode {
    let padding = node
        .padding
        .as_ref()
        .map(|v| evaluate_padding(v, ctx, [0.0, 0.0, 0.0, 0.0]))
        .unwrap_or([0.0, 0.0, 0.0, 0.0]);

    let style = BoxStyle {
        background: node
            .background
            .as_ref()
            .map(|v| evaluate_vec4(v, ctx, [0.0, 0.0, 0.0, 0.0])),
        corner_radius: node
            .corner_radius
            .as_ref()
            .map(|v| evaluate_float(v, ctx, 0.0).max(0.0))
            .unwrap_or(0.0),
        border_width: node
            .border_width
            .as_ref()
            .map(|v| evaluate_float(v, ctx, 0.0).max(0.0))
            .unwrap_or(0.0),
        border_color: node
            .border_color
            .as_ref()
            .map(|v| evaluate_vec4(v, ctx, [1.0, 1.0, 1.0, 1.0])),
    };

    let node_type_lower = node.r#type.to_ascii_lowercase();
    let resolved_type = match node_type_lower.as_str() {
        "vstack" => {
            let spacing = node
                .spacing
                .as_ref()
                .map(|v| evaluate_float(v, ctx, 0.0))
                .unwrap_or(0.0);
            let alignment = node
                .alignment
                .as_deref()
                .map(|s| Alignment::from_str_or(s, Alignment::Center))
                .unwrap_or(Alignment::Center);
            let children = resolve_children(node, ctx);
            ResolvedNodeType::VStack {
                spacing,
                alignment,
                children,
            }
        }
        "hstack" => {
            let spacing = node
                .spacing
                .as_ref()
                .map(|v| evaluate_float(v, ctx, 0.0))
                .unwrap_or(0.0);
            let alignment = node
                .alignment
                .as_deref()
                .map(|s| Alignment::from_str_or(s, Alignment::Center))
                .unwrap_or(Alignment::Center);
            let children = resolve_children(node, ctx);
            ResolvedNodeType::HStack {
                spacing,
                alignment,
                children,
            }
        }
        "zstack" => {
            let alignment = node
                .alignment
                .as_deref()
                .map(|s| Alignment::from_str_or(s, Alignment::Center))
                .unwrap_or(Alignment::Center);
            let children = resolve_children(node, ctx);
            ResolvedNodeType::ZStack {
                alignment,
                children,
            }
        }
        "box" | "rect" => {
            let width = node
                .width
                .as_ref()
                .map(|v| evaluate_float(v, ctx, 0.0).max(0.0));
            let height = node
                .height
                .as_ref()
                .map(|v| evaluate_float(v, ctx, 0.0).max(0.0));
            let alignment = node
                .alignment
                .as_deref()
                .map(|s| Alignment::from_str_or(s, Alignment::Center))
                .unwrap_or(Alignment::Center);
            let children = resolve_children(node, ctx);
            ResolvedNodeType::Box {
                width,
                height,
                alignment,
                children,
            }
        }
        "spacer" => {
            let size = node.size.as_ref().map(|v| evaluate_float(v, ctx, 0.0));
            ResolvedNodeType::Spacer { size }
        }
        "text" => {
            let text_str = match &node.text {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(val) => val.to_string(),
                None => "".to_string(),
            };
            let font = node.font.clone().unwrap_or_default();
            let font_size = node
                .font_size
                .as_ref()
                .map(|v| evaluate_float(v, ctx, 16.0))
                .unwrap_or(16.0);
            let color = node
                .color
                .as_ref()
                .map(|v| evaluate_vec4(v, ctx, [1.0, 1.0, 1.0, 1.0]))
                .unwrap_or([1.0, 1.0, 1.0, 1.0]);
            let shadow_color = node
                .shadow_color
                .as_ref()
                .map(|v| evaluate_vec4(v, ctx, [0.0, 0.0, 0.0, 0.0]));
            let shadow_offset = node
                .shadow_offset
                .as_ref()
                .map(|v| evaluate_vec2(v, ctx, [0.0, 4.0]))
                .unwrap_or([0.0, 4.0]);

            let mut resolved_axes = HashMap::new();
            if let Some(ref axes_map) = node.axes {
                for (k, v) in axes_map {
                    let axis_val = evaluate_float(v, ctx, 0.0);
                    resolved_axes.insert(k.clone(), axis_val);
                }
            }
            let alignment = node
                .alignment
                .as_deref()
                .map(|s| Alignment::from_str_or(s, Alignment::Left))
                .unwrap_or(Alignment::Left);

            ResolvedNodeType::Text {
                font,
                font_size,
                color,
                shadow_color,
                shadow_offset,
                axes: resolved_axes,
                alignment,
                lines: if text_str.is_empty() {
                    Vec::new()
                } else {
                    vec![text_str]
                },
                ascent: 0.0,
                line_height: 0.0,
                normalized_coords: Vec::new(),
            }
        }
        other => {
            log::error!(
                "Unknown LayoutNode type: '{}', treating as zero-size spacer",
                other
            );
            ResolvedNodeType::Spacer { size: Some(0.0) }
        }
    };

    ResolvedNode {
        r#type: resolved_type,
        padding,
        style,
        frame: Rect::default(),
        measured_size: Size::default(),
    }
}

// ---------------------------------------------------------------------------
// Measure / Arrange / Rasterize
// ---------------------------------------------------------------------------

impl ResolvedNode {
    /// Measure Pass: Recursively determines the preferred size of this node.
    pub fn measure(
        &mut self,
        max_width: f32,
        max_height: f32,
        font_assets: &HashMap<String, Vec<u8>>,
    ) -> Size {
        let v_pad = self.padding[0] + self.padding[2];
        let h_pad = self.padding[1] + self.padding[3];
        let content_max_w = (max_width - h_pad).max(0.0);
        let content_max_h = (max_height - v_pad).max(0.0);

        let size = match &mut self.r#type {
            ResolvedNodeType::Spacer { size } => {
                let sz = size.unwrap_or(0.0);
                Size {
                    width: sz,
                    height: sz,
                }
            }
            ResolvedNodeType::Text {
                font: font_id,
                font_size,
                axes,
                lines,
                ascent,
                line_height,
                normalized_coords,
                ..
            } => {
                // `lines` was seeded with the raw text in resolve; extract it
                // for wrapping, then replace with the wrapped result.
                let raw_text = lines.first().cloned().unwrap_or_default();
                let (w, h, wrapped_lines) = measure_text(
                    &raw_text,
                    font_id,
                    *font_size,
                    axes,
                    content_max_w,
                    font_assets,
                );
                *lines = wrapped_lines;

                // Get line metrics from the font and cache normalized coords
                let mut font_ascent = *font_size * 0.8;
                let mut font_line_h = *font_size * 1.2;
                let mut coords = Vec::new();
                if let Some(font_bytes) = font_assets.get(font_id) {
                    if let Some(font_ref) = swash::FontRef::from_index(font_bytes, 0) {
                        coords = compute_normalized_coords(&font_ref, axes);
                        let metrics = font_ref.metrics(&coords);
                        let scale = *font_size / metrics.units_per_em as f32;
                        font_ascent = metrics.ascent * scale;
                        // descent is positive in swash; add to get the
                        // full line-to-line distance.
                        font_line_h =
                            (metrics.ascent + metrics.descent.abs() + metrics.leading) * scale;
                    }
                }
                *ascent = font_ascent;
                *line_height = font_line_h;
                *normalized_coords = coords;

                Size {
                    width: w + h_pad,
                    height: h + v_pad,
                }
            }
            ResolvedNodeType::VStack {
                spacing, children, ..
            } => {
                let mut h_max = 0.0f32;
                let mut v_sum = 0.0f32;
                for (idx, child) in children.iter_mut().enumerate() {
                    let child_size = child.measure(content_max_w, content_max_h, font_assets);
                    h_max = h_max.max(child_size.width);
                    v_sum += child_size.height;
                    if idx > 0 {
                        v_sum += *spacing;
                    }
                }
                Size {
                    width: h_max + h_pad,
                    height: v_sum + v_pad,
                }
            }
            ResolvedNodeType::HStack {
                spacing, children, ..
            } => {
                let mut h_sum = 0.0f32;
                let mut v_max = 0.0f32;
                for (idx, child) in children.iter_mut().enumerate() {
                    let child_size = child.measure(content_max_w, content_max_h, font_assets);
                    h_sum += child_size.width;
                    v_max = v_max.max(child_size.height);
                    if idx > 0 {
                        h_sum += *spacing;
                    }
                }
                Size {
                    width: h_sum + h_pad,
                    height: v_max + v_pad,
                }
            }
            ResolvedNodeType::ZStack { children, .. } => {
                let mut h_max = 0.0f32;
                let mut v_max = 0.0f32;
                for child in children {
                    let child_size = child.measure(content_max_w, content_max_h, font_assets);
                    h_max = h_max.max(child_size.width);
                    v_max = v_max.max(child_size.height);
                }
                Size {
                    width: h_max + h_pad,
                    height: v_max + v_pad,
                }
            }
            ResolvedNodeType::Box {
                width,
                height,
                children,
                ..
            } => {
                let inner_max_w = width
                    .map(|w| (w - h_pad).max(0.0).min(content_max_w))
                    .unwrap_or(content_max_w);
                let inner_max_h = height
                    .map(|h| (h - v_pad).max(0.0).min(content_max_h))
                    .unwrap_or(content_max_h);
                let mut h_max = 0.0f32;
                let mut v_max = 0.0f32;
                for child in children {
                    let child_size = child.measure(inner_max_w, inner_max_h, font_assets);
                    h_max = h_max.max(child_size.width);
                    v_max = v_max.max(child_size.height);
                }
                Size {
                    width: width.unwrap_or(h_max + h_pad),
                    height: height.unwrap_or(v_max + v_pad),
                }
            }
        };

        self.measured_size = size;
        size
    }

    /// Arrange Pass: Position each node within the parent bounds.
    pub fn arrange(&mut self, x: f32, y: f32, width: f32, height: f32) {
        self.frame = Rect {
            x,
            y,
            width,
            height,
        };

        let content_x = x + self.padding[3];
        let content_y = y + self.padding[0];
        let content_w = (width - (self.padding[1] + self.padding[3])).max(0.0);
        let content_h = (height - (self.padding[0] + self.padding[2])).max(0.0);

        match &mut self.r#type {
            ResolvedNodeType::Spacer { .. } | ResolvedNodeType::Text { .. } => {}
            ResolvedNodeType::VStack {
                spacing,
                alignment,
                children,
            } => {
                // Compute space consumed by fixed (non-flexible) children plus
                // inter-child gaps. Flexible spacers share the remainder.
                let mut fixed_h = 0.0f32;
                let mut flex_count = 0u32;
                for child in children.iter() {
                    if is_flexible_spacer(child) {
                        flex_count += 1;
                    } else {
                        fixed_h += child.measured_size.height;
                    }
                }
                // N children ⇒ N-1 spacing gaps (between every pair, whether
                // or not the child is flexible).
                let gap_count = children.len().saturating_sub(1);
                fixed_h += gap_count as f32 * *spacing;

                let remaining_h = (content_h - fixed_h).max(0.0);
                let spacer_h = if flex_count > 0 {
                    remaining_h / flex_count as f32
                } else {
                    0.0
                };

                let mut current_y = content_y;
                let last_idx = children.len().saturating_sub(1);
                for (idx, child) in children.iter_mut().enumerate() {
                    let child_h = if is_flexible_spacer(child) {
                        spacer_h
                    } else {
                        child.measured_size.height
                    };
                    let child_w = child.measured_size.width.min(content_w);

                    let child_x = match alignment {
                        Alignment::Left => content_x,
                        Alignment::Right => content_x + content_w - child_w,
                        _ => content_x + (content_w - child_w) * 0.5, // center
                    };

                    child.arrange(child_x, current_y, child_w, child_h);
                    current_y += child_h;
                    if idx < last_idx {
                        current_y += *spacing;
                    }
                }
            }
            ResolvedNodeType::HStack {
                spacing,
                alignment,
                children,
            } => {
                let mut fixed_w = 0.0f32;
                let mut flex_count = 0u32;
                for child in children.iter() {
                    if is_flexible_spacer(child) {
                        flex_count += 1;
                    } else {
                        fixed_w += child.measured_size.width;
                    }
                }
                let gap_count = children.len().saturating_sub(1);
                fixed_w += gap_count as f32 * *spacing;

                let remaining_w = (content_w - fixed_w).max(0.0);
                let spacer_w = if flex_count > 0 {
                    remaining_w / flex_count as f32
                } else {
                    0.0
                };

                let mut current_x = content_x;
                let last_idx = children.len().saturating_sub(1);
                for (idx, child) in children.iter_mut().enumerate() {
                    let child_w = if is_flexible_spacer(child) {
                        spacer_w
                    } else {
                        child.measured_size.width
                    };
                    let child_h = child.measured_size.height.min(content_h);

                    let child_y = match alignment {
                        Alignment::Top => content_y,
                        Alignment::Bottom => content_y + content_h - child_h,
                        _ => content_y + (content_h - child_h) * 0.5, // center
                    };

                    child.arrange(current_x, child_y, child_w, child_h);
                    current_x += child_w;
                    if idx < last_idx {
                        current_x += *spacing;
                    }
                }
            }
            ResolvedNodeType::ZStack {
                alignment,
                children,
            }
            | ResolvedNodeType::Box {
                alignment,
                children,
                ..
            } => {
                for child in children {
                    let child_w = child.measured_size.width.min(content_w);
                    let child_h = child.measured_size.height.min(content_h);

                    let (child_x, child_y) = match alignment {
                        Alignment::TopLeft => (content_x, content_y),
                        Alignment::TopRight => (content_x + content_w - child_w, content_y),
                        Alignment::BottomLeft => (content_x, content_y + content_h - child_h),
                        Alignment::BottomRight => (
                            content_x + content_w - child_w,
                            content_y + content_h - child_h,
                        ),
                        Alignment::Top => (content_x + (content_w - child_w) * 0.5, content_y),
                        Alignment::Bottom => (
                            content_x + (content_w - child_w) * 0.5,
                            content_y + content_h - child_h,
                        ),
                        Alignment::Left => (content_x, content_y + (content_h - child_h) * 0.5),
                        Alignment::Right => (
                            content_x + content_w - child_w,
                            content_y + (content_h - child_h) * 0.5,
                        ),
                        Alignment::Center => (
                            content_x + (content_w - child_w) * 0.5,
                            content_y + (content_h - child_h) * 0.5,
                        ),
                    };

                    child.arrange(child_x, child_y, child_w, child_h);
                }
            }
        }
    }

    /// Rasterize Pass: Render all text nodes onto the output RGBA buffer.
    pub fn rasterize(
        &self,
        dest: &mut image::RgbaImage,
        font_assets: &HashMap<String, Vec<u8>>,
        ctx: EvalContext,
        entrance: Option<&crate::config::TextTransition>,
        exit: Option<&crate::config::TextTransition>,
    ) {
        // Pre-pass: count text units
        let mut total_chars = 0;
        let mut total_words = 0;
        let mut total_lines = 0;
        self.count_text_units(&mut total_chars, &mut total_words, &mut total_lines);

        let mut state = RasterizeState {
            font_assets,
            ctx,
            entrance,
            exit,
            char_index: 0,
            word_index: 0,
            line_index: 0,
            total_chars,
            total_words,
            total_lines,
        };

        self.rasterize_rec(dest, &mut state);
    }

    fn rasterize_rec(&self, dest: &mut image::RgbaImage, state: &mut RasterizeState) {
        if self.style.has_paint() {
            rasterize_rounded_box(dest, self.frame, &self.style);
        }

        match &self.r#type {
            ResolvedNodeType::Spacer { .. } => {}
            ResolvedNodeType::VStack { children, .. }
            | ResolvedNodeType::HStack { children, .. }
            | ResolvedNodeType::ZStack { children, .. }
            | ResolvedNodeType::Box { children, .. } => {
                for child in children {
                    child.rasterize_rec(dest, state);
                }
            }
            ResolvedNodeType::Text {
                font: font_id,
                font_size,
                color,
                shadow_color,
                shadow_offset,
                axes,
                alignment,
                lines,
                ascent,
                line_height,
                normalized_coords,
                ..
            } => {
                if lines.is_empty() {
                    return;
                }

                let Some(font_bytes) = state.font_assets.get(font_id) else {
                    if !font_id.is_empty() {
                        log::warn!(
                            "Font asset '{}' not loaded; text will not be drawn",
                            font_id
                        );
                    }
                    return;
                };
                let Some(font) = swash::FontRef::from_index(font_bytes, 0) else {
                    log::warn!(
                        "Font asset '{}' failed to parse; text will not be drawn",
                        font_id
                    );
                    return;
                };

                // Use cached normalized coords if available, otherwise recompute
                let owned_coords;
                let coords: &[swash::NormalizedCoord] = if !normalized_coords.is_empty() {
                    normalized_coords.as_slice()
                } else {
                    owned_coords = compute_normalized_coords(&font, axes);
                    &owned_coords
                };

                let charmap = font.charmap();
                let glyph_metrics = font.glyph_metrics(coords);
                let font_metrics = font.metrics(coords);
                let scale_factor = *font_size / font_metrics.units_per_em as f32;

                let mut scale_context = swash::scale::ScaleContext::new();
                let mut scaler = scale_context
                    .builder(font)
                    .size(*font_size)
                    .hint(true)
                    .variations(axes.iter().map(|(k, &v)| (to_swash_tag(k), v)))
                    .build();

                let cx = self.frame.x + self.padding[3];
                let cy = self.frame.y + self.padding[0];
                let cw = self.frame.width - (self.padding[1] + self.padding[3]);

                let active_shadow = shadow_color.filter(|sc| sc[3] > 0.0);
                let mut draw_queue: Vec<(u16, GlyphTransform, f32)> = Vec::new();

                for (line_idx, line_str) in lines.iter().enumerate() {
                    let current_line_idx = state.line_index;
                    state.line_index += 1;

                    let line_y = cy + line_idx as f32 * *line_height + *ascent;

                    // Measure line width for alignment
                    let mut line_w = 0.0;
                    for c in line_str.chars() {
                        let gid = charmap.map(c);
                        line_w += glyph_metrics.advance_width(gid) * scale_factor;
                    }

                    let mut pen_x = match alignment {
                        Alignment::Right => cx + cw - line_w,
                        Alignment::Center => cx + (cw - line_w) * 0.5,
                        _ => cx, // left
                    };

                    let mut in_word = false; // Reset word boundary per line

                    for c in line_str.chars() {
                        // Word boundary detection
                        let is_word_char = !c.is_whitespace();
                        if is_word_char {
                            if !in_word {
                                in_word = true;
                                if state.char_index > 0 || state.word_index > 0 {
                                    state.word_index += 1;
                                }
                            }
                        } else {
                            in_word = false;
                        }

                        let cur_char_idx = state.char_index;
                        if !c.is_whitespace() {
                            state.char_index += 1;
                        }

                        let gid = charmap.map(c);
                        let advance = glyph_metrics.advance_width(gid) * scale_factor;

                        // Space characters don't render, just advance pen
                        if c.is_whitespace() {
                            pen_x += advance;
                            continue;
                        }

                        // Calculate independent entrance and exit progress for this character,
                        // then compose both transforms so neither snaps at the clip midpoint.
                        let (p_ent, p_exit) = get_character_progress(
                            cur_char_idx,
                            state.word_index,
                            current_line_idx,
                            state,
                        );

                        let mut dx = 0.0f32;
                        let mut dy = 0.0f32;
                        let mut sx = 1.0f32;
                        let mut sy = 1.0f32;
                        let mut rot = 0.0f32;
                        let mut alpha_factor = 1.0f32;

                        if let Some(ent) = state.entrance {
                            let st = ent.start_transform.as_ref();
                            let off = st.and_then(|t| t.position_offset).unwrap_or([0.0, 0.0]);
                            let sc = evaluate_scale_vec2(
                                st.and_then(|t| t.scale.as_ref()),
                                state.ctx,
                                [1.0, 1.0],
                            );
                            let r = st.and_then(|t| t.rotation).unwrap_or(0.0);
                            let op = st.and_then(|t| t.opacity).unwrap_or(0.0);

                            let inv = 1.0 - p_ent;
                            dx += inv * off[0];
                            dy += inv * off[1];
                            sx *= sc[0] + p_ent * (1.0 - sc[0]);
                            sy *= sc[1] + p_ent * (1.0 - sc[1]);
                            rot += inv * r;
                            alpha_factor *= op + p_ent * (1.0 - op);
                        }

                        if let Some(ex) = state.exit {
                            let st = ex.start_transform.as_ref();
                            let off = st.and_then(|t| t.position_offset).unwrap_or([0.0, 0.0]);
                            let sc = evaluate_scale_vec2(
                                st.and_then(|t| t.scale.as_ref()),
                                state.ctx,
                                [1.0, 1.0],
                            );
                            let r = st.and_then(|t| t.rotation).unwrap_or(0.0);
                            let op = st.and_then(|t| t.opacity).unwrap_or(0.0);

                            dx += p_exit * off[0];
                            dy += p_exit * off[1];
                            sx *= 1.0 + p_exit * (sc[0] - 1.0);
                            sy *= 1.0 + p_exit * (sc[1] - 1.0);
                            rot += p_exit * r;
                            alpha_factor *= 1.0 + p_exit * (op - 1.0);
                        }

                        if alpha_factor > 0.0 {
                            draw_queue.push((
                                gid,
                                GlyphTransform {
                                    pen_x,
                                    line_y,
                                    alpha: alpha_factor * color[3],
                                    dx,
                                    dy,
                                    sx,
                                    sy,
                                    rot,
                                },
                                alpha_factor,
                            ));
                        }

                        pen_x += advance;
                    }
                }

                // Render each glyph bitmap once via swash, then reuse it for
                // both the shadow pass (behind all letters) and foreground pass.
                let rendered_glyphs: Vec<(swash::scale::image::Image, GlyphTransform, f32)> =
                    draw_queue
                        .into_iter()
                        .filter_map(|(gid, xform, alpha_factor)| {
                            render_glyph_image(gid, &mut scaler)
                                .map(|img| (img, xform, alpha_factor))
                        })
                        .collect();

                if let Some(sc) = active_shadow {
                    for (g_img, xform, alpha_factor) in &rendered_glyphs {
                        let shadow_alpha = alpha_factor * sc[3];
                        if shadow_alpha > 0.0 {
                            let mut shadow_xform = *xform;
                            shadow_xform.dx += shadow_offset[0];
                            shadow_xform.dy += shadow_offset[1];
                            shadow_xform.alpha = shadow_alpha;
                            blit_glyph_image(g_img, shadow_xform, &sc, true, dest);
                        }
                    }
                }

                for (g_img, xform, _) in &rendered_glyphs {
                    if xform.alpha > 0.0 {
                        blit_glyph_image(g_img, *xform, color, false, dest);
                    }
                }
            }
        }
    }
}

fn is_flexible_spacer(node: &ResolvedNode) -> bool {
    matches!(&node.r#type, ResolvedNodeType::Spacer { size: None })
}

#[derive(Clone, Copy, Debug)]
struct GlyphTransform {
    pen_x: f32,
    line_y: f32,
    alpha: f32,
    dx: f32,
    dy: f32,
    sx: f32,
    sy: f32,
    rot: f32,
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Rasterizes an anti-aliased rounded rectangle with optional fill and inner
/// border directly into `dest` using straight-alpha Porter-Duff source-over.
fn rasterize_rounded_box(dest: &mut image::RgbaImage, frame: Rect, style: &BoxStyle) {
    if frame.width <= 0.0 || frame.height <= 0.0 {
        return;
    }
    let fill = style.background.filter(|c| c[3] > 0.0);
    let border = if style.border_width > 0.0 {
        style.border_color.filter(|c| c[3] > 0.0)
    } else {
        None
    };
    if fill.is_none() && border.is_none() {
        return;
    }

    let dest_w = dest.width() as i32;
    let dest_h = dest.height() as i32;
    let start_x = ((frame.x - 1.0).floor() as i32).clamp(0, dest_w);
    let end_x = ((frame.x + frame.width + 1.0).ceil() as i32).clamp(0, dest_w);
    let start_y = ((frame.y - 1.0).floor() as i32).clamp(0, dest_h);
    let end_y = ((frame.y + frame.height + 1.0).ceil() as i32).clamp(0, dest_h);

    let hx = frame.width * 0.5;
    let hy = frame.height * 0.5;
    let cx = frame.x + hx;
    let cy = frame.y + hy;
    let r = style.corner_radius.min(hx).min(hy).max(0.0);
    let bw = style.border_width.min(hx).min(hy).max(0.0);

    let f_pm = fill
        .map(|c| [c[0] * c[3], c[1] * c[3], c[2] * c[3], c[3]])
        .unwrap_or([0.0; 4]);
    let b_over_f_pm = match border {
        Some(b) => {
            let inv = 1.0 - b[3];
            [
                b[0] * b[3] + f_pm[0] * inv,
                b[1] * b[3] + f_pm[1] * inv,
                b[2] * b[3] + f_pm[2] * inv,
                b[3] + f_pm[3] * inv,
            ]
        }
        None => f_pm,
    };

    // Interior rect strictly inside both the corner radius and border thickness:
    // every pixel here has outer_cov == 1.0 and border_frac == 0.0, skipping
    // per-pixel hypot/smoothstep math across large solid banners.
    let inset = (r.max(bw) + 1.0).ceil();
    let inner_x0 = ((frame.x + inset).ceil() as i32).clamp(start_x, end_x);
    let inner_x1 = ((frame.x + frame.width - inset).floor() as i32).clamp(inner_x0, end_x);
    let inner_y0 = ((frame.y + inset).ceil() as i32).clamp(start_y, end_y);
    let inner_y1 = ((frame.y + frame.height - inset).floor() as i32).clamp(inner_y0, end_y);
    let opaque_fill_rgba = fill.filter(|c| c[3] >= 1.0 - 1e-4).map(|c| {
        image::Rgba([
            (c[0] * 255.0).round().clamp(0.0, 255.0) as u8,
            (c[1] * 255.0).round().clamp(0.0, 255.0) as u8,
            (c[2] * 255.0).round().clamp(0.0, 255.0) as u8,
            255,
        ])
    });

    for py in start_y..end_y {
        let in_inner_y = py >= inner_y0 && py < inner_y1;
        let dy = (py as f32 + 0.5 - cy).abs() - (hy - r);
        for px in start_x..end_x {
            let (src_r_pm, src_g_pm, src_b_pm, src_a) =
                if in_inner_y && px >= inner_x0 && px < inner_x1 {
                    if let Some(rgba) = opaque_fill_rgba {
                        dest.put_pixel(px as u32, py as u32, rgba);
                        continue;
                    }
                    if f_pm[3] <= 0.0 {
                        continue;
                    }
                    (f_pm[0], f_pm[1], f_pm[2], f_pm[3])
                } else {
                    let dx = (px as f32 + 0.5 - cx).abs() - (hx - r);
                    let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
                    let outer_cov = 1.0 - smoothstep(-0.5, 0.5, dist);
                    if outer_cov <= 0.0 {
                        continue;
                    }

                    let border_frac = if border.is_some() && bw > 0.0 {
                        smoothstep(-0.5, 0.5, dist + bw)
                    } else {
                        0.0
                    };

                    let r_pm =
                        (f_pm[0] * (1.0 - border_frac) + b_over_f_pm[0] * border_frac) * outer_cov;
                    let g_pm =
                        (f_pm[1] * (1.0 - border_frac) + b_over_f_pm[1] * border_frac) * outer_cov;
                    let b_pm =
                        (f_pm[2] * (1.0 - border_frac) + b_over_f_pm[2] * border_frac) * outer_cov;
                    let a =
                        (f_pm[3] * (1.0 - border_frac) + b_over_f_pm[3] * border_frac) * outer_cov;
                    if a <= 0.0 {
                        continue;
                    }
                    (r_pm, g_pm, b_pm, a)
                };

            let existing = dest.get_pixel(px as u32, py as u32);
            let dr = existing[0] as f32 / 255.0;
            let dg = existing[1] as f32 / 255.0;
            let db = existing[2] as f32 / 255.0;
            let da = existing[3] as f32 / 255.0;

            let out_a = src_a + da * (1.0 - src_a);
            if out_a > 0.0 {
                let inv_src = 1.0 - src_a;
                let out_r = (src_r_pm + dr * da * inv_src) / out_a;
                let out_g = (src_g_pm + dg * da * inv_src) / out_a;
                let out_b = (src_b_pm + db * da * inv_src) / out_a;
                dest.put_pixel(
                    px as u32,
                    py as u32,
                    image::Rgba([
                        (out_r * 255.0).round().clamp(0.0, 255.0) as u8,
                        (out_g * 255.0).round().clamp(0.0, 255.0) as u8,
                        (out_b * 255.0).round().clamp(0.0, 255.0) as u8,
                        (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
                    ]),
                );
            }
        }
    }
}

fn render_glyph_image(
    gid: u16,
    scaler: &mut swash::scale::Scaler,
) -> Option<swash::scale::image::Image> {
    swash::scale::Render::new(&[
        swash::scale::Source::ColorOutline(0),
        swash::scale::Source::Outline,
    ])
    .render(scaler, gid)
}

fn blit_glyph_image(
    g_img: &swash::scale::image::Image,
    xform: GlyphTransform,
    color: &[f32; 4],
    force_solid_color: bool,
    dest: &mut image::RgbaImage,
) {
    let GlyphTransform {
        pen_x,
        line_y,
        alpha,
        dx,
        dy,
        sx,
        sy,
        rot,
    } = xform;

    let gx = pen_x + g_img.placement.left as f32;
    let gy = line_y - g_img.placement.top as f32;

    let gw = g_img.placement.width as f32;
    let gh = g_img.placement.height as f32;

    if gw > 0.0 && gh > 0.0 {
        let glyph_cx = gx + gw * 0.5;
        let glyph_cy = gy + gh * 0.5;

        let cx_prime = glyph_cx + dx;
        let cy_prime = glyph_cy + dy;

        // Bounding box of the transformed glyph
        let corners = [(gx, gy), (gx + gw, gy), (gx, gy + gh), (gx + gw, gy + gh)];

        let mut tx_min = f32::MAX;
        let mut tx_max = f32::MIN;
        let mut ty_min = f32::MAX;
        let mut ty_max = f32::MIN;

        let rad = rot.to_radians();
        let cos_theta = rad.cos();
        let sin_theta = rad.sin();

        for &(x, y) in &corners {
            let rx = x - glyph_cx;
            let ry = y - glyph_cy;
            let sx_val = rx * sx;
            let sy_val = ry * sy;
            let rot_x = sx_val * cos_theta - sy_val * sin_theta;
            let rot_y = sx_val * sin_theta + sy_val * cos_theta;
            let tx = rot_x + cx_prime;
            let ty = rot_y + cy_prime;

            if tx < tx_min {
                tx_min = tx;
            }
            if tx > tx_max {
                tx_max = tx;
            }
            if ty < ty_min {
                ty_min = ty;
            }
            if ty > ty_max {
                ty_max = ty;
            }
        }

        let dest_w = dest.width() as i32;
        let dest_h = dest.height() as i32;

        let start_x = (tx_min.floor() as i32).clamp(0, dest_w);
        let end_x = (tx_max.ceil() as i32).clamp(0, dest_w);
        let start_y = (ty_min.floor() as i32).clamp(0, dest_h);
        let end_y = (ty_max.ceil() as i32).clamp(0, dest_h);

        let data = &g_img.data;
        let expected_mask_len = (gw as i32 * gh as i32) as usize;
        let is_color = data.len() >= expected_mask_len * 4 && expected_mask_len > 0;

        let cos_neg_theta = rad.cos();
        let sin_neg_theta = (-rad).sin();
        let sx_inv = if sx.abs() > 1e-5 { 1.0 / sx } else { 0.0 };
        let sy_inv = if sy.abs() > 1e-5 { 1.0 / sy } else { 0.0 };

        for py in start_y..end_y {
            for px in start_x..end_x {
                let rx = px as f32 + 0.5 - cx_prime;
                let ry = py as f32 + 0.5 - cy_prime;

                let rot_x = rx * cos_neg_theta - ry * sin_neg_theta;
                let rot_y = rx * sin_neg_theta + ry * cos_neg_theta;

                let orig_x_rel = rot_x * sx_inv;
                let orig_y_rel = rot_y * sy_inv;

                let mx = orig_x_rel + gw * 0.5;
                let my = orig_y_rel + gh * 0.5;

                if mx >= 0.0 && mx < gw && my >= 0.0 && my < gh {
                    let x_floor = mx.floor();
                    let y_floor = my.floor();
                    let x_fract = mx - x_floor;
                    let y_fract = my - y_floor;

                    let x0 = (x_floor as i32).clamp(0, gw as i32 - 1) as usize;
                    let x1 = ((x_floor + 1.0) as i32).clamp(0, gw as i32 - 1) as usize;
                    let y0 = (y_floor as i32).clamp(0, gh as i32 - 1) as usize;
                    let y1 = ((y_floor + 1.0) as i32).clamp(0, gh as i32 - 1) as usize;

                    let (src_r, src_g, src_b, src_a) = if is_color {
                        let get_color_pixel = |x: usize, y: usize| -> (f32, f32, f32, f32) {
                            let base = (y * gw as usize + x) * 4;
                            (
                                data[base] as f32 / 255.0,
                                data[base + 1] as f32 / 255.0,
                                data[base + 2] as f32 / 255.0,
                                data[base + 3] as f32 / 255.0,
                            )
                        };
                        let p00 = get_color_pixel(x0, y0);
                        let p10 = get_color_pixel(x1, y0);
                        let p01 = get_color_pixel(x0, y1);
                        let p11 = get_color_pixel(x1, y1);

                        let r0 = p00.0 * (1.0 - x_fract) + p10.0 * x_fract;
                        let r1 = p01.0 * (1.0 - x_fract) + p11.0 * x_fract;
                        let r = r0 * (1.0 - y_fract) + r1 * y_fract;

                        let g0 = p00.1 * (1.0 - x_fract) + p10.1 * x_fract;
                        let g1 = p01.1 * (1.0 - x_fract) + p11.1 * x_fract;
                        let g = g0 * (1.0 - y_fract) + g1 * y_fract;

                        let b0 = p00.2 * (1.0 - x_fract) + p10.2 * x_fract;
                        let b1 = p01.2 * (1.0 - x_fract) + p11.2 * x_fract;
                        let b = b0 * (1.0 - y_fract) + b1 * y_fract;

                        let a0 = p00.3 * (1.0 - x_fract) + p10.3 * x_fract;
                        let a1 = p01.3 * (1.0 - x_fract) + p11.3 * x_fract;
                        let a = a0 * (1.0 - y_fract) + a1 * y_fract;

                        if force_solid_color {
                            (color[0], color[1], color[2], a * alpha)
                        } else {
                            (r, g, b, a * alpha)
                        }
                    } else {
                        let v00 = data[y0 * gw as usize + x0] as f32;
                        let v10 = data[y0 * gw as usize + x1] as f32;
                        let v01 = data[y1 * gw as usize + x0] as f32;
                        let v11 = data[y1 * gw as usize + x1] as f32;

                        let v0 = v00 * (1.0 - x_fract) + v10 * x_fract;
                        let v1 = v01 * (1.0 - x_fract) + v11 * x_fract;
                        let mask_val = v0 * (1.0 - y_fract) + v1 * y_fract;

                        let a = mask_val / 255.0 * alpha;
                        (color[0], color[1], color[2], a)
                    };

                    if src_a <= 0.0 {
                        continue;
                    }

                    let existing_pixel = dest.get_pixel(px as u32, py as u32);
                    let dr = existing_pixel[0] as f32 / 255.0;
                    let dg = existing_pixel[1] as f32 / 255.0;
                    let db = existing_pixel[2] as f32 / 255.0;
                    let da = existing_pixel[3] as f32 / 255.0;

                    let out_a = src_a + da * (1.0 - src_a);
                    if out_a > 0.0 {
                        let out_r = (src_r * src_a + dr * da * (1.0 - src_a)) / out_a;
                        let out_g = (src_g * src_a + dg * da * (1.0 - src_a)) / out_a;
                        let out_b = (src_b * src_a + db * da * (1.0 - src_a)) / out_a;

                        dest.put_pixel(
                            px as u32,
                            py as u32,
                            image::Rgba([
                                (out_r * 255.0).round().clamp(0.0, 255.0) as u8,
                                (out_g * 255.0).round().clamp(0.0, 255.0) as u8,
                                (out_b * 255.0).round().clamp(0.0, 255.0) as u8,
                                (out_a * 255.0).round().clamp(0.0, 255.0) as u8,
                            ]),
                        );
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Text measurement / word-wrapping
// ---------------------------------------------------------------------------

/// Measures text and returns `(width, height, wrapped_lines)`.
///
/// Uses glyph-level metrics from the loaded font when available, falling back
/// to a monospace approximation when the font asset is missing.  Both paths
/// use `split_whitespace()` for consistent whitespace normalisation (collapses
/// runs of spaces, trims leading/trailing whitespace).
fn wrap_words<F: Fn(&str) -> f32>(
    text: &str,
    word_width: F,
    space_width: f32,
    max_width: f32,
) -> (f32, Vec<String>) {
    let paragraphs: Vec<&str> = text.split('\n').collect();
    let mut final_lines = Vec::new();
    let mut max_observed_w: f32 = 0.0;

    for para in paragraphs {
        let mut current_line = String::new();
        let mut current_w = 0.0;

        for word in para.split_whitespace() {
            let word_w = word_width(word);

            if current_line.is_empty() {
                current_line.push_str(word);
                current_w = word_w;
            } else if current_w + space_width + word_w <= max_width || max_width <= 0.0 {
                current_line.push(' ');
                current_line.push_str(word);
                current_w += space_width + word_w;
            } else {
                final_lines.push(current_line);
                max_observed_w = max_observed_w.max(current_w);
                current_line = word.to_string();
                current_w = word_w;
            }
        }
        if !current_line.is_empty() {
            final_lines.push(current_line);
            max_observed_w = max_observed_w.max(current_w);
        }
    }

    (max_observed_w, final_lines)
}

fn measure_text(
    text: &str,
    font_id: &str,
    font_size: f32,
    axes: &HashMap<String, f32>,
    max_width: f32,
    font_assets: &HashMap<String, Vec<u8>>,
) -> (f32, f32, Vec<String>) {
    if text.is_empty() {
        return (0.0, 0.0, Vec::new());
    }

    let Some(font_bytes) = font_assets.get(font_id) else {
        // Fallback: estimate with monospace approximation. Expected when no
        // font was specified (empty id); a broken named reference is caught
        // by spec validation before rendering starts.
        if !font_id.is_empty() {
            log::warn!(
                "Font asset '{}' not loaded; measuring text with monospace approximation",
                font_id
            );
        }
        let char_w = font_size * 0.5;
        let line_h = font_size * 1.2;
        let (max_w, lines) = wrap_paragraphs_approx(text, char_w, max_width);
        let total_h = lines.len() as f32 * line_h;
        return (max_w, total_h, lines);
    };

    let Some(font) = swash::FontRef::from_index(font_bytes, 0) else {
        log::warn!(
            "Font asset '{}' failed to parse; text will not be measured",
            font_id
        );
        return (0.0, 0.0, Vec::new());
    };

    let coords = compute_normalized_coords(&font, axes);
    let charmap = font.charmap();
    let glyph_metrics = font.glyph_metrics(&coords);
    let font_metrics = font.metrics(&coords);
    let scale_factor = font_size / font_metrics.units_per_em as f32;
    // descent is positive in swash; add to get the full line height.
    let line_height_px =
        (font_metrics.ascent + font_metrics.descent.abs() + font_metrics.leading) * scale_factor;

    // Pre-compute the space advance (constant for the entire text block)
    let space_gid = charmap.map(' ');
    let space_w = glyph_metrics.advance_width(space_gid) * scale_factor;

    let (max_observed_w, final_lines) = wrap_words(
        text,
        |word| {
            let mut word_w = 0.0;
            for c in word.chars() {
                let gid = charmap.map(c);
                word_w += glyph_metrics.advance_width(gid) * scale_factor;
            }
            word_w
        },
        space_w,
        max_width,
    );

    let total_h = final_lines.len() as f32 * line_height_px;
    (max_observed_w, total_h, final_lines)
}

/// Word-wrapping helper for the fallback (no font loaded) path.
///
/// Splits on `\n` for paragraphs, then `split_whitespace()` within each
/// paragraph for consistent whitespace handling with the glyph-aware path.
fn wrap_paragraphs_approx(text: &str, char_w: f32, max_width: f32) -> (f32, Vec<String>) {
    wrap_words(text, |word| word.len() as f32 * char_w, char_w, max_width)
}

impl ResolvedNode {
    pub fn count_text_units(&self, chars: &mut usize, words: &mut usize, lines_count: &mut usize) {
        match &self.r#type {
            ResolvedNodeType::Spacer { .. } => {}
            ResolvedNodeType::VStack { children, .. }
            | ResolvedNodeType::HStack { children, .. }
            | ResolvedNodeType::ZStack { children, .. }
            | ResolvedNodeType::Box { children, .. } => {
                for child in children {
                    child.count_text_units(chars, words, lines_count);
                }
            }
            ResolvedNodeType::Text { lines, .. } => {
                for line in lines {
                    *lines_count += 1;
                    // Reset word boundary per line to match `rasterize_rec`.
                    let mut in_word = false;
                    for c in line.chars() {
                        if !c.is_whitespace() {
                            *chars += 1;
                            if !in_word {
                                in_word = true;
                                *words += 1;
                            }
                        } else {
                            in_word = false;
                        }
                    }
                }
            }
        }
    }
}

struct RasterizeState<'a> {
    font_assets: &'a HashMap<String, Vec<u8>>,
    ctx: EvalContext,
    entrance: Option<&'a crate::config::TextTransition>,
    exit: Option<&'a crate::config::TextTransition>,
    char_index: usize,
    word_index: usize,
    line_index: usize,
    total_chars: usize,
    total_words: usize,
    total_lines: usize,
}

/// Returns `(entrance_progress, exit_progress)` for a single glyph:
/// - `entrance_progress` ∈ `[0, 1]` (`0` = at entrance `start_transform`, `1` = settled).
/// - `exit_progress` ∈ `[0, 1]` (`0` = settled, `1` = at exit `start_transform`).
fn get_character_progress(
    char_index: usize,
    word_index: usize,
    line_index: usize,
    state: &RasterizeState,
) -> (f32, f32) {
    let mut p_ent = 1.0;
    let mut p_exit = 0.0;

    if let Some(ent) = state.entrance {
        let idx = match ent.granularity.to_ascii_lowercase().as_str() {
            "letter" | "character" => char_index,
            "word" => word_index,
            "line" => line_index,
            _ => char_index,
        };
        let start_time = idx as f32 * ent.delay;
        let dur = ent.duration.max(0.001);
        let end_time = start_time + dur;
        let p_raw = if state.ctx.clip_time <= start_time {
            0.0
        } else if state.ctx.clip_time >= end_time {
            1.0
        } else {
            (state.ctx.clip_time - start_time) / dur
        };
        p_ent = ent.easing.apply(p_raw);
    }

    if let Some(ex) = state.exit {
        let (idx, total) = match ex.granularity.to_ascii_lowercase().as_str() {
            "letter" | "character" => (char_index, state.total_chars),
            "word" => (word_index, state.total_words),
            "line" => (line_index, state.total_lines),
            _ => (char_index, state.total_chars),
        };
        let m_factor = total.saturating_sub(1).saturating_sub(idx) as f32;
        let dur = ex.duration.max(0.001);
        let start_time = (state.ctx.duration - ex.duration - m_factor * ex.delay).max(0.0);
        let end_time = start_time + dur;
        let p_raw = if state.ctx.clip_time <= start_time {
            0.0
        } else if state.ctx.clip_time >= end_time {
            1.0
        } else {
            (state.ctx.clip_time - start_time) / dur
        };
        p_exit = ex.easing.apply(p_raw);
    }

    (p_ent, p_exit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{TextStartTransform, TextTransition};
    use crate::eval::Easing;
    use std::borrow::Cow;

    fn text_node(lines: Vec<&str>) -> ResolvedNode {
        ResolvedNode {
            r#type: ResolvedNodeType::Text {
                font: String::new(),
                font_size: 24.0,
                color: [1.0, 1.0, 1.0, 1.0],
                shadow_color: None,
                shadow_offset: [0.0, 4.0],
                axes: HashMap::new(),
                alignment: Alignment::Left,
                lines: lines.into_iter().map(String::from).collect(),
                ascent: 20.0,
                line_height: 28.0,
                normalized_coords: Vec::new(),
            },
            padding: [0.0; 4],
            style: BoxStyle::default(),
            frame: Rect::default(),
            measured_size: Size::default(),
        }
    }

    #[test]
    fn count_text_units_splits_words_across_line_breaks() {
        let node = text_node(vec!["hello", "world again"]);
        let (mut chars, mut words, mut lines) = (0, 0, 0);
        node.count_text_units(&mut chars, &mut words, &mut lines);
        assert_eq!(lines, 2);
        assert_eq!(words, 3);
        assert_eq!(chars, 15);
    }

    #[test]
    fn word_exit_progress_does_not_underflow_on_multiline_text() {
        let exit = TextTransition {
            transition_type: "fade".to_string(),
            granularity: Cow::Borrowed("word"),
            delay: 0.1,
            duration: 0.3,
            easing: Easing::Named("linear".to_string()),
            start_transform: Some(TextStartTransform {
                opacity: Some(0.0),
                ..Default::default()
            }),
        };
        let fonts = HashMap::new();
        let state = RasterizeState {
            font_assets: &fonts,
            ctx: EvalContext::clip_only(1.8, 2.0, 800, 600),
            entrance: None,
            exit: Some(&exit),
            char_index: 0,
            word_index: 0,
            line_index: 0,
            total_chars: 10,
            total_words: 2,
            total_lines: 2,
        };
        let (ent0, ex0) = get_character_progress(0, 0, 0, &state);
        let (ent1, ex1) = get_character_progress(5, 1, 1, &state);
        assert_eq!(ent0, 1.0);
        assert_eq!(ent1, 1.0);
        assert!(
            ex0 > ex1,
            "first word should exit before last word (ex0={ex0}, ex1={ex1})"
        );
        let (_, ex_oob) = get_character_progress(99, 99, 0, &state);
        assert!((0.0..=1.0).contains(&ex_oob));
    }

    #[test]
    fn entrance_only_transition_continues_past_clip_midpoint() {
        let entrance = TextTransition {
            transition_type: "rise".to_string(),
            granularity: Cow::Borrowed("letter"),
            delay: 0.0,
            duration: 2.0,
            easing: Easing::CubicBezier([0.0, 0.0, 1.0, 1.0]),
            start_transform: Some(TextStartTransform {
                position_offset: Some([0.0, 40.0]),
                opacity: Some(0.0),
                ..Default::default()
            }),
        };
        let fonts = HashMap::new();
        let state = RasterizeState {
            font_assets: &fonts,
            ctx: EvalContext::clip_only(1.5, 2.0, 800, 600),
            entrance: Some(&entrance),
            exit: None,
            char_index: 0,
            word_index: 0,
            line_index: 0,
            total_chars: 1,
            total_words: 1,
            total_lines: 1,
        };
        let (p_ent, p_exit) = get_character_progress(0, 0, 0, &state);
        assert!((p_ent - 0.75).abs() < 1e-4);
        assert_eq!(p_exit, 0.0);
    }

    #[test]
    fn vstack_measure_and_arrange_with_flexible_spacer() {
        let font_assets = HashMap::new();
        let raw = LayoutNode {
            r#type: "vstack".to_string(),
            spacing: Some(serde_json::json!(10.0)),
            alignment: Some("center".to_string()),
            padding: Some(serde_json::json!([20.0, 10.0])),
            children: Some(vec![
                LayoutNode {
                    r#type: "spacer".to_string(),
                    size: Some(serde_json::json!(40.0)),
                    ..Default::default()
                },
                LayoutNode {
                    r#type: "spacer".to_string(),
                    ..Default::default()
                },
                LayoutNode {
                    r#type: "spacer".to_string(),
                    size: Some(serde_json::json!(60.0)),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        let mut resolved = resolve_layout_node(&raw, EvalContext::clip_only(0.0, 1.0, 200, 300));
        let measured = resolved.measure(200.0, 300.0, &font_assets);
        assert!((measured.width - 80.0).abs() < 1e-3);
        assert!((measured.height - 160.0).abs() < 1e-3);

        resolved.arrange(0.0, 0.0, 200.0, 300.0);
        if let ResolvedNodeType::VStack { children, .. } = &resolved.r#type {
            assert!((children[0].frame.y - 20.0).abs() < 1e-3);
            assert!((children[1].frame.height - 140.0).abs() < 1e-3);
            assert!((children[2].frame.y - (20.0 + 40.0 + 10.0 + 140.0 + 10.0)).abs() < 1e-3);
        } else {
            panic!("expected VStack");
        }
    }

    #[test]
    fn box_node_rasterizes_rounded_fill_and_border() {
        let font_assets = HashMap::new();
        let raw = LayoutNode {
            r#type: "zstack".to_string(),
            alignment: Some("center".to_string()),
            children: Some(vec![LayoutNode {
                r#type: "box".to_string(),
                width: Some(serde_json::json!(80.0)),
                height: Some(serde_json::json!(40.0)),
                background: Some(serde_json::json!([0.0, 0.5, 1.0, 1.0])),
                corner_radius: Some(serde_json::json!(16.0)),
                border_width: Some(serde_json::json!(4.0)),
                border_color: Some(serde_json::json!([1.0, 1.0, 1.0, 1.0])),
                ..Default::default()
            }]),
            ..Default::default()
        };

        let ctx = EvalContext::clip_only(0.0, 1.0, 100, 100);
        let mut resolved = resolve_layout_node(&raw, ctx);
        resolved.measure(100.0, 100.0, &font_assets);
        resolved.arrange(0.0, 0.0, 100.0, 100.0);

        let mut img = image::RgbaImage::from_pixel(100, 100, image::Rgba([0, 0, 0, 0]));
        resolved.rasterize(&mut img, &font_assets, ctx, None, None);

        // Box spans x=[10..90), y=[30..70)
        // Center pixel should be the blue fill.
        let center = img.get_pixel(50, 50);
        assert_eq!(center.0, [0, 128, 255, 255], "center pixel: {:?}", center);

        // Top-edge interior (inside 4px border, away from 16px rounded corners) should be white.
        let border_px = img.get_pixel(50, 31);
        assert_eq!(
            border_px.0,
            [255, 255, 255, 255],
            "border pixel: {:?}",
            border_px
        );

        // Outer corner of the box bounding rect should be transparent due to corner_radius=16.
        let corner_px = img.get_pixel(10, 30);
        assert_eq!(corner_px[3], 0, "rounded corner should be transparent");
    }

    #[test]
    fn text_drop_shadow_renders_offset_silhouette_behind_glyphs() {
        let font_bytes = std::fs::read("library/fonts/Inter-VF.ttf")
            .expect("bundled Inter-VF.ttf must be readable");
        let mut font_assets = HashMap::new();
        font_assets.insert("inter".to_string(), font_bytes);

        let make_text = |with_shadow: bool| {
            let raw = LayoutNode {
                r#type: "zstack".to_string(),
                alignment: Some("center".to_string()),
                children: Some(vec![LayoutNode {
                    r#type: "text".to_string(),
                    text: Some(serde_json::json!("H")),
                    font: Some("inter".to_string()),
                    font_size: Some(serde_json::json!(64.0)),
                    color: Some(serde_json::json!([1.0, 1.0, 1.0, 1.0])),
                    shadow_color: with_shadow.then(|| serde_json::json!([1.0, 0.0, 0.0, 1.0])),
                    shadow_offset: with_shadow.then(|| serde_json::json!([6.0, 6.0])),
                    ..Default::default()
                }]),
                ..Default::default()
            };
            let ctx = EvalContext::clip_only(0.0, 1.0, 128, 128);
            let mut resolved = resolve_layout_node(&raw, ctx);
            resolved.measure(128.0, 128.0, &font_assets);
            resolved.arrange(0.0, 0.0, 128.0, 128.0);
            let mut img = image::RgbaImage::from_pixel(128, 128, image::Rgba([0, 0, 0, 0]));
            resolved.rasterize(&mut img, &font_assets, ctx, None, None);
            img
        };

        let plain = make_text(false);
        let shadowed = make_text(true);

        // Shadowed image must contain red shadow pixels (R > 200, G < 40, B < 40)
        // where the plain glyph had none, AND still preserve white foreground pixels.
        let red_shadow_pixels = shadowed
            .pixels()
            .filter(|p| p[3] > 200 && p[0] > 200 && p[1] < 40 && p[2] < 40)
            .count();
        let opaque_white_fg = shadowed
            .pixels()
            .filter(|p| p.0 == [255, 255, 255, 255])
            .count();
        let plain_opaque_white = plain
            .pixels()
            .filter(|p| p.0 == [255, 255, 255, 255])
            .count();

        assert!(
            red_shadow_pixels > 50,
            "expected visible offset red shadow pixels, got {red_shadow_pixels}"
        );
        assert_eq!(
            opaque_white_fg, plain_opaque_white,
            "shadow must draw behind foreground without obscuring opaque white glyph pixels"
        );
    }
}
