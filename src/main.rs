use log::{error, LevelFilter};
use render::eval::sort_value_keyframes;
use render::pipeline::{self, RenderOptions};
use render::serve::{serve, ServeOptions};
use std::fs::File;
use std::io::Write;
use std::sync::Mutex;
use std::time::Instant;

// ─── Logging ──────────────────────────────────────────────────────────────────

/// Noisy third-party crate prefixes whose default log level is dampened to
/// `Warn` unless `RUST_LOG` explicitly raises them (or sets a global debug/trace
/// level). Without this, `wgpu_core` prints a line per GPU submission.
const QUIET_TARGETS: [&str; 6] = ["wgpu", "wgpu_core", "wgpu_hal", "naga", "ureq", "rustls"];

struct LogFilter {
    default_level: LevelFilter,
    directives: Vec<(String, LevelFilter)>,
}

impl LogFilter {
    fn from_env() -> Self {
        let raw = std::env::var("RUST_LOG").unwrap_or_default();
        Self::parse(&raw)
    }

    fn parse(spec: &str) -> Self {
        let mut default_level = LevelFilter::Info;
        let mut directives: Vec<(String, LevelFilter)> = Vec::new();
        let mut explicit_default = false;

        for part in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some((target, lvl_str)) = part.split_once('=') {
                if let Some(level) = parse_level_filter(lvl_str.trim()) {
                    directives.push((target.trim().to_string(), level));
                }
            } else if let Some(level) = parse_level_filter(part) {
                default_level = level;
                explicit_default = true;
            }
        }

        // Dampen noisy GPU/HTTP internals by default (unless the user asked
        // for debug/trace globally or explicitly configured the target).
        if !explicit_default || default_level <= LevelFilter::Info {
            for target in QUIET_TARGETS {
                if !directives.iter().any(|(t, _)| t == target) {
                    directives.push((target.to_string(), LevelFilter::Warn));
                }
            }
        }

        // Longest target prefix wins when matching.
        directives.sort_by_key(|b| std::cmp::Reverse(b.0.len()));

        Self {
            default_level,
            directives,
        }
    }

    fn max_level(&self) -> LevelFilter {
        self.directives
            .iter()
            .map(|(_, lvl)| *lvl)
            .fold(self.default_level, std::cmp::max)
    }

    fn enabled(&self, metadata: &log::Metadata) -> bool {
        let target = metadata.target();
        for (prefix, level) in &self.directives {
            if target == prefix
                || (target.starts_with(prefix.as_str()) && target[prefix.len()..].starts_with("::"))
            {
                return metadata.level() <= *level;
            }
        }
        metadata.level() <= self.default_level
    }
}

fn parse_level_filter(s: &str) -> Option<LevelFilter> {
    match s.to_ascii_lowercase().as_str() {
        "off" => Some(LevelFilter::Off),
        "error" => Some(LevelFilter::Error),
        "warn" | "warning" => Some(LevelFilter::Warn),
        "info" => Some(LevelFilter::Info),
        "debug" => Some(LevelFilter::Debug),
        "trace" => Some(LevelFilter::Trace),
        _ => None,
    }
}

struct DualLogger {
    file: Mutex<Option<File>>,
    filter: std::sync::OnceLock<LogFilter>,
}

impl DualLogger {
    fn filter(&self) -> &LogFilter {
        self.filter.get_or_init(LogFilter::from_env)
    }
}

impl log::Log for DualLogger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.filter().enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            let msg = format!("[{}] {}", record.level(), record.args());
            // Route human-readable logs to stderr so stdout stays clean for
            // machine-readable outputs (`--emit-json`, `mux://` asset IDs).
            eprintln!("{}", msg);
            if let Ok(mut file_guard) = self.file.lock() {
                if let Some(ref mut file) = *file_guard {
                    let _ = writeln!(file, "{}", msg);
                }
            }
        }
    }

    fn flush(&self) {
        let _ = std::io::stderr().flush();
        if let Ok(mut file_guard) = self.file.lock() {
            if let Some(ref mut file) = *file_guard {
                let _ = file.flush();
            }
        }
    }
}

