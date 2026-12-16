//! Streaming video decoder for `video` assets via `ffprobe` + `ffmpeg`.
//!
//! Each visually referenced video clip decodes on demand through an `ffmpeg`
//! raw RGBA pipe rather than loading all frames into memory. Only a single
//! decoded frame (`width * height * 4` bytes) is retained per active stream,
//! keeping RAM usage flat even for long 4K compositions.

use crate::error::{RenderError, Result};
use log::{debug, warn};
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};

/// RAII guard that kills and reaps a spawned child process on drop.
///
/// `std::process::Child::drop` neither kills nor waits, so early returns or
/// panics between spawn and exit would otherwise leak zombie `ffmpeg` children.
pub(crate) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    pub(crate) fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    pub(crate) fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.as_mut().and_then(|c| c.stderr.take())
    }

    /// Waits for the child to exit normally, disarming the guard.
    pub(crate) fn wait(mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child
            .take()
            .expect("ChildGuard::wait called on disarmed guard")
            .wait()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Visual stream metadata probed from a video file.
#[derive(Debug, Clone)]
pub struct VideoInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub duration_secs: Option<f64>,
}

/// Probes a video file's display dimensions (accounting for 90°/270° rotation
/// display-matrix metadata) and duration via `ffprobe`.
pub fn probe_video(path: &Path) -> Result<VideoInfo> {
    let output = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,duration,side_data_list:stream_tags=rotate:format=duration",
            "-of",
            "json",
        ])
        .arg(path)
        .output()
        .map_err(|e| {
            RenderError::io(
                format!(
                    "Failed to run ffprobe on {:?} (is ffmpeg/ffprobe installed on PATH?)",
                    path
                ),
                e,
            )
        })?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RenderError::Asset(format!(
            "ffprobe failed for {:?}: {}",
            path,
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_ffprobe_json(path, &stdout)
}

fn parse_ffprobe_json(path: &Path, json_str: &str) -> Result<VideoInfo> {
    let val: serde_json::Value = serde_json::from_str(json_str).map_err(|e| {
        RenderError::Asset(format!(
            "Failed to parse ffprobe output for {:?}: {}",
            path, e
        ))
    })?;

    let stream = val
        .get("streams")
        .and_then(|s| s.as_array())
        .and_then(|arr| arr.first())
        .ok_or_else(|| RenderError::Asset(format!("No video stream found in {:?}", path)))?;

    let raw_w = stream
        .get("width")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| RenderError::Asset(format!("Video {:?} missing width", path)))?
        as u32;
    let raw_h = stream
        .get("height")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| RenderError::Asset(format!("Video {:?} missing height", path)))?
        as u32;

    if raw_w == 0 || raw_h == 0 {
        return Err(RenderError::Asset(format!(
            "Video {:?} has invalid dimensions {}x{}",
            path, raw_w, raw_h
        )));
    }

    // Check rotation in stream tags or display-matrix side_data_list. ffmpeg
    // auto-rotates decoded frames by default, so display dimensions swap when
    // rotated by ±90° / ±270°.
    let rotation_deg = extract_rotation_degrees(stream).unwrap_or(0);
    let swapped = rotation_deg.abs() % 180 == 90;
    let (width, height) = if swapped {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };

    let duration_secs = stream
        .get("duration")
        .and_then(parse_json_f64)
        .or_else(|| {
            val.get("format")
                .and_then(|f| f.get("duration"))
                .and_then(parse_json_f64)
        })
        .filter(|d| d.is_finite() && *d >= 0.0);

    Ok(VideoInfo {
        path: path.to_path_buf(),
        width,
        height,
        duration_secs,
    })
}

fn parse_json_f64(v: &serde_json::Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

fn extract_rotation_degrees(stream: &serde_json::Value) -> Option<i64> {
    if let Some(rot) = stream
        .get("tags")
        .and_then(|t| t.get("rotate"))
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
        })
    {
        return Some(rot);
    }
    if let Some(side_data) = stream.get("side_data_list").and_then(|v| v.as_array()) {
        for entry in side_data {
            if let Some(rot) = entry
                .get("rotation")
                .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f.round() as i64)))
            {
                return Some(rot);
            }
        }
    }
    None
}

/// Maximum number of frames to skip sequentially before respawning `ffmpeg`
/// with a fresh `-ss` seek.
const MAX_SEQUENTIAL_SKIP: u64 = 60;

/// Maximum number of concurrently open decoder processes in [`VideoPool`].
const MAX_OPEN_STREAMS: usize = 16;

