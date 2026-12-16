//! HTTP server mode (`render serve`).
//!
//! Exposes the render pipeline over HTTP as an asynchronous job API. Renders
//! are long-running, GPU-bound, blocking work, so requests never wait for a
//! render: `POST /render` validates the spec, enqueues a job, and returns a
//! job id immediately. Clients then either poll `GET /render/{id}` or
//! subscribe to `GET /render/{id}/events` for a Server-Sent Events stream of
//! status updates (queued → running w/ per-frame progress → done/failed).
//!
//! Outputs must be remote destinations (`s3://`, `gs://`, `mux://`, or a
//! signed `http(s)://` PUT URL) — the server never streams rendered bytes
//! back over the response, it reports where the output landed. Local asset
//! paths are restricted to files inside the bundled `library/` directory so
//! untrusted requests cannot read arbitrary host files.
//!
//! Concurrency model: the axum/tokio side only shuffles small JSON payloads;
//! actual rendering happens on a fixed pool of OS worker threads fed by a
//! bounded queue (`--concurrency`, `--queue-capacity`). Worker panics are
//! caught and surfaced as failed jobs rather than killing the server.
//!
//! Finished (done/failed) jobs stay queryable for [`JOB_RETENTION`] and are
//! then evicted by a janitor thread; without eviction the registry would grow
//! for the life of the server. Eviction never interrupts a live SSE stream —
//! subscribers hold their own clone of the job's watch channel.
//!
//! Lock-poisoning policy: all shared mutexes are accessed via
//! `lock_unpoisoned`, which recovers a poisoned lock instead of giving up.
//! See its doc comment for why this is sound here.

use crate::config::{RenderSpec, REMOTE_SCHEMES};
use crate::error::{RenderError, Result};
use crate::pipeline::{self, Progress, RenderOptions};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use log::{error, info, warn};
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path as FsPath, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// How long a finished (done/failed) job's status remains queryable before
/// the janitor evicts it from the registry.
const JOB_RETENTION: Duration = Duration::from_secs(15 * 60);

/// How often the janitor sweeps for expired jobs.
const JANITOR_SWEEP_INTERVAL: Duration = Duration::from_secs(60);

/// Server-mode composition safety caps (reject extreme dimensions or frame
/// counts with 422 before allocating GPU textures or spinning up workers).
const MAX_SERVER_DIMENSION: u32 = 7680; // 8K
const MAX_SERVER_FPS: u32 = 120;
const MAX_SERVER_DURATION_SECS: f32 = 3600.0; // 1 hour
const MAX_SERVER_FRAMES: u64 = 180_000;

// ─── Job state ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum JobPhase {
    Queued,
    Running,
    Done,
    Failed,
}

/// A snapshot of a job's status, broadcast identically to both `GET /render/{id}`
/// pollers and `GET /render/{id}/events` SSE subscribers.
#[derive(Clone, Debug, Serialize)]
pub struct JobState {
    pub id: String,
    pub status: JobPhase,
    /// Pipeline stage detail while `status == running`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<Progress>,
    /// Final output location once `status == done`: the remote URI, or the
    /// Mux asset id for `mux://` destinations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl JobState {
    fn queued(id: String) -> Self {
        JobState {
            id,
            status: JobPhase::Queued,
            progress: None,
            output: None,
            error: None,
        }
    }
    fn running(id: String, progress: Option<Progress>) -> Self {
        JobState {
            id,
            status: JobPhase::Running,
            progress,
            output: None,
            error: None,
        }
    }
    fn done(id: String, output: String) -> Self {
        JobState {
            id,
            status: JobPhase::Done,
            progress: None,
            output: Some(output),
            error: None,
        }
    }
    fn failed(id: String, error: String) -> Self {
        JobState {
            id,
            status: JobPhase::Failed,
            progress: None,
            output: None,
            error: Some(error),
        }
    }
    fn is_terminal(&self) -> bool {
        matches!(self.status, JobPhase::Done | JobPhase::Failed)
    }
}

// ─── Server plumbing ──────────────────────────────────────────────────────────

struct QueueItem {
    id: String,
    spec: RenderSpec,
    tx: watch::Sender<JobState>,
}