static LOGGER: DualLogger = DualLogger {
    file: Mutex::new(None),
    filter: std::sync::OnceLock::new(),
};

// ─── CLI argument parsing ─────────────────────────────────────────────────────

#[derive(clap::Parser, Debug)]
#[command(
    name = "render",
    version,
    about = "Headless GPU-accelerated video rendering engine"
)]
struct Opts {
    #[command(subcommand)]
    command: Option<Command>,

    /// Path to the JSON render specification
    #[arg(short = 'i', long = "input")]
    input: Option<std::path::PathBuf>,

    /// Positional fallback for input path if -i/--input is not provided
    positional_input: Option<std::path::PathBuf>,

    /// Directory to output debug frames and logs
    #[arg(long = "debug")]
    debug: Option<std::path::PathBuf>,

    /// Include directories for WGSL shaders
    #[arg(short = 'I', long = "include", global = true)]
    include_paths: Vec<std::path::PathBuf>,

    /// Override the output path in the spec
    #[arg(short = 'o', long = "output")]
    output: Option<String>,

    /// Override the composition width
    #[arg(long = "width")]
    width: Option<String>,

    /// Override the composition height
    #[arg(long = "height")]
    height: Option<String>,

    /// Override the composition fps
    #[arg(long = "fps")]
    fps: Option<String>,

    /// Override the composition duration
    #[arg(long = "duration")]
    duration: Option<String>,

    /// AWS Access Key ID override
    #[arg(long = "aws-key", global = true)]
    aws_key: Option<String>,

    /// AWS Secret Access Key override
    #[arg(long = "aws-secret", global = true)]
    aws_secret: Option<String>,

    /// GCS Access Key ID override
    #[arg(long = "gcs-key", global = true)]
    gcs_key: Option<String>,

    /// GCS Secret Access Key override
    #[arg(long = "gcs-secret", global = true)]
    gcs_secret: Option<String>,

    /// Mux API token ID override (for mux:// outputs)
    #[arg(long = "mux-token-id", global = true)]
    mux_token_id: Option<String>,

    /// Mux API token secret override (for mux:// outputs)
    #[arg(long = "mux-token-secret", global = true)]
    mux_token_secret: Option<String>,

    /// Set an arbitrary override in key=value format
    #[arg(long = "set")]
    set: Vec<String>,

    /// Print the resolved spec as JSON (after KDL transpilation and overrides)
    /// and exit without rendering. Useful for inspecting what a `.kdl` compiles to.
    #[arg(long = "emit-json")]
    emit_json: bool,

    /// Render still-image outputs at this timeline timestamp (in seconds) instead of 0.0
    #[arg(long = "at")]
    at: Option<f32>,

    /// Watch the spec and referenced local shaders/assets and re-render on save
    #[arg(long = "watch")]
    watch: bool,
}

#[derive(clap::Subcommand, Debug)]
enum Command {
    /// Start an HTTP server that accepts render specs and processes them as
    /// background jobs, uploading outputs to remote destinations (s3://, gs://,
    /// mux://, or signed http(s) PUT URLs). Job status is available by polling
    /// GET /render/{id} or streaming GET /render/{id}/events (SSE).
    Serve {
        /// Address to bind
        #[arg(long, default_value = "127.0.0.1")]
        host: String,

        /// Port to listen on
        #[arg(long, default_value_t = 8080)]
        port: u16,

        /// Number of concurrent render workers (renders are GPU-bound; keep small)
        #[arg(long, default_value_t = 1)]
        concurrency: usize,

        /// Maximum number of queued jobs before new submissions get 503
        #[arg(long, default_value_t = 64)]
        queue_capacity: usize,

        /// Require `Authorization: Bearer <key>` on `/render*` routes (env: RENDER_API_KEY)
        #[arg(long)]
        api_key: Option<String>,

        /// Allow private/loopback/link-local IP URLs in remote assets, uploads, and webhooks
        #[arg(long)]
        allow_private_urls: bool,
    },