struct VideoStream {
    info: VideoInfo,
    fps: u32,
    child: Option<ChildGuard>,
    stdout: Option<ChildStdout>,
    current_idx: Option<u64>,
    current_frame: Vec<u8>,
    /// Separate decode scratch buffer so a truncated trailing read at EOF
    /// can never partially overwrite the previously valid `current_frame`.
    scratch_frame: Vec<u8>,
    eof: bool,
    last_used_seq: u64,
}

impl VideoStream {
    fn new(info: VideoInfo, fps: u32) -> Self {
        let frame_bytes = (info.width as usize) * (info.height as usize) * 4;
        Self {
            info,
            fps: fps.max(1),
            child: None,
            stdout: None,
            current_idx: None,
            current_frame: vec![0u8; frame_bytes],
            scratch_frame: vec![0u8; frame_bytes],
            eof: false,
            last_used_seq: 0,
        }
    }

    fn spawn_at(&mut self, start_idx: u64) -> Result<()> {
        // Drop any previous process cleanly first while preserving
        // `current_idx` / `current_frame` until a new frame actually decodes.
        self.stdout = None;
        self.child = None;
        self.eof = false;

        let seek_secs = start_idx as f64 / self.fps as f64;
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-loglevel", "error"]);
        if seek_secs > 0.0 {
            cmd.args(["-ss", &format!("{:.6}", seek_secs)]);
        }
        cmd.arg("-i")
            .arg(&self.info.path)
            .args([
                "-vf",
                &format!("fps={}", self.fps),
                "-pix_fmt",
                "rgba",
                "-f",
                "rawvideo",
                "-an",
                "-sn",
                "-dn",
                "-",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Discard stderr instead of piping unread bytes (an unread pipe
            // deadlocks ffmpeg if decode warnings exceed the OS pipe buffer).
            .stderr(Stdio::null());

        let spawned = cmd.spawn().map_err(|e| {
            RenderError::io(
                format!(
                    "Failed to spawn ffmpeg video decoder for {:?}",
                    self.info.path
                ),
                e,
            )
        })?;
        let mut guard = ChildGuard::new(spawned);
        let stdout = guard.take_stdout().ok_or_else(|| {
            RenderError::Asset(format!(
                "Failed to open stdout pipe for video decoder {:?}",
                self.info.path
            ))
        })?;

        self.child = Some(guard);
        self.stdout = Some(stdout);
        debug!(
            "Spawned ffmpeg decoder for {:?} at frame {} ({:.3}s)",
            self.info.path, start_idx, seek_secs
        );
        Ok(())
    }

    /// Reads the next full RGBA frame from the open pipe into `scratch_frame`
    /// and swaps it into `current_frame` only once all bytes arrive. Returns
    /// `Ok(true)` if a full frame was read, `Ok(false)` on clean EOF.
    fn read_next_frame(&mut self) -> Result<bool> {
        let Some(ref mut stdout) = self.stdout else {
            return Ok(false);
        };
        let frame_len = self.scratch_frame.len();
        let mut read_total = 0usize;
        while read_total < frame_len {
            match stdout.read(&mut self.scratch_frame[read_total..]) {
                Ok(0) => {
                    // Clean EOF (no more frames in source video). `current_frame`
                    // remains untouched so the last complete frame stays valid.
                    self.eof = true;
                    self.stdout = None;
                    self.child = None;
                    if read_total > 0 {
                        warn!(
                            "Truncated trailing frame ({}/{} bytes) from video {:?}",
                            read_total, frame_len, self.info.path
                        );
                    }
                    return Ok(false);
                }
                Ok(n) => read_total += n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    self.stdout = None;
                    self.child = None;
                    return Err(RenderError::io(
                        format!(
                            "Failed reading decoded video frame from {:?}",
                            self.info.path
                        ),
                        e,
                    ));
                }
            }
        }
        std::mem::swap(&mut self.current_frame, &mut self.scratch_frame);
        Ok(true)
    }

    /// Returns the RGBA frame bytes for `target_idx`, seeking or advancing the
    /// `ffmpeg` stream as needed. Holds the last valid frame past EOF.
    fn frame_at(&mut self, target_idx: u64) -> Result<(&[u8], u64)> {
        if let Some(cur) = self.current_idx {
            if target_idx == cur {
                return Ok((&self.current_frame, cur));
            }
            if target_idx > cur {
                if self.eof {
                    return Ok((&self.current_frame, cur));
                }
                let delta = target_idx - cur;
                if delta <= MAX_SEQUENTIAL_SKIP {
                    let mut last_idx = cur;
                    for _ in 0..delta {
                        if self.read_next_frame()? {
                            last_idx += 1;
                        } else {
                            break;
                        }
                    }
                    self.current_idx = Some(last_idx);
                    return Ok((&self.current_frame, last_idx));
                }
            }
        }

        // Initial open, backward seek, or large forward jump: spawn at target_idx.
        self.spawn_at(target_idx)?;
        if self.read_next_frame()? {
            self.current_idx = Some(target_idx);
            return Ok((&self.current_frame, target_idx));
        }

        // Seeking past EOF yielded 0 frames. Try the video's actual tail frame
        // (`fallback_idx`) first so a jump past EOF holds the true final frame
        // (and `self.eof = true` accurately marks that no frames exist past it).
        let fallback_idx = self
            .info
            .duration_secs
            .map(|d| ((d - 1.0 / self.fps as f64).max(0.0) * self.fps as f64).floor() as u64)
            .unwrap_or(0);
        if fallback_idx < target_idx {
            self.spawn_at(fallback_idx)?;
            if self.read_next_frame()? {
                self.current_idx = Some(fallback_idx);
                self.eof = true;
                return Ok((&self.current_frame, fallback_idx));
            }
        }

        // If we already held a valid frame from earlier, keep it without
        // marking `self.eof` (earlier `cur` may not be the true end of file).
        if let Some(cur) = self.current_idx {
            self.eof = false;
            return Ok((&self.current_frame, cur));
        }

        if fallback_idx != 0 {
            self.spawn_at(0)?;
            if self.read_next_frame()? {
                self.current_idx = Some(0);
                self.eof = true;
                return Ok((&self.current_frame, 0));
            }
        }

        Err(RenderError::Asset(format!(
            "Video {:?} produced no decodable frames",
            self.info.path
        )))
    }
}

/// Manages streaming video decoders for all `Asset::Video` inputs in a render.
pub struct VideoPool {
    assets: HashMap<String, VideoInfo>,
    fps: u32,
    streams: HashMap<String, VideoStream>,
    /// Tracks which `(stream_key, decoded_frame_idx)` is currently resident in
    /// each video asset's GPU texture to skip redundant `queue.write_texture`
    /// uploads when a frame is reused.
    uploaded_state: HashMap<String, (String, u64)>,
    access_seq: u64,
}

impl VideoPool {
    pub fn new(assets: HashMap<String, VideoInfo>, fps: u32) -> Self {
        Self {
            assets,
            fps: fps.max(1),
            streams: HashMap::new(),
            uploaded_state: HashMap::new(),
            access_seq: 0,
        }
    }

    pub fn is_video_asset(&self, asset_id: &str) -> bool {
        self.assets.contains_key(asset_id)
    }

    /// Ensures the decoded frame for `(stream_key, asset_id)` at `source_time`
    /// is available, returning `Some((width, height, rgba_bytes))` when a GPU
    /// texture upload is needed or `None` if that exact frame is already
    /// uploaded to `asset_id`'s texture.
    pub fn fetch_frame_if_changed(
        &mut self,
        stream_key: &str,
        asset_id: &str,
        source_time: f32,
    ) -> Result<Option<(u32, u32, &[u8])>> {
        let Some(info) = self.assets.get(asset_id).cloned() else {
            return Ok(None);
        };

        self.access_seq += 1;
        let seq = self.access_seq;

        // Evict least-recently-used stream if we hit the open-process cap.
        if !self.streams.contains_key(stream_key) && self.streams.len() >= MAX_OPEN_STREAMS {
            if let Some(evict_key) = self
                .streams
                .iter()
                .min_by_key(|(_, s)| s.last_used_seq)
                .map(|(k, _)| k.clone())
            {
                self.streams.remove(&evict_key);
            }
        }

        let fps = self.fps;
        let target_idx = (source_time.max(0.0) * fps as f32).round() as u64;
        let width = info.width;
        let height = info.height;

        let stream = self
            .streams
            .entry(stream_key.to_string())
            .or_insert_with(|| VideoStream::new(info, fps));
        stream.last_used_seq = seq;

        let (bytes, decoded_idx) = stream.frame_at(target_idx)?;
        let already_uploaded = self
            .uploaded_state
            .get(asset_id)
            .is_some_and(|(k, idx)| k == stream_key && *idx == decoded_idx);
        if already_uploaded {
            return Ok(None);
        }
        self.uploaded_state
            .insert(asset_id.to_string(), (stream_key.to_string(), decoded_idx));
        Ok(Some((width, height, bytes)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_ffprobe_output() {
        let json = r#"{
            "streams": [{ "width": 1920, "height": 1080, "duration": "12.5" }],
            "format": { "duration": "12.500000" }
        }"#;
        let info = parse_ffprobe_json(Path::new("clip.mp4"), json).unwrap();
        assert_eq!(info.width, 1920);
        assert_eq!(info.height, 1080);
        assert_eq!(info.duration_secs, Some(12.5));
    }

    #[test]
    fn swaps_dimensions_for_90_degree_display_matrix_rotation() {
        let json = r#"{
            "streams": [{
                "width": 1920,
                "height": 1080,
                "side_data_list": [{ "side_data_type": "Display Matrix", "rotation": -90 }]
            }],
            "format": { "duration": "5.0" }
        }"#;
        let info = parse_ffprobe_json(Path::new("vertical.mov"), json).unwrap();
        assert_eq!(info.width, 1080);
        assert_eq!(info.height, 1920);
        assert_eq!(info.duration_secs, Some(5.0));
    }

    #[test]
    fn swaps_dimensions_for_rotate_tag() {
        let json = r#"{
            "streams": [{
                "width": 1280,
                "height": 720,
                "tags": { "rotate": "90" }
            }]
        }"#;
        let info = parse_ffprobe_json(Path::new("phone.mp4"), json).unwrap();
        assert_eq!(info.width, 720);
        assert_eq!(info.height, 1280);
    }

    #[test]
    fn rejects_audio_only_file_without_video_stream() {
        let json = r#"{ "streams": [], "format": { "duration": "3.0" } }"#;
        let err = parse_ffprobe_json(Path::new("audio.m4a"), json).unwrap_err();
        assert!(err.to_string().contains("No video stream found"));
    }

    #[test]
    fn video_pool_evicts_lru_stream_past_cap_and_holds_eof_frame() {
        // Requires ffmpeg/ffprobe on PATH (skip gracefully only if absent).
        if Command::new("ffmpeg").arg("-version").output().is_err() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("render_vpool_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let vid_path = dir.join("tiny.mp4");

        // 0..1s red, 1..2s blue at 30 fps (60 frames total, 16x16).
        let status = Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=red:s=16x16:d=1:r=30",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=16x16:d=1:r=30",
                "-filter_complex",
                "[0:v][1:v]concat=n=2:v=1:a=0[v]",
                "-map",
                "[v]",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&vid_path)
            .status()
            .unwrap();
        assert!(status.success());

        let info = probe_video(&vid_path).unwrap();
        let mut assets = HashMap::new();
        assets.insert("v".to_string(), info);
        let mut pool = VideoPool::new(assets, 30);

        // 1. Seek near start -> red frame.
        let (_, _, px_start) = pool
            .fetch_frame_if_changed("s0", "v", 0.1)
            .unwrap()
            .expect("initial fetch should upload");
        assert!(px_start[0] > 200 && px_start[2] < 40, "expected red");

        // 2. Large forward jump (> MAX_SEQUENTIAL_SKIP = 60 frames) past EOF ->
        //    must land on the blue tail frame and hold it on subsequent EOF reads.
        let (_, _, px_eof) = pool
            .fetch_frame_if_changed("s0", "v", 5.0)
            .unwrap()
            .expect("jump past EOF should decode tail frame");
        assert!(
            px_eof[2] > 200 && px_eof[0] < 40,
            "expected blue tail frame past EOF"
        );
        assert!(
            pool.fetch_frame_if_changed("s0", "v", 6.0)
                .unwrap()
                .is_none(),
            "subsequent read past EOF should hold tail frame without re-uploading"
        );

        // 3. Backward seek to 0.5s -> red frame (fresh ffmpeg respawn).
        let (_, _, px_red_back) = pool
            .fetch_frame_if_changed("s0", "v", 0.5)
            .unwrap()
            .expect("backward seek to earlier frame should upload");
        assert!(
            px_red_back[0] > 200 && px_red_back[2] < 40,
            "expected red after backward seek"
        );

        // 4. Open more than MAX_OPEN_STREAMS distinct keys -> LRU eviction caps stream count.
        for i in 0..(MAX_OPEN_STREAMS + 3) {
            let key = format!("stream_{i}");
            let _ = pool.fetch_frame_if_changed(&key, "v", 0.2).unwrap();
            assert!(pool.streams.len() <= MAX_OPEN_STREAMS);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
