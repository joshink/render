use image::{GenericImageView, Pixel};
use serde::Deserialize;
use std::path::Path;
use std::process::Command;

use render::config::RenderSpec;

fn sampled_channel_diff_ratio(
    out_img: &image::DynamicImage,
    in_img: &image::DynamicImage,
    width: u32,
    height: u32,
    step: usize,
    threshold: i32,
) -> f64 {
    let step_u32 = step as u32;
    let num_samples = (height.div_ceil(step_u32) * width.div_ceil(step_u32)) as f64;
    let mut diff_count = 0usize;
    for y in (0..height).step_by(step) {
        for x in (0..width).step_by(step) {
            let out_pixel = out_img.get_pixel(x, y).to_rgba();
            let in_pixel = in_img.get_pixel(x, y).to_rgba();
            for c in 0..3 {
                if (out_pixel[c] as i32 - in_pixel[c] as i32).abs() > threshold {
                    diff_count += 1;
                }
            }
        }
    }
    diff_count as f64 / (num_samples * 3.0)
}

fn assert_has_audio_stream(output_path: &Path) {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type",
            "-of",
            "csv=p=0",
            output_path.to_str().unwrap(),
        ])
        .output()
        .expect("Failed to run ffprobe to verify audio");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("audio"),
        "Output MP4 does not contain an audio stream! Streams: {}",
        stdout
    );
    println!("ffprobe verified audio stream exists: {}", stdout.trim());
}