    /// List built-in (and -I/--include) effects and transitions with their
    /// naga-reflected parameter names, WGSL types, and defaults.
    Shaders {
        /// Emit machine-readable JSON instead of a human-readable table
        #[arg(long)]
        json: bool,
    },
}

// ─── Debug directory resolution ───────────────────────────────────────────────

/// Computes a unique run directory name under `debug_dir` based on the spec
/// filename, e.g. `spec_json_render_0001/`.
fn resolve_debug_run_dir(
    debug_dir: &std::path::Path,
    spec_path: &std::path::Path,
) -> std::path::PathBuf {
    let spec_file_name = spec_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("spec")
        .replace('.', "_");

    let mut counter = 1;
    loop {
        let folder_name = format!("{}_render_{:04}", spec_file_name, counter);
        let path = debug_dir.join(folder_name);
        if !path.exists() {
            return path;
        }
        counter += 1;
    }
}

/// Creates the debug directory structure and wires up the file logger.
fn setup_logging(run_dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(run_dir.join("frames"))?;
    let log_file = File::create(run_dir.join("logs.txt"))?;
    if let Ok(mut file_guard) = LOGGER.file.lock() {
        *file_guard = Some(log_file);
    }
    Ok(())
}

/// Flushes and detaches the debug log file.
fn teardown_file_logging() {
    log::logger().flush();
    if let Ok(mut file_guard) = LOGGER.file.lock() {
        *file_guard = None;
    }
}

// ─── Main ─────────────────────────────────────────────────────────────────────

fn main() {
    use clap::Parser;
    let opts = Opts::parse();

    let max_level = LOGGER.filter().max_level();
    let _ = log::set_logger(&LOGGER).map(|()| log::set_max_level(max_level));

    if let Some(at) = opts.at {
        if !at.is_finite() || at < 0.0 {
            eprintln!("Error: --at must be a finite non-negative timestamp, got: {at}");
            std::process::exit(1);
        }
    }

    let render_options = RenderOptions {
        include_paths: opts.include_paths.clone(),
        aws_key: opts.aws_key.clone(),
        aws_secret: opts.aws_secret.clone(),
        gcs_key: opts.gcs_key.clone(),
        gcs_secret: opts.gcs_secret.clone(),
        mux_token_id: opts.mux_token_id.clone(),
        mux_token_secret: opts.mux_token_secret.clone(),
        debug_run_dir: None,
        still_time: opts.at.unwrap_or(0.0),
        block_private_urls: false,
        cancel: None,
    };

    match opts.command {
        Some(Command::Serve {
            host,
            port,
            concurrency,
            queue_capacity,
            api_key,
            allow_private_urls,
        }) => {
            let api_key = api_key.or_else(|| {
                std::env::var("RENDER_API_KEY")
                    .ok()
                    .filter(|s| !s.is_empty())
            });
            if let Err(e) = serve(ServeOptions {
                host,
                port,
                concurrency,
                queue_capacity,
                api_key,
                allow_private_urls,
                render: render_options,
            }) {
                error!("{}", e);
                std::process::exit(1);
            }
            return;
        }
        Some(Command::Shaders { json }) => {
            run_list_shaders(&render_options.include_paths, json);
            return;
        }
        None => {}
    }

    run_cli(opts, render_options);
}