type Registry = Arc<Mutex<HashMap<String, watch::Receiver<JobState>>>>;

/// Eviction schedule for finished jobs: (evict-at instant, job id), pushed by
/// workers as jobs reach a terminal state and drained by the janitor thread.
type ExpiryQueue = Arc<Mutex<VecDeque<(Instant, String)>>>;

#[derive(Clone)]
struct AppState {
    registry: Registry,
    queue: mpsc::SyncSender<QueueItem>,
    shutdown: watch::Receiver<bool>,
}

/// Locks a shared mutex, recovering it if a panicking thread poisoned it.
///
/// Every operation performed under these locks is a single, panic-free map or
/// queue insert/remove, so a poisoned lock never guards half-mutated data —
/// the contents are still valid. The alternatives are all worse: propagating
/// the poison would permanently disable eviction (janitor), kill a worker, or
/// turn every status request into a 500 for the life of the server.
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct ServeOptions {
    pub host: String,
    pub port: u16,
    /// Number of render worker threads. Renders are GPU-bound; keep this
    /// small (1–2) unless VRAM is plentiful.
    pub concurrency: usize,
    /// Maximum number of queued (not yet running) jobs before POST /render
    /// returns 503.
    pub queue_capacity: usize,
    pub render: RenderOptions,
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/render", post(submit_render))
        .route("/render/{id}", get(job_status))
        .route("/render/{id}/events", get(job_events))
        .route("/healthz", get(healthz))
        .with_state(state)
}

/// Starts the HTTP server and blocks until shutdown (Ctrl-C / SIGTERM).
///
/// Shutdown order: signal shutdown (which closes active SSE streams so HTTP
/// drains promptly and marks queued jobs as failed), stop accepting new
/// connections, drop the runtime/queue sender, then join worker threads so any
/// in-flight render runs to completion and cleans up its temp files / ffmpeg
/// children before exit.
pub fn serve(opts: ServeOptions) -> Result<()> {
    let (queue_tx, queue_rx) = mpsc::sync_channel::<QueueItem>(opts.queue_capacity.max(1));
    let queue_rx = Arc::new(Mutex::new(queue_rx));
    let registry: Registry = Arc::new(Mutex::new(HashMap::new()));
    let expiry: ExpiryQueue = Arc::new(Mutex::new(VecDeque::new()));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let workers = opts.concurrency.max(1);
    let mut worker_handles = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let queue_rx = Arc::clone(&queue_rx);
        let render_opts = opts.render.clone();
        let expiry = Arc::clone(&expiry);
        let shutting_down = Arc::clone(&shutting_down);
        let handle = std::thread::Builder::new()
            .name(format!("render-worker-{}", worker_id))
            .spawn(move || worker_loop(worker_id, queue_rx, render_opts, expiry, shutting_down))
            .map_err(|e| RenderError::io("Failed to spawn render worker", e))?;
        worker_handles.push(handle);
    }

    {
        let registry = Arc::clone(&registry);
        let expiry = Arc::clone(&expiry);
        // Detached daemon: sleeps between sweeps and dies with the process.
        std::thread::Builder::new()
            .name("job-janitor".to_string())
            .spawn(move || janitor_loop(registry, expiry))
            .map_err(|e| RenderError::io("Failed to spawn job janitor", e))?;
    }

    let app = build_router(AppState {
        registry,
        queue: queue_tx,
        shutdown: shutdown_rx,
    });

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| RenderError::io("Failed to start tokio runtime", e))?;

    let signal_flag = Arc::clone(&shutting_down);
    let serve_result = rt.block_on(async move {
        let addr = format!("{}:{}", opts.host, opts.port);
        let listener = tokio::net::TcpListener::bind(&addr)
            .await
            .map_err(|e| RenderError::io(format!("Failed to bind {}", addr), e))?;
        info!(
            "render serve listening on http://{} ({} render worker{}, queue capacity {})",
            addr,
            workers,
            if workers == 1 { "" } else { "s" },
            opts.queue_capacity.max(1),
        );
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_signal(signal_flag, shutdown_tx))
            .await
            .map_err(|e| RenderError::Server(format!("Server error: {}", e)))
    });

    // Ensure shutdown flag is set even if serve exited with an error before
    // the signal fired, then drop the runtime (and the last queue sender) so
    // worker loops exit once in-flight renders finish.
    shutting_down.store(true, Ordering::SeqCst);
    drop(rt);

    info!("Waiting for in-flight renders to finish...");
    for handle in worker_handles {
        let _ = handle.join();
    }
    info!("All render workers stopped.");

    serve_result
}