fn run_test_case(spec_name: &str) {
    let spec_path = format!("tests/fixtures/{}", spec_name);
    let binary_path = env!("CARGO_BIN_EXE_render");

    // Determine the base folder name (e.g., "01_identity" from "01_identity.json")
    let spec_base = spec_name.strip_suffix(".json").unwrap_or(spec_name);
    let debug_base_dir = format!("tests/fixtures/outputs/debug/{}", spec_base);

    println!(
        "Running binary: {} with spec: {} and debug dir: {}",
        binary_path, spec_path, debug_base_dir
    );

    // Parse spec first to get output path and composition parameters
    let spec_file = std::fs::File::open(&spec_path).expect("Failed to open spec JSON file");
    let spec: RenderSpec =
        serde_json::from_reader(spec_file).expect("Failed to parse spec JSON file");
    let output_path = Path::new(spec.output.path());

    // Clean up old output if it exists
    if output_path.exists() {
        std::fs::remove_file(output_path).expect("Failed to clean up old output image/movie");
    }

    let debug_base_path = Path::new(&debug_base_dir);
    if debug_base_path.exists() {
        std::fs::remove_dir_all(debug_base_path)
            .expect("Failed to clean up old debug base directory");
    }

    // Execute the rendering binary
    let status = Command::new(binary_path)
        .arg("-i")
        .arg(&spec_path)
        .arg("--debug")
        .arg(&debug_base_dir)
        .status()
        .expect("Failed to run rendering binary");

    assert!(
        status.success(),
        "Binary execution failed for spec {}",
        spec_name
    );
    assert!(
        output_path.exists(),
        "Output file was not created for spec {}",
        spec_name
    );

    // Verify debug folder structure
    let run_folder_name = format!("{}_json_render_0001", spec_base);
    let run_folder_path = debug_base_path.join(run_folder_name);

    assert!(
        run_folder_path.exists(),
        "Debug run folder {:?} was not created",
        run_folder_path
    );
    assert!(
        run_folder_path.join("logs.txt").exists(),
        "logs.txt was not created"
    );
    assert!(
        run_folder_path.join("review.json").exists(),
        "review.json was not created"
    );

    // Load review.json
    let review_file = std::fs::File::open(run_folder_path.join("review.json"))
        .expect("Failed to open review.json");
    #[derive(Deserialize, Debug)]
    struct ReviewFrame {
        frame: u32,
        timestamp: f32,
        file: String,
        explanation: String,
    }
    let review_frames: Vec<ReviewFrame> =
        serde_json::from_reader(review_file).expect("Failed to parse review.json");
    assert!(!review_frames.is_empty(), "review.json is empty");

    // Load input image and resize to match spec composition
    let in_resized = if let Some(mut input_path) = spec.get_input_path() {
        if input_path.starts_with("http://") || input_path.starts_with("https://") {
            input_path = render::download::fetch_remote_url(&input_path)
                .expect("Failed to fetch remote test asset");
        }
        let in_img = image::open(&input_path).expect("Failed to open input image");
        in_img.resize_exact(
            spec.composition.width,
            spec.composition.height,
            image::imageops::FilterType::Nearest,
        )
    } else {
        image::DynamicImage::ImageRgba8(image::ImageBuffer::new(
            spec.composition.width,
            spec.composition.height,
        ))
    };

    // Assertions for each frame in review.json
    for review in &review_frames {
        let frame_path = run_folder_path.join(&review.file);
        assert!(
            frame_path.exists(),
            "Frame file {:?} does not exist",
            frame_path
        );

        let out_img = image::open(frame_path).expect("Failed to open debug frame image");
        assert_eq!(
            out_img.width(),
            spec.composition.width,
            "Debug frame width mismatch"
        );
        assert_eq!(
            out_img.height(),
            spec.composition.height,
            "Debug frame height mismatch"
        );

        let step_usize = 5usize;
        let step_u32 = step_usize as u32;
        let num_samples = (spec.composition.height.div_ceil(step_u32)
            * spec.composition.width.div_ceil(step_u32)) as f64;

        // Determine active properties for this frame
        let mut check_grayscale = None;
        let mut check_dim = None;
        let mut check_bright = None;
        let mut is_hsl_adjust = false;
        let mut is_blur_glow = false;
        let mut is_film_effects = false;
        let mut is_depth_blur = false;
        let mut is_fluid_flow = false;
        let mut is_pixelation = false;
        let mut is_chromatic_aberration = false;
        let is_identity = spec_name == "01_identity.json";

        if spec_name == "02_all_filters.json" {
            let t = review.timestamp;
            if (0.0..=2.0).contains(&t) {
                check_grayscale = Some(true);
            } else if t > 2.0 && t <= 4.0 {
                check_dim = Some(true);
            } else if t > 4.0 && t <= 6.0 {
                check_bright = Some(true);
            } else if t > 6.0 && t <= 8.0 {
                check_grayscale = Some(true);
                check_dim = Some(true);
            } else if t > 8.0 && t <= 10.0 {
                is_hsl_adjust = true;
            } else if t > 10.0 && t <= 12.0 {
                is_blur_glow = true;
            } else if t > 12.0 && t <= 14.0 {
                is_film_effects = true;
            } else if t > 14.0 && t <= 16.0 {
                is_depth_blur = true;
            } else if t > 16.0 && t <= 18.0 {
                is_fluid_flow = true;
            } else if t > 18.0 && t <= 20.0 {
                is_pixelation = true;
            } else if t > 20.0 && t <= 22.0 {
                is_chromatic_aberration = true;
            }
        } else if spec_name == "03_image_placement.json" {
            let t = review.timestamp;
            if (0.0..=2.0).contains(&t) {
                // fit: check left and right borders are transparent black
                let left_pixel = out_img.get_pixel(10, 300).to_rgba();
                let right_pixel = out_img.get_pixel(790, 300).to_rgba();
                assert_eq!(
                    left_pixel[3], 0,
                    "fit left border not transparent: {:?}",
                    left_pixel
                );
                assert_eq!(
                    right_pixel[3], 0,
                    "fit right border not transparent: {:?}",
                    right_pixel
                );
            } else if t > 2.0 && t <= 4.0 {
                // fill: check left and right borders are opaque
                let left_pixel = out_img.get_pixel(10, 300).to_rgba();
                let right_pixel = out_img.get_pixel(790, 300).to_rgba();
                assert!(left_pixel[3] > 0, "fill left border is empty");
                assert!(right_pixel[3] > 0, "fill right border is empty");
            } else if t > 4.0 && t <= 6.0 {
                // stretch
                let left_pixel = out_img.get_pixel(10, 300).to_rgba();
                assert!(left_pixel[3] > 0);
            } else if t > 6.0 && t <= 8.0 {
                // natural
                let left_pixel = out_img.get_pixel(10, 300).to_rgba();
                assert!(left_pixel[3] > 0);
            }
        } else if spec_name == "04_transitions.json" {
            let t = review.timestamp;
            if (t - 2.0).abs() < 0.1 {
                // Midpoint of fade
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[0] > 50 && pixel[1] > 50,
                    "Fade midpoint not yellow/mix: R={}, G={}",
                    pixel[0],
                    pixel[1]
                );
            } else if (t - 4.0).abs() < 0.1 {
                // Midpoint of wipe
                let top_pixel = out_img.get_pixel(400, 100).to_rgba();
                let bottom_pixel = out_img.get_pixel(400, 700).to_rgba();
                assert!(
                    top_pixel[1] > 150 && top_pixel[2] < 100,
                    "Wipe top not green: {:?}",
                    top_pixel
                );
                assert!(
                    bottom_pixel[2] > 150 && bottom_pixel[1] < 100,
                    "Wipe bottom not blue: {:?}",
                    bottom_pixel
                );
            }
        } else if spec_name == "06_movie_audio.json" {
            if review.explanation.contains("Grayscale is ON") {
                check_grayscale = Some(true);
            } else if review.explanation.contains("Grayscale is OFF") {
                check_grayscale = Some(false);
            }
            if review.explanation.contains("Brightness at peak") {
                check_bright = Some(true);
            } else if review.explanation.contains("Brightness at trough") {
                check_dim = Some(true);
            }
        } else if spec_name == "07_ripple_relative.json" {
            if review
                .explanation
                .contains("Track 'main_track' - Clip 'clip_grayscale' starts")
            {
                check_grayscale = Some(true);
            } else if review
                .explanation
                .contains("Track 'main_track' - Clip 'clip_dim' starts")
            {
                check_dim = Some(true);
            }
        } else if spec_name == "09_tactile_transitions.json" {
            let t = review.timestamp;
            if (t - 2.0).abs() < 0.1 {
                // Flash peak luma check
                let mut total_luma = 0.0;
                let mut count = 0.0;
                for y in (0..800).step_by(20) {
                    for x in (0..800).step_by(20) {
                        let p = out_img.get_pixel(x, y).to_rgba();
                        total_luma += (p[0] as f32 + p[1] as f32 + p[2] as f32) / 3.0;
                        count += 1.0;
                    }
                }
                let avg_luma = total_luma / count;
                assert!(avg_luma > 200.0, "Flash peak luma too low: {}", avg_luma);
            } else if (t - 4.0).abs() < 0.1 {
                // Focus blur midpoint - should be a mix of green and blue
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[1] > 30 && pixel[2] > 30,
                    "Focus midpoint not mixed green/blue: {:?}",
                    pixel
                );
            } else if (t - 6.0).abs() < 0.1 {
                // Slide switch settled on white/grey
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[0] > 100 && (pixel[0] as i32 - pixel[1] as i32).abs() < 20,
                    "Slide switch not settled on white/grey: {:?}",
                    pixel
                );
            }
        } else if spec_name == "10_dynamic_transitions.json" {
            let t = review.timestamp;
            if (t - 2.0).abs() < 0.1 {
                // Fade midpoint (red to green)
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[0] > 50 && pixel[1] > 50,
                    "Fade midpoint not mixed red/green: {:?}",
                    pixel
                );
            } else if (t - 4.0).abs() < 0.1 {
                // Focus blur midpoint (green to blue)
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[1] > 30 && pixel[2] > 30,
                    "Focus midpoint not mixed green/blue: {:?}",
                    pixel
                );
            } else if (t - 6.0).abs() < 0.1 {
                // Slide switch settled on white/grey
                let pixel = out_img.get_pixel(400, 400).to_rgba();
                assert!(
                    pixel[0] > 100 && (pixel[0] as i32 - pixel[1] as i32).abs() < 20,
                    "Slide switch not settled on white/grey: {:?}",
                    pixel
                );
            }
        } else if spec_name == "11_text_transitions.json" {
            let t = review.timestamp;
            if t < 0.05 {
                // Entrance starting: no text should be visible yet.
            } else if (t - 1.5).abs() < 0.1 {
                // Midpoint of clip: text is fully visible.
                let t0_review = review_frames
                    .iter()
                    .find(|r| r.timestamp < 0.05)
                    .expect("Missing t=0.0 frame in review.json");
                let t0_path = run_folder_path.join(&t0_review.file);
                let t0_img = image::open(t0_path).expect("Failed to open t=0.0 frame image");

                let mut diff_count = 0;
                let mut has_yellow_diff = false;
                let mut has_white_diff = false;

                for y in (0..spec.composition.height).step_by(step_usize) {
                    for x in (0..spec.composition.width).step_by(step_usize) {
                        let out_pixel = out_img.get_pixel(x, y).to_rgba();
                        let t0_pixel = t0_img.get_pixel(x, y).to_rgba();

                        let r_diff = (out_pixel[0] as i32 - t0_pixel[0] as i32).abs();
                        let g_diff = (out_pixel[1] as i32 - t0_pixel[1] as i32).abs();
                        let b_diff = (out_pixel[2] as i32 - t0_pixel[2] as i32).abs();

                        if r_diff > 10 || g_diff > 10 || b_diff > 10 {
                            diff_count += 1;

                            let r = out_pixel[0];
                            let g = out_pixel[1];
                            let b = out_pixel[2];

                            // Yellow/gold text color: [1.0, 0.9, 0.1]
                            if r > 200 && g > 180 && b < 100 {
                                has_yellow_diff = true;
                            }
                            // White text color: [1.0, 1.0, 1.0]
                            if r > 220 && g > 220 && b > 220 {
                                has_white_diff = true;
                            }
                        }
                    }
                }

                let diff_ratio = diff_count as f64 / num_samples;
                println!("t=1.5 text transition comparison: diff_ratio={:.4}, has_yellow={}, has_white={}", diff_ratio, has_yellow_diff, has_white_diff);

                assert!(
                    diff_ratio > 0.01 && diff_ratio < 0.20,
                    "Midpoint diff ratio {:.4} out of expected bounds (0.01 - 0.20)",
                    diff_ratio
                );
                assert!(
                    has_yellow_diff,
                    "Midpoint frame does not contain yellow text pixels"
                );
                assert!(
                    has_white_diff,
                    "Midpoint frame does not contain white text pixels"
                );
            } else if t > 2.95 {
                // Exit finished: text should be fully invisible.
                let t0_review = review_frames
                    .iter()
                    .find(|r| r.timestamp < 0.05)
                    .expect("Missing t=0.0 frame in review.json");
                let t0_path = run_folder_path.join(&t0_review.file);
                let t0_img = image::open(t0_path).expect("Failed to open t=0.0 frame image");

                let mut diff_count = 0;
                for y in (0..spec.composition.height).step_by(step_usize) {
                    for x in (0..spec.composition.width).step_by(step_usize) {
                        let out_pixel = out_img.get_pixel(x, y).to_rgba();
                        let t0_pixel = t0_img.get_pixel(x, y).to_rgba();
                        for c in 0..3 {
                            if (out_pixel[c] as i32 - t0_pixel[c] as i32).abs() > 2 {
                                diff_count += 1;
                            }
                        }
                    }
                }
                let diff_ratio = diff_count as f64 / (num_samples * 3.0);
                assert!(diff_ratio < 0.01, "Text visible at end of exit transition or background mismatch (diff_ratio={:.4})", diff_ratio);
            }
        } else if spec_name == "12_layout_comprehensive.json" {
            let t = review.timestamp;
            if (t - 3.0).abs() < 0.1 || (t - 5.0).abs() < 0.1 || (t - 7.0).abs() < 0.1 {
                let t1_review = review_frames
                    .iter()
                    .find(|r| (r.timestamp - 1.0).abs() < 0.1)
                    .expect("Missing t=1.0 frame in review.json");
                let t1_path = run_folder_path.join(&t1_review.file);
                let t1_img = image::open(t1_path).expect("Failed to open t=1.0 frame image");

                let mut diff_count = 0;
                for y in (0..spec.composition.height).step_by(step_usize) {
                    for x in (0..spec.composition.width).step_by(step_usize) {
                        let out_pixel = out_img.get_pixel(x, y).to_rgba();
                        let t1_pixel = t1_img.get_pixel(x, y).to_rgba();
                        for c in 0..3 {
                            if (out_pixel[c] as i32 - t1_pixel[c] as i32).abs() > 5 {
                                diff_count += 1;
                            }
                        }
                    }
                }
                let diff_ratio = diff_count as f64 / (num_samples * 3.0);
                println!("12_layout_comprehensive stage frame comparison (t={:.2} vs t=1.0): diff_ratio={:.4}", t, diff_ratio);
                assert!(
                    diff_ratio > 0.01,
                    "Layout frame at t={:.2} is identical to t=1.0 (diff_ratio={:.4})",
                    t,
                    diff_ratio
                );
            }
        }

        // Perform pixel checks
        let mut total_in_luma: u64 = 0;
        let mut total_out_luma: u64 = 0;
        let mut has_color = false;

        for y in (0..spec.composition.height).step_by(step_usize) {
            for x in (0..spec.composition.width).step_by(step_usize) {
                let out_pixel = out_img.get_pixel(x, y).to_rgba();
                let in_pixel = in_resized.get_pixel(x, y).to_rgba();

                let r = out_pixel[0];
                let g = out_pixel[1];
                let b = out_pixel[2];

                if let Some(true) = check_grayscale {
                    let delta_rg = (r as i32 - g as i32).abs();
                    let delta_gb = (g as i32 - b as i32).abs();
                    assert!(
                        delta_rg <= 2,
                        "Pixel at ({}, {}) is not grayscale: R={}, G={}",
                        x,
                        y,
                        r,
                        g
                    );
                    assert!(
                        delta_gb <= 2,
                        "Pixel at ({}, {}) is not grayscale: G={}, B={}",
                        x,
                        y,
                        g,
                        b
                    );
                } else {
                    let delta_rg = (r as i32 - g as i32).abs();
                    let delta_gb = (g as i32 - b as i32).abs();
                    if delta_rg > 5 || delta_gb > 5 {
                        has_color = true;
                    }
                }

                let in_luma = (in_pixel[0] as u32 + in_pixel[1] as u32 + in_pixel[2] as u32) / 3;
                let out_luma =
                    (out_pixel[0] as u32 + out_pixel[1] as u32 + out_pixel[2] as u32) / 3;
                total_in_luma += in_luma as u64;
                total_out_luma += out_luma as u64;
            }
        }

        if let Some(false) = check_grayscale {
            assert!(
                has_color,
                "Frame {} (t={:.2}) is grayscale but should have color!",
                review.frame, review.timestamp
            );
        }

        let avg_in = total_in_luma as f64 / num_samples;
        let avg_out = total_out_luma as f64 / num_samples;

        println!(
            "Frame {} (t={:.2}): Avg input luma = {:.2}, Avg output luma = {:.2}",
            review.frame, review.timestamp, avg_in, avg_out
        );

        if let Some(true) = check_dim {
            assert!(
                avg_out < avg_in,
                "Frame {} not dimmed! avg_in={:.2}, avg_out={:.2}",
                review.frame,
                avg_in,
                avg_out
            );
        } else if let Some(true) = check_bright {
            if avg_in < 250.0 {
                assert!(
                    avg_out > avg_in,
                    "Frame {} not brightened! avg_in={:.2}, avg_out={:.2}",
                    review.frame,
                    avg_in,
                    avg_out
                );
            }
        } else if is_identity {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                3,
            );
            assert!(
                diff_ratio < 0.05,
                "Frame {} differs too much from input (diff_ratio={:.4})",
                review.frame,
                diff_ratio
            );
        } else if is_pixelation {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                3,
            );
            assert!(
                diff_ratio > 0.05,
                "Frame {} did not have pixelation applied (diff_ratio={:.4} <= 0.05)",
                review.frame,
                diff_ratio
            );
        } else if is_chromatic_aberration {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                3,
            );
            assert!(
                diff_ratio > 0.05,
                "Frame {} did not have chromatic aberration applied (diff_ratio={:.4} <= 0.05)",
                review.frame,
                diff_ratio
            );
        } else if is_hsl_adjust {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                10,
            );
            assert!(
                diff_ratio > 0.1,
                "Frame {} did not have HSL adjustment applied (diff_ratio={:.4} <= 0.1)",
                review.frame,
                diff_ratio
            );
        } else if is_blur_glow {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                5,
            );
            assert!(
                diff_ratio > 0.1,
                "Frame {} did not have Blur/Glow applied (diff_ratio={:.4} <= 0.1)",
                review.frame,
                diff_ratio
            );
        } else if is_film_effects {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                2,
            );
            assert!(
                diff_ratio > 0.05,
                "Frame {} did not have film grain noise applied (diff_ratio={:.4} <= 0.05)",
                review.frame,
                diff_ratio
            );
        } else if is_depth_blur {
            let cx = spec.composition.width as i32 / 2;
            let cy = spec.composition.height as i32 / 2;
            let mut center_diff = 0.0;
            let mut edge_diff = 0.0;
            let mut center_count = 0.0;
            let mut edge_count = 0.0;

            for y in (0..spec.composition.height).step_by(step_usize) {
                for x in (0..spec.composition.width).step_by(step_usize) {
                    let out_pixel = out_img.get_pixel(x, y).to_rgba();
                    let in_pixel = in_resized.get_pixel(x, y).to_rgba();
                    let dx = x as i32 - cx;
                    let dy = y as i32 - cy;
                    let dist = ((dx * dx + dy * dy) as f64).sqrt();
                    let normalized_dist = dist / (cx as f64);

                    let mut diff = 0.0;
                    for c in 0..3 {
                        diff += (out_pixel[c] as f32 - in_pixel[c] as f32).abs() as f64;
                    }
                    diff /= 3.0;

                    if normalized_dist < 0.25 {
                        center_diff += diff;
                        center_count += 1.0;
                    } else if normalized_dist > 0.6 {
                        edge_diff += diff;
                        edge_count += 1.0;
                    }
                }
            }

            let avg_center_diff = center_diff / center_count;
            let avg_edge_diff = edge_diff / edge_count;
            println!(
                "Depth blur: Avg center diff = {:.2}, Avg edge diff = {:.2}",
                avg_center_diff, avg_edge_diff
            );
            assert!(
                avg_center_diff < 5.0,
                "Center of depth blur is too blurry! diff={:.2}",
                avg_center_diff
            );
            assert!(
                avg_edge_diff > 10.0,
                "Edges of depth blur are not blurred enough! diff={:.2}",
                avg_edge_diff
            );
        } else if is_fluid_flow {
            let diff_ratio = sampled_channel_diff_ratio(
                &out_img,
                &in_resized,
                spec.composition.width,
                spec.composition.height,
                step_usize,
                3,
            );
            assert!(
                diff_ratio > 0.05,
                "Frame {} did not have fluid flow displacement applied (diff_ratio={:.4} <= 0.05)",
                review.frame,
                diff_ratio
            );
        }
    }
}

