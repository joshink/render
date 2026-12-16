//! LUT (color look-up table) loading.
//!
//! Parses `.cube` (Adobe / DaVinci Resolve) and HALD CLUT image files into a 2D
//! "strip" atlas texture that `library/effects/lut.wgsl` samples with manual
//! trilinear interpolation.
//!
//! ## Atlas layout
//!
//! The atlas is a horizontal strip of `size` blue-slices laid left-to-right.
//! Each slice is `size × size` pixels: red varies across X, green down Y. The
//! full atlas is therefore `size*size` wide and `size` tall, and the shader
//! recovers `size` from the texture's height (`textureDimensions(..).y`). For a
//! grid entry `(r, g, b)` the atlas pixel is `(b*size + r, g)`.

use crate::error::{RenderError, Result};
use std::path::Path;

/// Maximum 3D LUT cube side length supported by the horizontal strip atlas
/// (`size * size` wide × `size` tall). WebGPU guarantees 2D textures up to
/// 8192 px, and `90² = 8100 ≤ 8192` covers all standard 3D LUT sizes (17, 33,
/// 64, 65) as well as level-8 HALD CLUTs (size 64).
const MAX_LUT_3D_SIZE: usize = 90;

/// Target cube resolution when resampling a high-resolution 1D `.cube` LUT
/// (commonly 256–4096 entries) into a 3D strip atlas.
const RESAMPLED_1D_LUT_SIZE: usize = 65;

/// A parsed 3D LUT: `size³` RGB entries indexed `r + g*size + b*size*size`.
struct Lut3d {
    size: usize,
    /// Flat RGB triples in `[0, 1]`, length `size³ * 3`.
    data: Vec<f32>,
}

impl Lut3d {
    fn get(&self, r: usize, g: usize, b: usize) -> [f32; 3] {
        let i = (r + g * self.size + b * self.size * self.size) * 3;
        [self.data[i], self.data[i + 1], self.data[i + 2]]
    }
}

/// Loads a LUT file (`.cube` or HALD image) and returns its strip atlas.
///
/// Returns an error on unreadable or malformed input — asset-load failures
/// are fatal to the render, and the caller decides whether that fails one
/// job or the whole process.
pub fn load_lut_atlas(path: &Path) -> Result<image::RgbaImage> {
    let is_cube = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("cube"))
        .unwrap_or(false);

    let lut = if is_cube {
        let text = std::fs::read_to_string(path)
            .map_err(|e| RenderError::io(format!("Failed to read LUT file {:?}", path), e))?;
        parse_cube(&text).map_err(|e| {
            RenderError::Asset(format!("Failed to parse .cube LUT {:?}: {}", path, e))
        })?
    } else {
        let img = image::open(path)
            .map_err(|e| RenderError::Asset(format!("Failed to open HALD LUT {:?}: {}", path, e)))?
            .to_rgba8();
        parse_hald(&img).map_err(|e| {
            RenderError::Asset(format!("Failed to parse HALD LUT {:?}: {}", path, e))
        })?
    };

    Ok(build_atlas(&lut))
}