/// Evicts finished jobs from the registry once their retention lapses.
fn janitor_loop(registry: Registry, expiry: ExpiryQueue) {
    loop {
        std::thread::sleep(JANITOR_SWEEP_INTERVAL);
        let now = Instant::now();
        let mut due = Vec::new();
        {
            let mut queue = lock_unpoisoned(&expiry);
            while queue.front().is_some_and(|(evict_at, _)| *evict_at <= now) {
                due.push(queue.pop_front().expect("front checked above").1);
            }
        }
        if !due.is_empty() {
            let mut registry = lock_unpoisoned(&registry);
            for id in &due {
                registry.remove(id);
            }
            info!("Evicted {} finished job(s) from the registry", due.len());
        }
    }
}

async fn shutdown_signal(shutting_down: Arc<AtomicBool>, shutdown_tx: watch::Sender<bool>) {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    info!("Shutdown signal received, stopping server...");
    // Fail not-yet-started queued jobs and close active SSE streams so HTTP
    // draining does not stall waiting on long-lived SSE connections.
    shutting_down.store(true, Ordering::SeqCst);
    let _ = shutdown_tx.send(true);
}

// ─── Server-mode spec guardrails ──────────────────────────────────────────────

/// Resolves a non-HTTP asset path against `library/`, ensuring it stays
/// strictly within the canonicalized library root (preventing arbitrary host
/// filesystem reads and `..` path traversal).
fn resolve_bundled_library_asset(raw_path: &str, lib_root: &FsPath) -> Option<PathBuf> {
    let p = FsPath::new(raw_path);
    if p.is_absolute() {
        return None;
    }
    if p.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return None;
    }

    let canon_lib = std::fs::canonicalize(lib_root).ok()?;
    let mut candidates = vec![lib_root.join(p)];
    if let Some(stripped) = raw_path.strip_prefix("library/") {
        candidates.push(lib_root.join(stripped));
    }
    if let Some(stripped) = raw_path.strip_prefix("fonts/") {
        candidates.push(lib_root.join("fonts").join(stripped));
    }

    for candidate in candidates {
        if let Ok(canon) = std::fs::canonicalize(&candidate) {
            if canon.starts_with(&canon_lib) && canon.is_file() {
                return Some(canon);
            }
        }
    }
    None
}

/// Validates server-mode constraints (remote output, composition limits, and
/// asset path sandboxing) and canonicalizes verified bundled library paths so
/// workers can never be shadowed by files in the current working directory.
fn validate_server_spec(spec: &mut RenderSpec) -> std::result::Result<(), String> {
    // 1. Output must be remote.
    let dest = spec.output.path();
    if !spec.output.is_remote() {
        return Err(format!(
            "Output must be a remote destination ({}); got '{}'",
            REMOTE_SCHEMES.join(", "),
            dest
        ));
    }

    // 2. Enforce composition resource limits.
    let comp = &spec.composition;
    if comp.width > MAX_SERVER_DIMENSION || comp.height > MAX_SERVER_DIMENSION {
        return Err(format!(
            "Composition dimensions {}x{} exceed server maximum {}x{}",
            comp.width, comp.height, MAX_SERVER_DIMENSION, MAX_SERVER_DIMENSION
        ));
    }
    if comp.fps > MAX_SERVER_FPS {
        return Err(format!(
            "Composition fps {} exceeds server maximum {}",
            comp.fps, MAX_SERVER_FPS
        ));
    }
    if comp.duration > MAX_SERVER_DURATION_SECS {
        return Err(format!(
            "Composition duration {:.1}s exceeds server maximum {:.0}s",
            comp.duration, MAX_SERVER_DURATION_SECS
        ));
    }
    let total_frames = ((comp.duration as f64) * (comp.fps as f64)).ceil() as u64;
    if total_frames > MAX_SERVER_FRAMES {
        return Err(format!(
            "Composition total frames ({}) exceeds server maximum ({})",
            total_frames, MAX_SERVER_FRAMES
        ));
    }

    // 3. Restrict assets to http(s) URLs or bundled files inside library/.
    let lib_root = pipeline::get_library_path();
    for (asset_id, asset) in &mut spec.assets {
        let path = asset.path();
        if path.starts_with("http://") || path.starts_with("https://") {
            continue;
        }
        match resolve_bundled_library_asset(path, &lib_root) {
            Some(canon) => {
                *asset.path_mut() = canon.to_string_lossy().into_owned();
            }
            None => {
                return Err(format!(
                    "Asset '{}' path '{}' is not permitted in server mode: only http(s):// URLs or bundled library/ assets are allowed",
                    asset_id, path
                ));
            }
        }
    }

    Ok(())
}