#[test]
fn test_01_identity() {
    run_test_case("01_identity.json");
}

#[test]
fn test_02_all_filters() {
    run_test_case("02_all_filters.json");
}

#[test]
fn test_03_image_placement() {
    run_test_case("03_image_placement.json");
}

#[test]
fn test_04_transitions() {
    run_test_case("04_transitions.json");
}

#[test]
fn test_05_complex_features() {
    run_test_case("05_complex_features.json");
}

#[test]
fn test_06_movie_audio() {
    run_test_case("06_movie_audio.json");
    assert_has_audio_stream(Path::new("tests/fixtures/outputs/06_movie_audio.mp4"));
}

#[test]
fn test_07_ripple_relative() {
    run_test_case("07_ripple_relative.json");
}

#[test]
fn test_08_text_layout() {
    run_test_case("08_text_layout.json");
}

#[test]
fn test_09_tactile_transitions() {
    run_test_case("09_tactile_transitions.json");
}

#[test]
fn test_10_dynamic_transitions() {
    run_test_case("10_dynamic_transitions.json");
}

#[test]
fn test_11_text_transitions() {
    run_test_case("11_text_transitions.json");
}

#[test]
fn test_12_layout_comprehensive() {
    run_test_case("12_layout_comprehensive.json");
}

#[test]
#[ignore] // Requires network access — downloads live fixtures from GitHub/Wikimedia.
          // Run explicitly with: cargo test test_13_remote_assets -- --ignored