/// Parses an Adobe `.cube` file (1D or 3D). Domain is assumed to be `[0, 1]`.
fn parse_cube(text: &str) -> std::result::Result<Lut3d, String> {
    let mut size_3d: Option<usize> = None;
    let mut size_1d: Option<usize> = None;
    let mut rows: Vec<[f32; 3]> = Vec::new();

    for (line_idx, line) in text.lines().enumerate() {
        let line_no = line_idx + 1;
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut tok = line.split_whitespace();
        let head = tok.next().unwrap();
        match head {
            "LUT_3D_SIZE" => {
                size_3d = Some(parse_usize(tok.next(), "LUT_3D_SIZE", line_no)?);
            }
            "LUT_1D_SIZE" => {
                size_1d = Some(parse_usize(tok.next(), "LUT_1D_SIZE", line_no)?);
            }
            // Metadata / domain directives we intentionally ignore (domain is [0,1]).
            "TITLE" | "DOMAIN_MIN" | "DOMAIN_MAX" | "LUT_3D_INPUT_RANGE" | "LUT_1D_INPUT_RANGE" => {
            }
            _ => {
                // A data row: three floats. Anything else is unexpected.
                let r: f32 = head
                    .parse()
                    .map_err(|_| format!("line {}: bad value '{}'", line_no, head))?;
                let g: f32 = tok
                    .next()
                    .ok_or(format!("line {}: data row missing green", line_no))?
                    .parse()
                    .map_err(|_| format!("line {}: bad green value", line_no))?;
                let b: f32 = tok
                    .next()
                    .ok_or(format!("line {}: data row missing blue", line_no))?
                    .parse()
                    .map_err(|_| format!("line {}: bad blue value", line_no))?;
                rows.push([r, g, b]);
            }
        }
    }

    if let Some(n) = size_3d {
        if !(2..=MAX_LUT_3D_SIZE).contains(&n) {
            return Err(format!(
                "LUT_3D_SIZE {} out of supported range 2..={}",
                n, MAX_LUT_3D_SIZE
            ));
        }
        let expected = n * n * n;
        if rows.len() != expected {
            return Err(format!(
                "LUT_3D_SIZE {} expects {} rows, found {}",
                n,
                expected,
                rows.len()
            ));
        }
        // .cube 3D data is ordered with red varying fastest — identical to our
        // internal index, so the flattened rows map straight through.
        let mut data = Vec::with_capacity(rows.len() * 3);
        for row in &rows {
            data.extend_from_slice(row);
        }
        return Ok(Lut3d { size: n, data });
    }

    if let Some(n) = size_1d {
        if n < 2 {
            return Err(format!("LUT_1D_SIZE {} must be at least 2", n));
        }
        if rows.len() != n {
            return Err(format!(
                "LUT_1D_SIZE {} expects {} rows, found {}",
                n,
                n,
                rows.len()
            ));
        }
        // High-resolution 1D LUTs (e.g. 1024 or 4096 entries) cannot be
        // expanded verbatim into an N³ cube (1024³ would exceed RAM and GPU
        // texture limits). Resample the 1D curve onto a 65-point grid first.
        let (cube_size, sampled_rows): (usize, Vec<[f32; 3]>) = if n <= RESAMPLED_1D_LUT_SIZE {
            (n, rows)
        } else {
            let sampled = (0..RESAMPLED_1D_LUT_SIZE)
                .map(|i| {
                    let pos = (i as f32) / ((RESAMPLED_1D_LUT_SIZE - 1) as f32) * ((n - 1) as f32);
                    let lo = (pos.floor() as usize).min(n - 1);
                    let hi = (lo + 1).min(n - 1);
                    let frac = pos - lo as f32;
                    [
                        rows[lo][0] + (rows[hi][0] - rows[lo][0]) * frac,
                        rows[lo][1] + (rows[hi][1] - rows[lo][1]) * frac,
                        rows[lo][2] + (rows[hi][2] - rows[lo][2]) * frac,
                    ]
                })
                .collect();
            (RESAMPLED_1D_LUT_SIZE, sampled)
        };
        // Expand the per-channel curve into a full 3D grid: each output channel
        // is looked up independently against the same 1D table.
        let mut data = Vec::with_capacity(cube_size * cube_size * cube_size * 3);
        for b in 0..cube_size {
            for g in 0..cube_size {
                for r in 0..cube_size {
                    data.push(sampled_rows[r][0]);
                    data.push(sampled_rows[g][1]);
                    data.push(sampled_rows[b][2]);
                }
            }
        }
        return Ok(Lut3d {
            size: cube_size,
            data,
        });
    }

    Err("missing LUT_3D_SIZE / LUT_1D_SIZE directive".to_string())
}

/// Parses a HALD CLUT image. The image is square with `size³` pixels in
/// red-fastest order, so `size = cbrt(width * height)`.
fn parse_hald(img: &image::RgbaImage) -> std::result::Result<Lut3d, String> {
    let total = (img.width() as usize) * (img.height() as usize);
    let size = (total as f64).cbrt().round() as usize;
    if !(2..=MAX_LUT_3D_SIZE).contains(&size)
        || size.checked_mul(size).and_then(|s| s.checked_mul(size)) != Some(total)
    {
        return Err(format!(
            "image {}x{} ({} px) is not a supported cubic HALD CLUT (cube size must be 2..={})",
            img.width(),
            img.height(),
            total,
            MAX_LUT_3D_SIZE
        ));
    }
    let w = img.width();
    let mut data = Vec::with_capacity(total * 3);
    // Pixels are stored row-major in red-fastest order — the flat index already
    // matches our internal layout, so we copy straight through.
    for i in 0..total as u32 {
        let px = img.get_pixel(i % w, i / w);
        data.push(px[0] as f32 / 255.0);
        data.push(px[1] as f32 / 255.0);
        data.push(px[2] as f32 / 255.0);
    }
    Ok(Lut3d { size, data })
}

/// Renders a [`Lut3d`] into its `size*size` × `size` strip atlas.
fn build_atlas(lut: &Lut3d) -> image::RgbaImage {
    let size = lut.size as u32;
    let mut atlas = image::RgbaImage::new(size * size, size);
    for b in 0..lut.size {
        for g in 0..lut.size {
            for r in 0..lut.size {
                let c = lut.get(r, g, b);
                let px = image::Rgba([to_u8(c[0]), to_u8(c[1]), to_u8(c[2]), 255]);
                atlas.put_pixel(b as u32 * size + r as u32, g as u32, px);
            }
        }
    }
    atlas
}