// ─── Worker loop ──────────────────────────────────────────────────────────────

fn worker_loop(
    worker_id: usize,
    queue_rx: Arc<Mutex<mpsc::Receiver<QueueItem>>>,
    render_opts: RenderOptions,
    expiry: ExpiryQueue,
    shutting_down: Arc<AtomicBool>,
) {
    loop {
        // Hold the lock only while waiting for the next item so other idle
        // workers can take subsequent jobs.
        let item = lock_unpoisoned(&queue_rx).recv();
        let Ok(QueueItem { id, spec, tx }) = item else {
            break; // queue sender dropped: server is shutting down
        };

        // Jobs still queued when shutdown begins are failed, not rendered —
        // the HTTP side is already gone, so no client could collect them.
        if shutting_down.load(Ordering::SeqCst) {
            let _ = tx.send(JobState::failed(
                id,
                "Server shut down before the job started".to_string(),
            ));
            continue;
        }

        info!("[worker {}] starting render job {}", worker_id, id);
        let _ = tx.send(JobState::running(id.clone(), None));

        let progress_tx = tx.clone();
        let progress_id = id.clone();
        // Catch any panic from lower-level dependencies (e.g. wgpu backend) so
        // it fails the job rather than crashing the server.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pipeline::render(spec, &render_opts, &|p: Progress| {
                let _ = progress_tx.send(JobState::running(progress_id.clone(), Some(p)));
            })
        }));

        let final_state = match result {
            Ok(Ok(outcome)) => {
                info!("[worker {}] job {} done: {}", worker_id, id, outcome.output);
                pipeline::print_performance_profile(&outcome.timings);
                JobState::done(id.clone(), outcome.output)
            }
            Ok(Err(e)) => {
                error!("[worker {}] job {} failed: {}", worker_id, id, e);
                JobState::failed(id.clone(), e.to_string())
            }
            Err(panic) => {
                let msg = panic_message(panic);
                error!("[worker {}] job {} panicked: {}", worker_id, id, msg);
                // The panic may have left this thread's cached GPU device in
                // an unusable state; force the next job to re-initialise.
                pipeline::invalidate_gpu_cache();
                JobState::failed(id.clone(), format!("render panicked: {}", msg))
            }
        };
        let _ = tx.send(final_state);

        // Schedule this job's registry entry for eviction once its retention
        // lapses; every queued job passes through here exactly once.
        lock_unpoisoned(&expiry).push_back((Instant::now() + JOB_RETENTION, id));
    }
}

fn panic_message(panic: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = panic.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = panic.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic".to_string()
    }
}

// ─── Handlers ─────────────────────────────────────────────────────────────────