fn test_13_remote_assets() {
    run_test_case("13_remote_assets.json");
    assert_has_audio_stream(Path::new("tests/fixtures/outputs/13_remote_assets.mp4"));
}

#[test]
fn test_14_trim_start() {
    run_test_case("14_trim_start.json");
    assert_has_audio_stream(Path::new("tests/fixtures/outputs/14_trim_start.mp4"));
}

#[test]
#[ignore] // Requires network access — makes a real (failing) S3 request with fake credentials.
          // Run explicitly with: cargo test test_15_remote_upload -- --ignored
fn test_15_remote_upload() {
    let spec_path = "tests/fixtures/15_remote_upload.json";
    let binary_path = env!("CARGO_BIN_EXE_render");
    let debug_base_dir = "tests/fixtures/outputs/debug/15_remote_upload";

    println!(
        "Running binary: {} with spec: {} and debug dir: {}",
        binary_path, spec_path, debug_base_dir
    );

    // Clean up old debug folder if it exists
    let debug_base_path = Path::new(&debug_base_dir);
    if debug_base_path.exists() {
        std::fs::remove_dir_all(debug_base_path)
            .expect("Failed to clean up old debug base directory");
    }

    // Execute the rendering binary
    let output = Command::new(binary_path)
        .arg("-i")
        .arg(spec_path)
        .arg("--debug")
        .arg(debug_base_dir)
        .output()
        .expect("Failed to run rendering binary");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined_output = format!("STDOUT:\n{}\nSTDERR:\n{}", stdout, stderr);
    println!("Binary combined output:\n{}", combined_output);

    // The upload MUST fail because of the fake credentials (InvalidAccessKeyId, 403, or invalid S3 connection)
    assert!(
        !output.status.success(),
        "Binary execution should have failed due to fake credentials/bucket"
    );

    // We expect the log/stderr/stdout to indicate a failed upload
    assert!(
        combined_output.contains("Upload failed")
            || combined_output.contains("S3 PUT failed")
            || combined_output.contains("panic"),
        "The output did not contain expected upload failure message. Output:\n{}",
        combined_output
    );

    println!("test_15_remote_upload successfully verified end-to-end flow attempted S3 upload and failed as expected.");
}