fn to_u8(v: f32) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn parse_usize(
    tok: Option<&str>,
    name: &str,
    line_no: usize,
) -> std::result::Result<usize, String> {
    tok.ok_or_else(|| format!("line {}: {} missing value", line_no, name))?
        .parse()
        .map_err(|_| format!("line {}: {} has invalid value", line_no, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVERT_CUBE: &str = "\
# invert
TITLE \"Invert\"
LUT_3D_SIZE 2
1.0 1.0 1.0
0.0 1.0 1.0
1.0 0.0 1.0
0.0 0.0 1.0
1.0 1.0 0.0
0.0 1.0 0.0
1.0 0.0 0.0
0.0 0.0 0.0
";

    #[test]
    fn cube_3d_invert_atlas() {
        let lut = parse_cube(INVERT_CUBE).unwrap();
        assert_eq!(lut.size, 2);
        // Black input (r=g=b=0) inverts to white.
        assert_eq!(lut.get(0, 0, 0), [1.0, 1.0, 1.0]);
        // White input (r=g=b=1) inverts to black.
        assert_eq!(lut.get(1, 1, 1), [0.0, 0.0, 0.0]);

        let atlas = build_atlas(&lut);
        assert_eq!((atlas.width(), atlas.height()), (4, 2)); // size*size × size
                                                             // (r,g,b) -> atlas pixel (b*size + r, g)
        assert_eq!(atlas.get_pixel(0, 0).0, [255, 255, 255, 255]); // (0,0,0)
        assert_eq!(atlas.get_pixel(3, 1).0, [0, 0, 0, 255]); // (1,1,1)
    }

    #[test]
    fn cube_1d_expands_per_channel() {
        // A 2-entry 1D curve that inverts each channel independently.
        let lut = parse_cube("LUT_1D_SIZE 2\n1 1 1\n0 0 0\n").unwrap();
        assert_eq!(lut.size, 2);
        assert_eq!(lut.get(0, 0, 0), [1.0, 1.0, 1.0]);
        assert_eq!(lut.get(1, 1, 1), [0.0, 0.0, 0.0]);
        // Mixed input picks each channel's curve sample.
        assert_eq!(lut.get(1, 0, 1), [0.0, 1.0, 0.0]);
    }

    #[test]
    fn hald_roundtrip_identity() {
        // Build a size-2 identity HALD (8 px, red-fastest) and parse it back.
        let size = 2usize;
        let total = size * size * size;
        let mut img = image::RgbaImage::new(total as u32, 1);
        for b in 0..size {
            for g in 0..size {
                for r in 0..size {
                    let i = (r + g * size + b * size * size) as u32;
                    let to8 = |v: usize| (v as f32 / (size - 1) as f32 * 255.0).round() as u8;
                    img.put_pixel(i, 0, image::Rgba([to8(r), to8(g), to8(b), 255]));
                }
            }
        }
        let lut = parse_hald(&img).unwrap();
        assert_eq!(lut.size, 2);
        assert_eq!(lut.get(0, 0, 0), [0.0, 0.0, 0.0]);
        assert_eq!(lut.get(1, 1, 1), [1.0, 1.0, 1.0]);
        assert_eq!(lut.get(1, 0, 0), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn cube_size_mismatch_errors() {
        assert!(parse_cube("LUT_3D_SIZE 2\n0 0 0\n").is_err());
    }

    #[test]
    fn cube_3d_rejects_oversized_or_degenerate_cube() {
        assert!(parse_cube("LUT_3D_SIZE 1\n0 0 0\n").is_err());
        assert!(parse_cube("LUT_3D_SIZE 128\n").is_err());
    }

    #[test]
    fn cube_1d_large_table_resamples_without_oom() {
        // 1024-entry 1D invert curve (common Adobe .cube size).
        let mut text = String::from("LUT_1D_SIZE 1024\n");
        for i in 0..1024 {
            let v = 1.0 - (i as f32 / 1023.0);
            text.push_str(&format!("{v:.6} {v:.6} {v:.6}\n"));
        }
        let lut = parse_cube(&text).unwrap();
        assert_eq!(lut.size, RESAMPLED_1D_LUT_SIZE);
        let black_out = lut.get(0, 0, 0);
        let white_out = lut.get(lut.size - 1, lut.size - 1, lut.size - 1);
        assert!((black_out[0] - 1.0).abs() < 1e-4);
        assert!(white_out[0].abs() < 1e-4);
    }
}