fn error_response(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

fn lookup_job(registry: &Registry, id: &str) -> Option<watch::Receiver<JobState>> {
    lock_unpoisoned(registry).get(id).cloned()
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

/// `POST /render` — accepts a render spec as JSON (or KDL with a
/// `Content-Type` containing "kdl"), validates it, and enqueues it.
/// Responds `202 Accepted` with the job id and `Location` header.
async fn submit_render(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json");

    let src = match std::str::from_utf8(&body) {
        Ok(s) => s,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "Spec body is not valid UTF-8".into(),
            )
        }
    };
    let spec_value = match pipeline::spec_json_from_str(src, content_type.contains("kdl")) {
        Ok(v) => v,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let mut spec = match pipeline::finalize_spec(spec_value) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e.to_string()),
    };

    if let Err(msg) = validate_server_spec(&mut spec) {
        return error_response(StatusCode::UNPROCESSABLE_ENTITY, msg);
    }

    let dest = spec.output.path().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let status_url = format!("/render/{}", id);
    let events_url = format!("/render/{}/events", id);
    let (tx, rx) = watch::channel(JobState::queued(id.clone()));
    lock_unpoisoned(&state.registry).insert(id.clone(), rx);

    match state.queue.try_send(QueueItem {
        id: id.clone(),
        spec,
        tx,
    }) {
        Ok(()) => {
            info!("Queued render job {} (output: {})", id, dest);
            let mut resp_headers = HeaderMap::new();
            if let Ok(loc) = HeaderValue::from_str(&status_url) {
                resp_headers.insert(header::LOCATION, loc);
            }
            (
                StatusCode::ACCEPTED,
                resp_headers,
                Json(serde_json::json!({
                    "id": id,
                    "status": "queued",
                    "status_url": status_url,
                    "events_url": events_url,
                })),
            )
                .into_response()
        }
        Err(mpsc::TrySendError::Full(_)) => {
            lock_unpoisoned(&state.registry).remove(&id);
            warn!("Render queue full, rejecting job");
            let mut resp_headers = HeaderMap::new();
            resp_headers.insert(header::RETRY_AFTER, HeaderValue::from_static("5"));
            (
                StatusCode::SERVICE_UNAVAILABLE,
                resp_headers,
                Json(serde_json::json!({ "error": "Render queue is full, retry later" })),
            )
                .into_response()
        }
        Err(mpsc::TrySendError::Disconnected(_)) => {
            lock_unpoisoned(&state.registry).remove(&id);
            error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Render workers are not running".into(),
            )
        }
    }
}

/// `GET /render/{id}` — current job status snapshot.
async fn job_status(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(rx) = lookup_job(&state.registry, &id) else {
        return error_response(StatusCode::NOT_FOUND, format!("Unknown job id: {}", id));
    };
    let snapshot = rx.borrow().clone();
    Json(snapshot).into_response()
}