#[test]
fn test_per_clip_effects_on_media_solid_isolated_and_not_double_applied() {
    let out_dir = std::env::temp_dir().join(format!("render_per_clip_fx_{}", std::process::id()));
    std::fs::create_dir_all(&out_dir).unwrap();

    // 1. Non-grayscale/brightness effect (`hue_rotate`) on a Solid clip must actually run,
    //    and an overlay clip's `grayscale` must stay isolated from the red background track.
    let out_path = out_dir.join("isolated.png");
    let spec_json = serde_json::json!({
        "version": "1.0",
        "output": out_path.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 30, "duration": 1.0 },
        "assets": {},
        "tracks": [
            {
                "id": "bg",
                "clips": [{
                    "id": "bg_red",
                    "type": "solid",
                    "duration": 1.0,
                    "solid_params": { "color": [1.0, 0.0, 0.0, 1.0] }
                }]
            },
            {
                "id": "fg_hue",
                "clips": [{
                    "id": "fg_shifted",
                    "type": "solid",
                    "duration": 1.0,
                    "solid_params": { "color": [1.0, 0.0, 0.0, 1.0] },
                    "transform": { "position": [32.0, 32.0], "scale": [0.5, 0.5] },
                    "effects": [{ "type": "hue_rotate", "params": { "angle": 120.0 } }]
                }]
            }
        ]
    });
    let spec = render::pipeline::finalize_spec(spec_json).unwrap();
    render::pipeline::render(spec, &render::pipeline::RenderOptions::default(), &|_| {}).unwrap();

    let img = image::open(&out_path).unwrap().to_rgba8();
    // Corner (2, 2) belongs only to the background track: must remain red.
    let corner = img.get_pixel(2, 2).0;
    assert!(
        corner[0] > 230 && corner[1] < 20 && corner[2] < 20,
        "bg leaked effect: {:?}",
        corner
    );
    // Center (32, 32) is the solid red clip rotated +120 deg in hue -> green!
    let center = img.get_pixel(32, 32).0;
    assert!(
        center[1] > 180 && center[0] < 80,
        "per-clip hue_rotate did not run: {:?}",
        center
    );

    // 2. Brightness on a clip during a fade transition must be applied once (0.5),
    //    not squared (0.25) by double-application in compositor + shader.
    let tr_path = out_dir.join("transition_brightness.png");
    let tr_spec_json = serde_json::json!({
        "version": "1.0",
        "output": tr_path.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 30, "duration": 2.0 },
        "assets": {},
        "tracks": [{
            "id": "main",
            "clips": [
                {
                    "id": "a",
                    "type": "solid",
                    "duration": 1.0,
                    "solid_params": { "color": [1.0, 1.0, 1.0, 1.0] },
                    "effects": [{ "type": "brightness", "params": { "factor": 0.5 } }]
                },
                {
                    "id": "b",
                    "type": "solid",
                    "duration": 1.0,
                    "solid_params": { "color": [1.0, 1.0, 1.0, 1.0] },
                    "effects": [{ "type": "brightness", "params": { "factor": 0.5 } }]
                }
            ],
            "transitions": [{
                "id": "t1",
                "type": "fade",
                "from": "a",
                "to": "b",
                "start": 0.0,
                "duration": 1.0
            }]
        }]
    });
    let tr_spec = render::pipeline::finalize_spec(tr_spec_json).unwrap();
    render::pipeline::render(
        tr_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();

    let tr_img = image::open(&tr_path).unwrap().to_rgba8();
    let px = tr_img.get_pixel(32, 32).0;
    // Expected ~128 (0.5 * 255), NOT ~64 (0.25 * 255).
    assert!(
        (px[0] as i32 - 128).abs() <= 4,
        "transition brightness should be ~128 (single pass), got {:?}",
        px
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_naga_reflected_unordered_custom_shader_and_invalid_wgsl_error() {
    let out_dir =
        std::env::temp_dir().join(format!("render_naga_reflection_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    // Non-alphabetical CustomParams with vec4 + f32; caller omits `a_bias`
    // (must default to 0.0) and sets `z_tint` + `m_scale`.
    let custom_shader_path = out_dir.join("unordered_tint.wgsl");
    std::fs::write(
        &custom_shader_path,
        r#"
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
    z_tint: vec4<f32>,
    a_bias: f32,
    m_scale: f32,
}
@group(0) @binding(3) var<uniform> params: CustomParams;

@compute @workgroup_size(16, 16)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= engine.width || id.y >= engine.height) { return; }
    let src = textureLoad(input_tex, vec2<i32>(id.xy), 0);
    let rgb = src.rgb * params.z_tint.rgb * params.m_scale + vec3<f32>(params.a_bias);
    textureStore(output_tex, vec2<i32>(id.xy), vec4<f32>(rgb, src.a));
}
"#,
    )
    .unwrap();

    let out_path = out_dir.join("tinted.png");
    let spec_json = serde_json::json!({
        "version": "1.0",
        "output": out_path.to_string_lossy(),
        "composition": { "width": 32, "height": 32, "fps": 30, "duration": 1.0 },
        "assets": {
            "tint_fx": { "type": "shader", "path": custom_shader_path.to_string_lossy() }
        },
        "tracks": [{
            "id": "bg",
            "clips": [{
                "id": "white",
                "type": "solid",
                "duration": 1.0,
                "solid_params": { "color": [1.0, 1.0, 1.0, 1.0] },
                "effects": [{
                    "type": "custom_shader",
                    "shader": "tint_fx",
                    "params": {
                        "z_tint": [0.2, 0.8, 0.4, 1.0],
                        "m_scale": 0.5
                    }
                }]
            }]
        }]
    });
    let spec = render::pipeline::finalize_spec(spec_json).unwrap();
    render::pipeline::render(spec, &render::pipeline::RenderOptions::default(), &|_| {}).unwrap();

    let img = image::open(&out_path).unwrap().to_rgba8();
    let px = img.get_pixel(16, 16).0;
    // Expected RGB ~= [0.1, 0.4, 0.2] * 255 = [26, 102, 51]
    assert!(
        (px[0] as i32 - 26).abs() <= 3
            && (px[1] as i32 - 102).abs() <= 3
            && (px[2] as i32 - 51).abs() <= 3,
        "unexpected reflected shader pixel: {:?}",
        px
    );

    // Malformed WGSL must return Err(RenderError::Shader) cleanly (no panic).
    let broken_shader_path = out_dir.join("broken.wgsl");
    std::fs::write(&broken_shader_path, "fn main( { invalid wgsl").unwrap();
    let broken_spec_json = serde_json::json!({
        "version": "1.0",
        "output": out_dir.join("broken.png").to_string_lossy(),
        "composition": { "width": 32, "height": 32, "fps": 30, "duration": 1.0 },
        "assets": {
            "bad_fx": { "type": "shader", "path": broken_shader_path.to_string_lossy() }
        },
        "tracks": [{
            "id": "bg",
            "clips": [{
                "id": "c1",
                "type": "solid",
                "duration": 1.0,
                "solid_params": { "color": [1.0, 1.0, 1.0, 1.0] },
                "effects": [{ "type": "custom_shader", "shader": "bad_fx" }]
            }]
        }]
    });
    let broken_spec = render::pipeline::finalize_spec(broken_spec_json).unwrap();
    let err = render::pipeline::render(
        broken_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .err()
    .expect("broken WGSL should fail cleanly");
    assert!(
        matches!(err, render::error::RenderError::Shader(_)),
        "expected RenderError::Shader, got {:?}",
        err
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_video_asset_decoding_trim_start_and_transition() {
    let out_dir =
        std::env::temp_dir().join(format!("render_video_decode_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    // Synthesize a 2-second 64x64 test video: 0..1s bright red, 1..2s bright blue.
    let src_video = out_dir.join("red_then_blue.mp4");
    let status = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=c=red:s=64x64:d=1:r=30",
            "-f",
            "lavfi",
            "-i",
            "color=c=blue:s=64x64:d=1:r=30",
            "-filter_complex",
            "[0:v][1:v]concat=n=2:v=1:a=0[v]",
            "-map",
            "[v]",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&src_video)
        .status()
        .expect("ffmpeg must be installed for video integration test");
    assert!(status.success(), "failed to synthesize test video");

    // 1. Render full 2s playback to MP4 and verify frame progression (red -> blue).
    let out_mp4 = out_dir.join("played.mp4");
    let play_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": out_mp4.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 30, "duration": 2.0 },
        "assets": {
            "vid": { "type": "video", "path": src_video.to_string_lossy() }
        },
        "tracks": [{
            "id": "main",
            "clips": [{
                "id": "c1",
                "type": "media",
                "asset": "vid",
                "duration": 2.0,
                "scale_mode": "fill"
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        play_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();

    let extract_pixel = |video_path: &std::path::Path, ts: &str, name: &str| -> [u8; 4] {
        let frame_path = out_dir.join(name);
        let st = Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-ss", ts, "-i"])
            .arg(video_path)
            .args(["-frames:v", "1"])
            .arg(&frame_path)
            .status()
            .unwrap();
        assert!(st.success(), "failed to extract frame at {ts}");
        image::open(&frame_path)
            .unwrap()
            .to_rgba8()
            .get_pixel(32, 32)
            .0
    };

    let early = extract_pixel(&out_mp4, "0.25", "early.png");
    assert!(
        early[0] > 200 && early[2] < 40,
        "expected red frame at t=0.25s, got {:?}",
        early
    );
    let late = extract_pixel(&out_mp4, "1.50", "late.png");
    assert!(
        late[2] > 200 && late[0] < 40,
        "expected blue frame at t=1.50s, got {:?}",
        late
    );

    // 2. Render still with trim_start=1.25 -> must immediately land in blue half.
    let trimmed_png = out_dir.join("trimmed.png");
    let trim_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": trimmed_png.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 30, "duration": 1.0 },
        "assets": {
            "vid": { "type": "video", "path": src_video.to_string_lossy() }
        },
        "tracks": [{
            "id": "main",
            "clips": [{
                "id": "trimmed",
                "type": "media",
                "asset": "vid",
                "duration": 0.5,
                "trim_start": 1.25,
                "scale_mode": "fill"
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        trim_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();
    let trimmed_px = image::open(&trimmed_png)
        .unwrap()
        .to_rgba8()
        .get_pixel(32, 32)
        .0;
    assert!(
        trimmed_px[2] > 200 && trimmed_px[0] < 40,
        "expected blue frame with trim_start=1.25, got {:?}",
        trimmed_px
    );

    // 3. Fade transition between two clips referencing the SAME video asset at
    //    different trim_start offsets (red + blue -> purple midpoint).
    let trans_mp4 = out_dir.join("transition.mp4");
    let trans_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": trans_mp4.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 30, "duration": 1.0 },
        "assets": {
            "vid": { "type": "video", "path": src_video.to_string_lossy() }
        },
        "tracks": [{
            "id": "main",
            "clips": [
                {
                    "id": "red_half",
                    "type": "media",
                    "asset": "vid",
                    "duration": 0.5,
                    "trim_start": 0.1,
                    "scale_mode": "fill"
                },
                {
                    "id": "blue_half",
                    "type": "media",
                    "asset": "vid",
                    "duration": 0.5,
                    "trim_start": 1.2,
                    "scale_mode": "fill"
                }
            ],
            "transitions": [{
                "id": "crossfade",
                "type": "fade",
                "from": "red_half",
                "to": "blue_half",
                "start": 0.2,
                "duration": 0.6
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        trans_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();
    let mid_px = extract_pixel(&trans_mp4, "0.50", "mid.png");
    assert!(
        mid_px[0] > 80 && mid_px[2] > 80 && mid_px[1] < 40,
        "expected purple mid-transition blend of red+blue video slices, got {:?}",
        mid_px
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_still_time_renders_arbitrary_timestamp() {
    let out_dir = std::env::temp_dir().join(format!("render_still_at_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    let png_early = out_dir.join("early.png");
    let png_late = out_dir.join("late.png");

    let make_spec = |path: &std::path::Path| {
        render::pipeline::finalize_spec(serde_json::json!({
            "version": "1.0",
            "output": path.to_string_lossy(),
            "composition": { "width": 32, "height": 32, "fps": 30, "duration": 2.0 },
            "assets": {},
            "tracks": [{
                "id": "main",
                "clips": [
                    {
                        "id": "first",
                        "type": "solid",
                        "duration": 1.0,
                        "solid_params": { "color": [1.0, 0.0, 0.0, 1.0] }
                    },
                    {
                        "id": "second",
                        "type": "solid",
                        "duration": 1.0,
                        "solid_params": { "color": [0.0, 1.0, 0.0, 1.0] }
                    }
                ]
            }]
        }))
        .unwrap()
    };

    render::pipeline::render(
        make_spec(&png_early),
        &render::pipeline::RenderOptions {
            still_time: 0.25,
            ..Default::default()
        },
        &|_| {},
    )
    .unwrap();
    render::pipeline::render(
        make_spec(&png_late),
        &render::pipeline::RenderOptions {
            still_time: 1.5,
            ..Default::default()
        },
        &|_| {},
    )
    .unwrap();

    let px_early = image::open(&png_early)
        .unwrap()
        .to_rgba8()
        .get_pixel(16, 16)
        .0;
    let px_late = image::open(&png_late)
        .unwrap()
        .to_rgba8()
        .get_pixel(16, 16)
        .0;
    assert!(
        px_early[0] > 230 && px_early[1] < 20,
        "expected red at t=0.25, got {:?}",
        px_early
    );
    assert!(
        px_late[1] > 230 && px_late[0] < 20,
        "expected green at t=1.5, got {:?}",
        px_late
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_audio_controls_volume_fades_loop_and_limiter_encode() {
    let out_dir = std::env::temp_dir().join(format!("render_audio_ctrl_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    let out_mp4 = out_dir.join("audio_mix.mp4");
    let spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": out_mp4.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 15, "duration": 2.0 },
        "assets": {
            "tone": { "type": "audio", "path": "tests/fixtures/tone.m4a" }
        },
        "tracks": [{
            "id": "bg",
            "clips": [{
                "id": "c1",
                "type": "solid",
                "duration": 2.0,
                "solid_params": { "color": [0.1, 0.2, 0.3, 1.0] }
            }]
        }],
        "audio_tracks": [
            {
                "id": "bed",
                "volume": 0.6,
                "clips": [{
                    "id": "bed1",
                    "asset": "tone",
                    "duration": 2.0,
                    "volume": 0.8,
                    "fade_in": 0.3,
                    "fade_out": 0.4,
                    "loop": true
                }]
            },
            {
                "id": "accent",
                "clips": [{
                    "id": "hit1",
                    "asset": "tone",
                    "offset": 0.5,
                    "duration": 0.8,
                    "volume": 1.2,
                    "fade_out": 0.2
                }]
            }
        ]
    }))
    .unwrap();

    render::pipeline::render(spec, &render::pipeline::RenderOptions::default(), &|_| {}).unwrap();
    assert_has_audio_stream(&out_mp4);

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_corner_radius_box_layout_and_text_shadow_gpu() {
    let out_dir = std::env::temp_dir().join(format!("render_motion_gfx_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    // 1. Clip corner_radius on a solid card leaves corners transparent while edges & center stay opaque.
    let card_png = out_dir.join("rounded_card.png");
    let card_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": card_png.to_string_lossy(),
        "composition": { "width": 100, "height": 100, "fps": 30, "duration": 1.0 },
        "assets": {},
        "tracks": [{
            "id": "main",
            "clips": [{
                "id": "card",
                "type": "solid",
                "duration": 1.0,
                "corner_radius": 24.0,
                "solid_params": { "color": [0.2, 0.6, 1.0, 1.0] }
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        card_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();

    let card_img = image::open(&card_png).unwrap().to_rgba8();
    assert_eq!(
        card_img.get_pixel(0, 0).0[3],
        0,
        "top-left corner should be clipped transparent"
    );
    assert_eq!(
        card_img.get_pixel(99, 99).0[3],
        0,
        "bottom-right corner should be clipped transparent"
    );
    assert_eq!(
        card_img.get_pixel(50, 50).0[3],
        255,
        "center should remain opaque"
    );
    assert_eq!(
        card_img.get_pixel(0, 50).0[3],
        255,
        "left straight edge should remain fully opaque"
    );
    assert_eq!(
        card_img.get_pixel(99, 50).0[3],
        255,
        "right straight edge should remain fully opaque"
    );

    // 2. KDL spec combining a rounded bordered `box` pill, shadowed `text`, and `cubic-bezier(...)`.
    let badge_png = out_dir.join("badge.png");
    let kdl = format!(
        r##"
        composition width=256 height=128 fps=30 duration=1.0
        output "{}"
        font "inter" path="library/fonts/Inter-VF.ttf"
        track "ui" {{
            text "pill" 1.0 {{
                transform {{
                    opacity {{
                        key 0.0 1.0 ease="cubic-bezier(0.22, 1.0, 0.36, 1.0)"
                        key 1.0 1.0
                    }}
                }}
                zstack align="center" {{
                    box bg="#102040FF" corner_radius=20 border_width=3 border_color="#FFFFFFFF" {{
                        padding 16 28
                        text "LIVE" font="inter" size=40 color="#FFFFFFFF" shadow_color="#FF0000FF" {{
                            shadow_offset 4 4
                        }}
                    }}
                }}
            }}
        }}
        "##,
        badge_png.to_string_lossy()
    );
    let badge_spec =
        render::pipeline::finalize_spec(render::kdl_spec::kdl_to_spec_json(&kdl).unwrap()).unwrap();
    render::pipeline::render(
        badge_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();

    let badge_img = image::open(&badge_png).unwrap().to_rgba8();
    // Outside pill should be transparent.
    assert_eq!(badge_img.get_pixel(2, 2).0[3], 0);
    // Pill interior should contain navy background, white text/border, and red drop shadow pixels.
    let has_navy = badge_img
        .pixels()
        .any(|p| p[3] == 255 && p[0] <= 24 && p[1] >= 24 && p[1] <= 42 && p[2] >= 54 && p[2] <= 74);
    let has_red_shadow = badge_img
        .pixels()
        .any(|p| p[3] == 255 && p[0] > 200 && p[1] < 40 && p[2] < 40);
    assert!(has_navy, "expected rounded box background pixels");
    assert!(has_red_shadow, "expected red text drop shadow pixels");

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_alpha_mov_gif_and_hw_mp4_output_formats() {
    let out_dir = std::env::temp_dir().join(format!("render_formats_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();

    // 1. ProRes 4444 .mov preserves straight alpha (corner transparent, center opaque).
    let mov_path = out_dir.join("overlay.mov");
    let mov_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": mov_path.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 10, "duration": 0.3 },
        "assets": {},
        "tracks": [{
            "id": "card",
            "clips": [{
                "id": "rounded",
                "type": "solid",
                "duration": 0.3,
                "corner_radius": 20.0,
                "solid_params": { "color": [0.1, 0.8, 0.3, 1.0] }
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        mov_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();
    assert!(
        std::fs::metadata(&mov_path).unwrap().len() > 0,
        ".mov file should be non-empty"
    );

    // Extract first frame of .mov to RGBA PNG via ffmpeg and check alpha preservation.
    let extracted_png = out_dir.join("mov_frame0.png");
    let status = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&mov_path)
        .args(["-frames:v", "1", "-pix_fmt", "rgba"])
        .arg(&extracted_png)
        .status()
        .unwrap();
    assert!(status.success(), "ffmpeg failed to extract .mov frame");
    let mov_img = image::open(&extracted_png).unwrap().to_rgba8();
    assert_eq!(
        mov_img.get_pixel(0, 0).0[3],
        0,
        "ProRes 4444 .mov should preserve transparent rounded corner"
    );
    assert_eq!(
        mov_img.get_pixel(32, 32).0[3],
        255,
        "ProRes 4444 .mov center should be opaque"
    );

    // 2. Animated .gif output with palette transparency.
    let gif_path = out_dir.join("loop.gif");
    let gif_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": gif_path.to_string_lossy(),
        "composition": { "width": 64, "height": 64, "fps": 10, "duration": 0.4 },
        "assets": {},
        "tracks": [{
            "id": "main",
            "clips": [
                {
                    "id": "a",
                    "type": "solid",
                    "duration": 0.2,
                    "corner_radius": 18.0,
                    "solid_params": { "color": [1.0, 0.2, 0.2, 1.0] }
                },
                {
                    "id": "b",
                    "type": "solid",
                    "duration": 0.2,
                    "corner_radius": 18.0,
                    "solid_params": { "color": [0.2, 0.4, 1.0, 1.0] }
                }
            ]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        gif_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();
    let gif_bytes = std::fs::read(&gif_path).unwrap();
    assert!(
        gif_bytes.starts_with(b"GIF89a"),
        "expected valid GIF89a header"
    );

    // 3. Hardware-encoded H.264 .mp4 on macOS (h264_videotoolbox).
    #[cfg(target_os = "macos")]
    {
        let hw_mp4 = out_dir.join("hw.mp4");
        let hw_spec = render::pipeline::finalize_spec(serde_json::json!({
            "version": "1.0",
            "output": {
                "path": hw_mp4.to_string_lossy(),
                "encode": { "hw": true, "crf": 26 }
            },
            "composition": { "width": 128, "height": 128, "fps": 15, "duration": 0.4 },
            "assets": {},
            "tracks": [{
                "id": "main",
                "clips": [{
                    "id": "s",
                    "type": "solid",
                    "duration": 0.4,
                    "solid_params": { "color": [0.3, 0.5, 0.9, 1.0] }
                }]
            }]
        }))
        .unwrap();
        render::pipeline::render(
            hw_spec,
            &render::pipeline::RenderOptions::default(),
            &|_| {},
        )
        .unwrap();
        assert!(
            std::fs::metadata(&hw_mp4).unwrap().len() > 0,
            "VideoToolbox .mp4 should be non-empty"
        );
    }

    // 4. VP9 .webm preserves straight alpha (corner transparent, center opaque).
    let webm_path = out_dir.join("overlay.webm");
    let webm_spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": {
            "path": webm_path.to_string_lossy(),
            "encode": { "crf": 28 }
        },
        "composition": { "width": 64, "height": 64, "fps": 10, "duration": 0.3 },
        "assets": {},
        "tracks": [{
            "id": "card",
            "clips": [{
                "id": "rounded",
                "type": "solid",
                "duration": 0.3,
                "corner_radius": 20.0,
                "solid_params": { "color": [0.9, 0.3, 0.2, 1.0] }
            }]
        }]
    }))
    .unwrap();
    render::pipeline::render(
        webm_spec,
        &render::pipeline::RenderOptions::default(),
        &|_| {},
    )
    .unwrap();
    let webm_frame0 = out_dir.join("webm_frame0.png");
    let status = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-c:v", "libvpx-vp9", "-i"])
        .arg(&webm_path)
        .args(["-frames:v", "1", "-pix_fmt", "rgba"])
        .arg(&webm_frame0)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "ffmpeg failed to decode .webm alpha frame"
    );
    let webm_img = image::open(&webm_frame0).unwrap().to_rgba8();
    assert!(
        webm_img.get_pixel(0, 0).0[3] <= 4,
        "VP9 .webm should preserve transparent rounded corner (got alpha={})",
        webm_img.get_pixel(0, 0).0[3]
    );
    assert!(
        webm_img.get_pixel(32, 32).0[3] >= 250,
        "VP9 .webm center should be opaque (got alpha={})",
        webm_img.get_pixel(32, 32).0[3]
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[test]
fn test_multi_text_clips_in_same_frame_flush_cleanly() {
    let out_dir = std::env::temp_dir().join(format!("render_multi_text_{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&out_dir).unwrap();
    let out_png = out_dir.join("two_texts.png");

    // Two distinct text/box tracks active on the same frame share `text_scratch_texture`,
    // exercising `FrameBatch::flush_before_text_write`.
    let spec = render::pipeline::finalize_spec(serde_json::json!({
        "version": "1.0",
        "output": out_png.to_string_lossy(),
        "composition": { "width": 128, "height": 128, "fps": 30, "duration": 1.0 },
        "assets": {},
        "tracks": [
            {
                "id": "top_badge",
                "clips": [{
                    "id": "t1",
                    "type": "text",
                    "duration": 1.0,
                    "text_params": {
                        "kind": "layout",
                        "body": {
                            "type": "zstack",
                            "alignment": "top",
                            "children": [{
                                "type": "box",
                                "width": 80,
                                "height": 32,
                                "background": [1.0, 0.0, 0.0, 1.0]
                            }]
                        }
                    }
                }]
            },
            {
                "id": "bottom_badge",
                "clips": [{
                    "id": "t2",
                    "type": "text",
                    "duration": 1.0,
                    "text_params": {
                        "kind": "layout",
                        "body": {
                            "type": "zstack",
                            "alignment": "bottom",
                            "children": [{
                                "type": "box",
                                "width": 80,
                                "height": 32,
                                "background": [0.0, 0.0, 1.0, 1.0]
                            }]
                        }
                    }
                }]
            }
        ]
    }))
    .unwrap();

    render::pipeline::render(spec, &render::pipeline::RenderOptions::default(), &|_| {}).unwrap();

    let img = image::open(&out_png).unwrap().to_rgba8();
    let top_px = img.get_pixel(64, 16).0;
    let bot_px = img.get_pixel(64, 112).0;
    assert_eq!(
        top_px,
        [255, 0, 0, 255],
        "first text clip (red) must not be clobbered by second text clip's scratch write"
    );
    assert_eq!(
        bot_px,
        [0, 0, 255, 255],
        "second text clip (blue) should composite cleanly"
    );

    let _ = std::fs::remove_dir_all(&out_dir);
}