fn run_list_shaders(include_paths: &[std::path::PathBuf], as_json: bool) {
    let entries = match pipeline::list_shaders(include_paths) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Error listing shaders: {}", e);
            std::process::exit(1);
        }
    };

    if as_json {
        match serde_json::to_string_pretty(&entries) {
            Ok(out) => println!("{}", out),
            Err(e) => {
                eprintln!("Failed to serialize shader catalog: {}", e);
                std::process::exit(1);
            }
        }
        return;
    }

    for kind in ["effect", "transition"] {
        let label = if kind == "effect" {
            "Effects"
        } else {
            "Transitions"
        };
        let group: Vec<_> = entries.iter().filter(|e| e.kind == kind).collect();
        println!("{} ({}):", label, group.len());
        for entry in group {
            let params_str = if entry.params.is_empty() {
                "-".to_string()
            } else {
                entry
                    .params
                    .iter()
                    .map(|p| match p.default {
                        Some(d) => format!("{}: {} = {}", p.name, p.wgsl_type, d),
                        None => format!("{}: {}", p.name, p.wgsl_type),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            println!("  {:<22} {}", entry.id, params_str);
        }
        println!();
    }
}

/// Collects CLI override flags into `(dotted_path, value)` pairs.
fn collect_overrides(opts: &Opts) -> Vec<(String, String)> {
    let mut overrides = Vec::new();
    if let Some(ref val) = opts.output {
        overrides.push(("output".to_string(), val.clone()));
    }
    if let Some(ref val) = opts.width {
        overrides.push(("composition.width".to_string(), val.clone()));
    }
    if let Some(ref val) = opts.height {
        overrides.push(("composition.height".to_string(), val.clone()));
    }
    if let Some(ref val) = opts.fps {
        overrides.push(("composition.fps".to_string(), val.clone()));
    }
    if let Some(ref val) = opts.duration {
        overrides.push(("composition.duration".to_string(), val.clone()));
    }
    for kv in &opts.set {
        if let Some(pos) = kv.find('=') {
            overrides.push((kv[..pos].to_string(), kv[pos + 1..].to_string()));
        } else {
            eprintln!(
                "Error: Invalid format for --set, expected key=value, got: {}",
                kv
            );
            std::process::exit(1);
        }
    }
    overrides
}

struct RenderPassResult {
    watch_paths: Vec<std::path::PathBuf>,
    outcome: std::result::Result<(), String>,
}

/// Runs one render pass, returning both the resolved local file paths to watch
/// in `--watch` mode (even when rendering fails after spec parse, e.g. on a
/// WGSL syntax error) and the pass outcome.
fn execute_render_pass(
    spec_path: &std::path::Path,
    overrides: &[(String, String)],
    debug_dir: Option<&std::path::Path>,
    emit_json: bool,
    base_options: &RenderOptions,
) -> RenderPassResult {
    let start_time = Instant::now();
    let mut render_options = base_options.clone();
    let mut watch_paths = vec![spec_path.to_path_buf()];
    watch_paths.extend(render_options.include_paths.iter().cloned());

    let run_dir_path = debug_dir.map(|d| resolve_debug_run_dir(d, spec_path));
    if let Some(ref run_dir) = run_dir_path {
        if let Err(e) = setup_logging(run_dir) {
            return RenderPassResult {
                watch_paths,
                outcome: Err(format!(
                    "Error setting up debug directory {:?}: {}",
                    run_dir, e
                )),
            };
        }
    }
    render_options.debug_run_dir = run_dir_path;

    let spec_start = Instant::now();
    let mut spec_value = match pipeline::load_spec_file(spec_path) {
        Ok(v) => v,
        Err(e) => {
            teardown_file_logging();
            return RenderPassResult {
                watch_paths,
                outcome: Err(e.to_string()),
            };
        }
    };

    for (path, val) in overrides {
        let path = if path == "output" && spec_value.get("output").is_some_and(|o| o.is_object()) {
            "output.path"
        } else {
            path.as_str()
        };
        if let Err(e) = pipeline::apply_override(&mut spec_value, path, val) {
            teardown_file_logging();
            return RenderPassResult {
                watch_paths,
                outcome: Err(format!(
                    "Error applying override ({} = {}): {}",
                    path, val, e
                )),
            };
        }
    }

    if emit_json {
        sort_value_keyframes(&mut spec_value);
        let outcome = match serde_json::to_string_pretty(&spec_value) {
            Ok(json) => {
                println!("{}", json);
                Ok(())
            }
            Err(e) => Err(format!("Failed to serialize spec: {}", e)),
        };
        teardown_file_logging();
        return RenderPassResult {
            watch_paths,
            outcome,
        };
    }

    let spec = match pipeline::finalize_spec(spec_value) {
        Ok(s) => s,
        Err(e) => {
            teardown_file_logging();
            return RenderPassResult {
                watch_paths,
                outcome: Err(e.to_string()),
            };
        }
    };
    let spec_load_dur = spec_start.elapsed();

    for asset in spec.assets.values() {
        let p = asset.path();
        if !render::download::is_http_url(p) {
            watch_paths.push(pipeline::resolve_asset_path(p));
        }
    }

    let dest_is_mux = spec.output.is_mux();
    let result = pipeline::render(spec, &render_options, &|_| {});

    let outcome = match result {
        Ok(outcome) => {
            if dest_is_mux {
                println!("{}", outcome.output);
            }
            let mut timings = outcome.timings;
            timings.total = start_time.elapsed();
            timings.spec_load = Some(spec_load_dur);
            pipeline::print_performance_profile(&timings);
            Ok(())
        }
        Err(e) => Err(format!(
            "Render failed after {:?}: {}",
            start_time.elapsed(),
            e
        )),
    };
    teardown_file_logging();
    RenderPassResult {
        watch_paths,
        outcome,
    }
}

fn snapshot_mtimes(
    paths: &[std::path::PathBuf],
) -> Vec<(std::path::PathBuf, Option<std::time::SystemTime>)> {
    let mut expanded = Vec::new();
    for p in paths {
        if p.is_dir() {
            if let Ok(entries) = std::fs::read_dir(p) {
                for entry in entries.flatten() {
                    expanded.push(entry.path());
                }
            }
        } else {
            expanded.push(p.clone());
        }
    }
    expanded.sort();
    expanded.dedup();
    expanded
        .into_iter()
        .map(|p| {
            let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok();
            (p, mtime)
        })
        .collect()
}

/// One-shot or `--watch` CLI render.
fn run_cli(opts: Opts, render_options: RenderOptions) {
    let spec_path = opts
        .input
        .clone()
        .or_else(|| opts.positional_input.clone())
        .unwrap_or_else(|| {
            eprintln!(
                "Error: Missing input spec file path. Use -i/--input or pass as a positional argument."
            );
            std::process::exit(1);
        });

    let overrides = collect_overrides(&opts);

    if !opts.watch {
        let pass = execute_render_pass(
            &spec_path,
            &overrides,
            opts.debug.as_deref(),
            opts.emit_json,
            &render_options,
        );
        if let Err(e) = pass.outcome {
            error!("{}", e);
            std::process::exit(1);
        }
        return;
    }

    let initial = execute_render_pass(
        &spec_path,
        &overrides,
        opts.debug.as_deref(),
        opts.emit_json,
        &render_options,
    );
    if let Err(e) = initial.outcome {
        error!("{}", e);
    }
    let mut watch_paths = initial.watch_paths;

    let mut last_snapshot = snapshot_mtimes(&watch_paths);
    eprintln!(
        "[INFO] Watching {} path(s) for changes (Ctrl-C to stop)...",
        last_snapshot.len()
    );

    loop {
        std::thread::sleep(std::time::Duration::from_millis(250));
        let current = snapshot_mtimes(&watch_paths);
        if current != last_snapshot {
            eprintln!("[INFO] Change detected, re-rendering...");
            let pass = execute_render_pass(
                &spec_path,
                &overrides,
                opts.debug.as_deref(),
                opts.emit_json,
                &render_options,
            );
            watch_paths = pass.watch_paths;
            if let Err(e) = pass.outcome {
                error!("{}", e);
            }
            last_snapshot = snapshot_mtimes(&watch_paths);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_mtimes_detects_directory_file_updates() {
        let dir = std::env::temp_dir().join(format!("render_watch_{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("shader.wgsl");
        std::fs::write(&file, "v1").unwrap();

        let before = snapshot_mtimes(std::slice::from_ref(&dir));
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].0, file);

        // Add a second file in the watched directory; snapshot must differ.
        let file2 = dir.join("extra.wgsl");
        std::fs::write(&file2, "v2").unwrap();
        let after = snapshot_mtimes(std::slice::from_ref(&dir));
        assert_ne!(before, after);
        assert_eq!(after.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