/// `GET /render/{id}/events` — SSE stream of status updates. Emits the
/// current state immediately, then every change, and closes after the
/// terminal (done/failed) event or on server shutdown. Intermediate per-frame
/// progress updates are coalesced by the watch channel if the client is slower
/// than the renderer.
async fn job_events(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let Some(rx) = lookup_job(&state.registry, &id) else {
        return error_response(StatusCode::NOT_FOUND, format!("Unknown job id: {}", id));
    };

    struct StreamState {
        rx: watch::Receiver<JobState>,
        shutdown: watch::Receiver<bool>,
        first: bool,
        ended: bool,
    }

    let stream = futures_util::stream::unfold(
        StreamState {
            rx,
            shutdown: state.shutdown.clone(),
            first: true,
            ended: false,
        },
        |mut st| async move {
            if st.ended {
                return None;
            }
            if !st.first {
                if *st.shutdown.borrow() {
                    return None;
                }
                tokio::select! {
                    res = st.rx.changed() => {
                        if res.is_err() {
                            // Sender dropped without a terminal state; close cleanly.
                            return None;
                        }
                    }
                    _ = st.shutdown.changed() => {
                        // Server is shutting down; close stream promptly so HTTP drains.
                        return None;
                    }
                }
            }
            st.first = false;
            let snapshot = st.rx.borrow_and_update().clone();
            st.ended = snapshot.is_terminal();
            let event = Event::default()
                .event("status")
                .json_data(&snapshot)
                .unwrap_or_else(|_| Event::default().event("status").data("{}"));
            Some((Ok::<Event, std::convert::Infallible>(event), st))
        },
    );

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    struct TestServer {
        base_url: String,
        queue_rx: mpsc::Receiver<QueueItem>,
        shutdown_tx: watch::Sender<bool>,
        _rt: tokio::runtime::Runtime,
    }

    impl TestServer {
        fn start(queue_capacity: usize) -> Self {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();

            let (queue_tx, queue_rx) = mpsc::sync_channel::<QueueItem>(queue_capacity);
            let registry: Registry = Arc::new(Mutex::new(HashMap::new()));
            let (shutdown_tx, shutdown_rx) = watch::channel(false);

            let app = build_router(AppState {
                registry,
                queue: queue_tx,
                shutdown: shutdown_rx.clone(),
            });

            let addr = rt.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let mut sd = shutdown_rx;
                tokio::spawn(async move {
                    let _ = axum::serve(listener, app)
                        .with_graceful_shutdown(async move {
                            while !*sd.borrow() {
                                if sd.changed().await.is_err() {
                                    break;
                                }
                            }
                        })
                        .await;
                });
                addr
            });

            Self {
                base_url: format!("http://{}", addr),
                queue_rx,
                shutdown_tx,
                _rt: rt,
            }
        }
    }

    fn minimal_remote_spec(output: &str, assets: serde_json::Value) -> String {
        serde_json::json!({
            "version": "1.0",
            "output": output,
            "composition": { "width": 640, "height": 360, "fps": 30, "duration": 2.0 },
            "assets": assets,
            "tracks": [{
                "id": "bg",
                "clips": [{
                    "id": "c1",
                    "type": "solid",
                    "duration": 2.0,
                    "solid_params": { "color": [0.1, 0.2, 0.3, 1.0] }
                }]
            }]
        })
        .to_string()
    }

    #[test]
    fn test_healthz() {
        let srv = TestServer::start(4);
        let resp = ureq::get(&format!("{}/healthz", srv.base_url))
            .call()
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body: serde_json::Value = serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        assert_eq!(body["status"], "ok");
    }

    #[test]
    fn test_submit_invalid_json_and_kdl_returns_400() {
        let srv = TestServer::start(4);

        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string("{not valid json")
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(400, _)));

        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/kdl")
            .send_string("composition { broken")
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(400, _)));
    }

    #[test]
    fn test_submit_local_output_returns_422() {
        let srv = TestServer::start(4);
        let spec = minimal_remote_spec("local_out.mp4", serde_json::json!({}));

        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap_err();
        match err {
            ureq::Error::Status(code, resp) => {
                assert_eq!(code, 422);
                assert!(resp.into_string().unwrap().contains("remote destination"));
            }
            other => panic!("expected 422, got {:?}", other),
        }
    }

    #[test]
    fn test_submit_asset_sandboxing() {
        let srv = TestServer::start(4);

        // Absolute path -> 422
        let spec_abs = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({ "leak": { "type": "image", "path": "/etc/hosts" } }),
        );
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_abs)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));

        // Path traversal -> 422
        let spec_trav = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({ "leak": { "type": "font", "path": "library/../Cargo.toml" } }),
        );
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_trav)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));

        // Local repo file outside library/ -> 422
        let spec_local = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({ "leak": { "type": "image", "path": "Cargo.toml" } }),
        );
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_local)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));

        // Bundled library font + HTTPS asset -> 202 Accepted
        let spec_ok = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({
                "font": { "type": "font", "path": "fonts/Inter-VF.ttf" },
                "bg": { "type": "image", "path": "https://example.com/bg.png" }
            }),
        );
        let resp = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_ok)
            .unwrap();
        assert_eq!(resp.status(), 202);
        // Verify queued spec canonicalized the bundled font inside library/.
        let item = srv.queue_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let font_path = item.spec.assets.get("font").unwrap().path();
        assert!(
            FsPath::new(font_path).is_absolute() && font_path.ends_with("Inter-VF.ttf"),
            "expected canonicalized library path, got {}",
            font_path
        );
    }

    #[test]
    fn test_submit_oversized_composition_returns_422() {
        let srv = TestServer::start(4);
        let mut spec: serde_json::Value =
            serde_json::from_str(&minimal_remote_spec("s3://b/o.mp4", serde_json::json!({})))
                .unwrap();
        spec["composition"]["width"] = serde_json::json!(16384);

        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec.to_string())
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));
    }

    #[test]
    fn test_unknown_job_returns_404() {
        let srv = TestServer::start(4);
        let err = ureq::get(&format!("{}/render/does-not-exist", srv.base_url))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(404, _)));

        let err = ureq::get(&format!("{}/render/does-not-exist/events", srv.base_url))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(404, _)));
    }

    #[test]
    fn test_submit_poll_and_sse_lifecycle() {
        let srv = TestServer::start(4);
        let spec = minimal_remote_spec("s3://bucket/final.mp4", serde_json::json!({}));

        let resp = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap();
        assert_eq!(resp.status(), 202);
        let location = resp.header("Location").unwrap().to_string();
        let accepted: serde_json::Value =
            serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let id = accepted["id"].as_str().unwrap().to_string();
        assert_eq!(location, format!("/render/{}", id));

        // Poll GET /render/{id} while queued.
        let poll = ureq::get(&format!("{}{}", srv.base_url, location))
            .call()
            .unwrap();
        assert_eq!(poll.status(), 200);
        let status_json: serde_json::Value =
            serde_json::from_str(&poll.into_string().unwrap()).unwrap();
        assert_eq!(status_json["id"], id);
        assert_eq!(status_json["status"], "queued");

        // Drive state transitions from a background thread while reading SSE.
        let item = srv.queue_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        let driver = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            let _ = item.tx.send(JobState::running(
                item.id.clone(),
                Some(Progress::Rendering {
                    frame: 1,
                    total_frames: 60,
                }),
            ));
            std::thread::sleep(Duration::from_millis(50));
            let _ = item
                .tx
                .send(JobState::done(item.id, "s3://bucket/final.mp4".into()));
        });

        let sse_resp = ureq::get(&format!("{}/render/{}/events", srv.base_url, id))
            .call()
            .unwrap();
        assert_eq!(sse_resp.status(), 200);
        let mut body = String::new();
        sse_resp.into_reader().read_to_string(&mut body).unwrap();
        driver.join().unwrap();

        assert!(
            body.contains("event: status"),
            "missing event type: {}",
            body
        );
        assert!(body.contains(&id), "SSE payload missing job id: {}", body);
        assert!(
            body.contains("\"status\":\"done\""),
            "missing done event: {}",
            body
        );
        assert!(
            body.contains("\"output\":\"s3://bucket/final.mp4\""),
            "missing output: {}",
            body
        );
    }

    #[test]
    fn test_queue_full_returns_503_with_retry_after() {
        let srv = TestServer::start(1);
        let spec = minimal_remote_spec("s3://bucket/out.mp4", serde_json::json!({}));

        let first = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap();
        assert_eq!(first.status(), 202);

        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap_err();
        match err {
            ureq::Error::Status(code, resp) => {
                assert_eq!(code, 503);
                assert_eq!(resp.header("Retry-After"), Some("5"));
            }
            other => panic!("expected 503, got {:?}", other),
        }
    }

    #[test]
    fn test_shutdown_closes_active_sse_stream() {
        let srv = TestServer::start(4);
        let spec = minimal_remote_spec("s3://bucket/out.mp4", serde_json::json!({}));

        let resp = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap();
        let accepted: serde_json::Value =
            serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let id = accepted["id"].as_str().unwrap().to_string();

        // Keep the QueueItem alive so the watch sender does NOT drop.
        let _held_item = srv.queue_rx.recv_timeout(Duration::from_secs(1)).unwrap();

        let sse_url = format!("{}/render/{}/events", srv.base_url, id);
        let sse_handle = std::thread::spawn(move || {
            let resp = ureq::AgentBuilder::new()
                .timeout_read(Duration::from_secs(3))
                .build()
                .get(&sse_url)
                .call()
                .unwrap();
            let mut body = String::new();
            resp.into_reader().read_to_string(&mut body).unwrap();
            body
        });

        // Give the client a moment to connect and receive the initial queued event,
        // then fire shutdown.
        std::thread::sleep(Duration::from_millis(80));
        let _ = srv.shutdown_tx.send(true);

        let body = sse_handle.join().expect("SSE thread should finish cleanly");
        assert!(body.contains("\"status\":\"queued\""), "got body: {}", body);
    }
}
