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
use crate::download::{is_http_url, validate_public_url, SafePublicResolver};
use crate::error::{RenderError, Result};
use crate::pipeline::{self, Progress, RenderOptions};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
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

/// Maximum pending webhook deliveries queued before dropping excess callbacks.
const WEBHOOK_QUEUE_CAPACITY: usize = 128;

/// Fixed worker count for asynchronous completion webhook deliveries.
const WEBHOOK_WORKERS: usize = 2;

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
    Cancelled,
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
    fn cancelled(id: String) -> Self {
        JobState {
            id,
            status: JobPhase::Cancelled,
            progress: None,
            output: None,
            error: None,
        }
    }
    fn is_terminal(&self) -> bool {
        matches!(
            self.status,
            JobPhase::Done | JobPhase::Failed | JobPhase::Cancelled
        )
    }
}

// ─── Server plumbing ──────────────────────────────────────────────────────────

struct QueueItem {
    id: String,
    spec: RenderSpec,
    tx: watch::Sender<JobState>,
    cancel: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    finalized: Arc<AtomicBool>,
    webhook_url: Option<String>,
}

#[derive(Clone)]
struct JobEntry {
    rx: watch::Receiver<JobState>,
    tx: watch::Sender<JobState>,
    cancel: Arc<AtomicBool>,
    started: Arc<AtomicBool>,
    finalized: Arc<AtomicBool>,
    webhook_url: Option<String>,
}

type Registry = Arc<Mutex<HashMap<String, JobEntry>>>;

/// Eviction schedule for finished jobs: (evict-at instant, job id), pushed by
/// workers or cancel handlers as jobs reach a terminal state and drained by
/// the janitor thread.
type ExpiryQueue = Arc<Mutex<VecDeque<(Instant, String)>>>;

struct WebhookTask {
    url: String,
    state: JobState,
    block_private_urls: bool,
}

type WebhookSender = mpsc::SyncSender<WebhookTask>;

#[derive(Clone)]
struct AppState {
    registry: Registry,
    expiry: ExpiryQueue,
    queue: mpsc::SyncSender<QueueItem>,
    webhook_tx: WebhookSender,
    shutdown: watch::Receiver<bool>,
    api_key: Option<Arc<String>>,
    allow_private_urls: bool,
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
    /// Optional Bearer API key required on `/render*` routes (`GET /healthz`
    /// remains unauthenticated).
    pub api_key: Option<String>,
    /// When `false` (default), reject private/loopback/link-local IPs in
    /// remote asset URLs, signed PUT outputs, and webhooks.
    pub allow_private_urls: bool,
    pub render: RenderOptions,
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/render", post(submit_render))
        .route("/render/{id}", get(job_status).delete(cancel_job))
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
    let (webhook_tx, webhook_rx) = mpsc::sync_channel::<WebhookTask>(WEBHOOK_QUEUE_CAPACITY);
    let webhook_rx = Arc::new(Mutex::new(webhook_rx));
    let registry: Registry = Arc::new(Mutex::new(HashMap::new()));
    let expiry: ExpiryQueue = Arc::new(Mutex::new(VecDeque::new()));
    let shutting_down = Arc::new(AtomicBool::new(false));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    let mut webhook_handles = Vec::with_capacity(WEBHOOK_WORKERS);
    for idx in 0..WEBHOOK_WORKERS {
        let rx = Arc::clone(&webhook_rx);
        let handle = std::thread::Builder::new()
            .name(format!("webhook-worker-{}", idx))
            .spawn(move || webhook_worker_loop(rx))
            .map_err(|e| RenderError::io("Failed to spawn webhook worker", e))?;
        webhook_handles.push(handle);
    }

    let workers = opts.concurrency.max(1);
    let allow_private_urls = opts.allow_private_urls;
    let api_key = opts.api_key.filter(|s| !s.is_empty()).map(Arc::new);
    let mut base_render_opts = opts.render.clone();
    base_render_opts.block_private_urls = !allow_private_urls;

    let mut worker_handles = Vec::with_capacity(workers);
    for worker_id in 0..workers {
        let queue_rx = Arc::clone(&queue_rx);
        let render_opts = base_render_opts.clone();
        let expiry = Arc::clone(&expiry);
        let webhook_tx = webhook_tx.clone();
        let shutting_down = Arc::clone(&shutting_down);
        let handle = std::thread::Builder::new()
            .name(format!("render-worker-{}", worker_id))
            .spawn(move || {
                worker_loop(
                    worker_id,
                    queue_rx,
                    render_opts,
                    expiry,
                    webhook_tx,
                    shutting_down,
                    allow_private_urls,
                )
            })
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
        expiry,
        queue: queue_tx,
        webhook_tx,
        shutdown: shutdown_rx,
        api_key,
        allow_private_urls,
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
    info!("All render workers stopped; draining pending webhooks...");
    for handle in webhook_handles {
        let _ = handle.join();
    }
    info!("All workers stopped.");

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

/// Validates server-mode constraints (remote output, SSRF IP blocking,
/// composition limits, and asset path sandboxing) and canonicalizes verified
/// bundled library paths so workers can never be shadowed by files in the
/// current working directory.
fn validate_server_spec(
    spec: &mut RenderSpec,
    allow_private_urls: bool,
) -> std::result::Result<(), String> {
    // 1. Output must be remote (and public if HTTP(S) signed PUT).
    let dest = spec.output.path();
    if !spec.output.is_remote() {
        return Err(format!(
            "Output must be a remote destination ({}); got '{}'",
            REMOTE_SCHEMES.join(", "),
            dest
        ));
    }
    if !allow_private_urls && is_http_url(dest) {
        validate_public_url(dest)?;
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

    // 3. Restrict assets to http(s) URLs (public unless opted out) or bundled
    //    files inside library/.
    let lib_root = pipeline::get_library_path();
    for (asset_id, asset) in &mut spec.assets {
        let path = asset.path();
        if is_http_url(path) {
            if !allow_private_urls {
                validate_public_url(path).map_err(|e| format!("Asset '{}': {}", asset_id, e))?;
            }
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

/// Validates an optional completion webhook URL.
fn validate_webhook_url(url: &str, allow_private_urls: bool) -> std::result::Result<(), String> {
    if !is_http_url(url) {
        return Err(format!(
            "Webhook URL '{}' must use http:// or https://",
            url
        ));
    }
    if !allow_private_urls {
        validate_public_url(url).map_err(|e| format!("Webhook URL rejected: {}", e))?;
    }
    Ok(())
}

// ─── Terminal transitions & webhooks ──────────────────────────────────────────

fn webhook_worker_loop(rx: Arc<Mutex<mpsc::Receiver<WebhookTask>>>) {
    loop {
        let task = lock_unpoisoned(&rx).recv();
        let Ok(WebhookTask {
            url,
            state,
            block_private_urls,
        }) = task
        else {
            break;
        };
        deliver_webhook(&url, &state, block_private_urls);
    }
}

/// Atomically records a job's terminal state, schedules registry eviction, and
/// enqueues an asynchronous completion webhook when configured. Guaranteed
/// to run at most once per job.
fn finalize_job(
    finalized: &AtomicBool,
    tx: &watch::Sender<JobState>,
    expiry: &ExpiryQueue,
    webhook_tx: &WebhookSender,
    webhook_url: Option<String>,
    allow_private_urls: bool,
    state: JobState,
) -> bool {
    if finalized.swap(true, Ordering::SeqCst) {
        return false;
    }
    let id = state.id.clone();
    let _ = tx.send(state.clone());
    lock_unpoisoned(expiry).push_back((Instant::now() + JOB_RETENTION, id));
    if let Some(url) = webhook_url {
        let task = WebhookTask {
            url,
            state,
            block_private_urls: !allow_private_urls,
        };
        if let Err(e) = webhook_tx.try_send(task) {
            warn!("Dropping webhook delivery (queue full or closed): {}", e);
        }
    }
    true
}

fn deliver_webhook(url: &str, state: &JobState, block_private_urls: bool) {
    if block_private_urls {
        if let Err(e) = validate_public_url(url) {
            warn!("Skipping webhook for job {}: {}", state.id, e);
            return;
        }
    }
    let Ok(payload) = serde_json::to_string(state) else {
        return;
    };

    let mut builder = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_write(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(10));
    if block_private_urls {
        builder = builder.redirects(0).resolver(SafePublicResolver);
    }
    let agent = builder.build();

    let backoffs = [Duration::from_millis(200), Duration::from_millis(800)];
    for attempt in 0..=backoffs.len() {
        let res = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("User-Agent", "render-webhook/1.0")
            .send_string(&payload);
        match res {
            Ok(resp) if (200..300).contains(&resp.status()) => {
                info!(
                    "Delivered webhook for job {} (status {})",
                    state.id,
                    resp.status()
                );
                return;
            }
            Ok(resp) => {
                warn!(
                    "Webhook for job {} returned unexpected status {} (attempt {})",
                    state.id,
                    resp.status(),
                    attempt + 1
                );
                return;
            }
            Err(ureq::Error::Status(code, _)) if (400..500).contains(&code) => {
                warn!(
                    "Webhook for job {} rejected with HTTP {} (not retrying)",
                    state.id, code
                );
                return;
            }
            Err(e) => {
                if attempt < backoffs.len() {
                    warn!(
                        "Webhook attempt {} failed for job {}: {}; retrying",
                        attempt + 1,
                        state.id,
                        e
                    );
                    std::thread::sleep(backoffs[attempt]);
                } else {
                    warn!(
                        "Webhook delivery failed permanently for job {}: {}",
                        state.id, e
                    );
                }
            }
        }
    }
}

// ─── Worker loop ──────────────────────────────────────────────────────────────

fn worker_loop(
    worker_id: usize,
    queue_rx: Arc<Mutex<mpsc::Receiver<QueueItem>>>,
    render_opts: RenderOptions,
    expiry: ExpiryQueue,
    webhook_tx: WebhookSender,
    shutting_down: Arc<AtomicBool>,
    allow_private_urls: bool,
) {
    loop {
        // Hold the lock only while waiting for the next item so other idle
        // workers can take subsequent jobs.
        let item = lock_unpoisoned(&queue_rx).recv();
        let Ok(QueueItem {
            id,
            spec,
            tx,
            cancel,
            started,
            finalized,
            webhook_url,
        }) = item
        else {
            break; // queue sender dropped: server is shutting down
        };

        // Atomically claim execution before starting; if `DELETE /render/{id}`
        // already claimed it while queued, skip cleanly without double-finalizing.
        if started.swap(true, Ordering::SeqCst) || cancel.load(Ordering::SeqCst) {
            finalize_job(
                &finalized,
                &tx,
                &expiry,
                &webhook_tx,
                webhook_url,
                allow_private_urls,
                JobState::cancelled(id),
            );
            continue;
        }

        // Jobs still queued when shutdown begins are failed, not rendered —
        // the HTTP side is already gone, so no client could collect them.
        if shutting_down.load(Ordering::SeqCst) {
            finalize_job(
                &finalized,
                &tx,
                &expiry,
                &webhook_tx,
                webhook_url,
                allow_private_urls,
                JobState::failed(id, "Server shut down before the job started".to_string()),
            );
            continue;
        }

        info!("[worker {}] starting render job {}", worker_id, id);
        let _ = tx.send(JobState::running(id.clone(), None));

        let mut job_opts = render_opts.clone();
        job_opts.cancel = Some(Arc::clone(&cancel));

        let progress_tx = tx.clone();
        let progress_id = id.clone();
        // Catch any panic from lower-level dependencies (e.g. wgpu backend) so
        // it fails the job rather than crashing the server.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pipeline::render(spec, &job_opts, &|p: Progress| {
                let _ = progress_tx.send(JobState::running(progress_id.clone(), Some(p)));
            })
        }));

        let final_state = match result {
            Ok(Ok(outcome)) => {
                info!("[worker {}] job {} done: {}", worker_id, id, outcome.output);
                pipeline::print_performance_profile(&outcome.timings);
                JobState::done(id.clone(), outcome.output)
            }
            Ok(Err(RenderError::Cancelled)) => {
                info!("[worker {}] job {} cancelled", worker_id, id);
                JobState::cancelled(id.clone())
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
        finalize_job(
            &finalized,
            &tx,
            &expiry,
            &webhook_tx,
            webhook_url,
            allow_private_urls,
            final_state,
        );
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

// ─── Auth & handlers ──────────────────────────────────────────────────────────

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[allow(clippy::result_large_err)]
fn authorize(state: &AppState, headers: &HeaderMap) -> std::result::Result<(), Response> {
    let Some(ref expected) = state.api_key else {
        return Ok(());
    };
    let provided = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "));
    if provided.is_some_and(|tok| constant_time_eq(tok.as_bytes(), expected.as_bytes())) {
        return Ok(());
    }
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    Err((
        StatusCode::UNAUTHORIZED,
        resp_headers,
        Json(serde_json::json!({ "error": "Unauthorized" })),
    )
        .into_response())
}

fn error_response(status: StatusCode, message: String) -> Response {
    (status, Json(serde_json::json!({ "error": message }))).into_response()
}

fn lookup_job(registry: &Registry, id: &str) -> Option<JobEntry> {
    lock_unpoisoned(registry).get(id).cloned()
}

#[derive(Deserialize, Default)]
struct SubmitQuery {
    webhook_url: Option<String>,
}

async fn healthz() -> impl IntoResponse {
    Json(serde_json::json!({ "status": "ok" }))
}

/// `POST /render` — accepts a render spec as JSON (or KDL with a
/// `Content-Type` containing "kdl"), validates it, and enqueues it.
/// Optional completion callback via `X-Webhook-Url` header or `?webhook_url=`.
/// Responds `202 Accepted` with the job id and `Location` header.
async fn submit_render(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<SubmitQuery>,
    body: axum::body::Bytes,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }

    let webhook_url = headers
        .get("x-webhook-url")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            query
                .webhook_url
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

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

    let spec = match pipeline::finalize_spec(spec_value) {
        Ok(s) => s,
        Err(e) => return error_response(StatusCode::BAD_REQUEST, e.to_string()),
    };

    // Run filesystem canonicalization and SSRF DNS lookups on the blocking pool
    // so slow DNS servers cannot stall Tokio async worker threads.
    let allow_private = state.allow_private_urls;
    let webhook_check = webhook_url.clone();
    let validated = tokio::task::spawn_blocking(move || {
        if let Some(ref url) = webhook_check {
            validate_webhook_url(url, allow_private)?;
        }
        let mut spec = spec;
        validate_server_spec(&mut spec, allow_private)?;
        Ok::<RenderSpec, String>(spec)
    })
    .await;

    let spec = match validated {
        Ok(Ok(s)) => s,
        Ok(Err(msg)) => return error_response(StatusCode::UNPROCESSABLE_ENTITY, msg),
        Err(e) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Validation task failed: {}", e),
            )
        }
    };

    let dest = spec.output.path().to_string();
    let id = uuid::Uuid::new_v4().to_string();
    let status_url = format!("/render/{}", id);
    let events_url = format!("/render/{}/events", id);
    let (tx, rx) = watch::channel(JobState::queued(id.clone()));
    let cancel = Arc::new(AtomicBool::new(false));
    let started = Arc::new(AtomicBool::new(false));
    let finalized = Arc::new(AtomicBool::new(false));
    lock_unpoisoned(&state.registry).insert(
        id.clone(),
        JobEntry {
            rx,
            tx: tx.clone(),
            cancel: Arc::clone(&cancel),
            started: Arc::clone(&started),
            finalized: Arc::clone(&finalized),
            webhook_url: webhook_url.clone(),
        },
    );

    match state.queue.try_send(QueueItem {
        id: id.clone(),
        spec,
        tx,
        cancel,
        started,
        finalized,
        webhook_url,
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
async fn job_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(entry) = lookup_job(&state.registry, &id) else {
        return error_response(StatusCode::NOT_FOUND, format!("Unknown job id: {}", id));
    };
    let snapshot = entry.rx.borrow().clone();
    Json(snapshot).into_response()
}

/// `DELETE /render/{id}` — cancels a queued or running job.
/// - Queued job: immediately transitions to `cancelled` and returns `200 OK`.
/// - Running job: signals cooperative cancellation and returns `202 Accepted`.
/// - Already terminal (`done`/`failed`/`cancelled`): returns `409 Conflict`.
async fn cancel_job(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(entry) = lookup_job(&state.registry, &id) else {
        return error_response(StatusCode::NOT_FOUND, format!("Unknown job id: {}", id));
    };

    if entry.rx.borrow().is_terminal() {
        return error_response(
            StatusCode::CONFLICT,
            format!("Job '{}' has already finished", id),
        );
    }

    entry.cancel.store(true, Ordering::SeqCst);

    // If no worker has started this job yet, finalize immediately as cancelled.
    if !entry.started.swap(true, Ordering::SeqCst) {
        let cancelled = JobState::cancelled(id);
        finalize_job(
            &entry.finalized,
            &entry.tx,
            &state.expiry,
            &state.webhook_tx,
            entry.webhook_url.clone(),
            state.allow_private_urls,
            cancelled.clone(),
        );
        return (StatusCode::OK, Json(cancelled)).into_response();
    }

    // Worker already started; re-check in case it just reached a terminal state.
    if entry.rx.borrow().is_terminal() {
        return error_response(
            StatusCode::CONFLICT,
            format!("Job '{}' has already finished", id),
        );
    }

    (
        StatusCode::ACCEPTED,
        Json(serde_json::json!({
            "id": id,
            "status": "cancelling",
        })),
    )
        .into_response()
}

/// `GET /render/{id}/events` — SSE stream of status updates. Emits the
/// current state immediately, then every change, and closes after the
/// terminal (`done`/`failed`/`cancelled`) event or on server shutdown.
/// Intermediate per-frame progress updates are coalesced by the watch channel
/// if the client is slower than the renderer.
async fn job_events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(resp) = authorize(&state, &headers) {
        return resp;
    }
    let Some(entry) = lookup_job(&state.registry, &id) else {
        return error_response(StatusCode::NOT_FOUND, format!("Unknown job id: {}", id));
    };
    let rx = entry.rx;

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
            Self::start_with(queue_capacity, None, false)
        }

        fn start_with(
            queue_capacity: usize,
            api_key: Option<&str>,
            allow_private_urls: bool,
        ) -> Self {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();

            let (queue_tx, queue_rx) = mpsc::sync_channel::<QueueItem>(queue_capacity);
            let (webhook_tx, webhook_rx) = mpsc::sync_channel::<WebhookTask>(16);
            let webhook_rx = Arc::new(Mutex::new(webhook_rx));
            std::thread::spawn(move || webhook_worker_loop(webhook_rx));
            let registry: Registry = Arc::new(Mutex::new(HashMap::new()));
            let expiry: ExpiryQueue = Arc::new(Mutex::new(VecDeque::new()));
            let (shutdown_tx, shutdown_rx) = watch::channel(false);

            let app = build_router(AppState {
                registry,
                expiry,
                queue: queue_tx,
                webhook_tx,
                shutdown: shutdown_rx.clone(),
                api_key: api_key.map(|s| Arc::new(s.to_string())),
                allow_private_urls,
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

        // Bundled library font + public HTTPS asset -> 202 Accepted
        let spec_ok = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({
                "font": { "type": "font", "path": "fonts/Inter-VF.ttf" },
                "bg": { "type": "image", "path": "https://93.184.216.34/bg.png" }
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

        let err = ureq::delete(&format!("{}/render/does-not-exist", srv.base_url))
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

    #[test]
    fn test_ssrf_blocks_private_asset_output_and_webhook_urls() {
        let srv = TestServer::start(4);

        // Private metadata asset URL -> 422
        let spec_meta = minimal_remote_spec(
            "s3://bucket/out.mp4",
            serde_json::json!({
                "meta": { "type": "image", "path": "http://169.254.169.254/latest/meta-data/" }
            }),
        );
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_meta)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));

        // Loopback signed PUT output URL -> 422
        let spec_put = minimal_remote_spec("http://127.0.0.1:9000/out.mp4", serde_json::json!({}));
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec_put)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));

        // Private webhook URL -> 422
        let spec_ok = minimal_remote_spec("s3://bucket/out.mp4", serde_json::json!({}));
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .set("X-Webhook-Url", "http://10.0.0.5/hook")
            .send_string(&spec_ok)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(422, _)));
    }

    #[test]
    fn test_api_key_auth_protects_render_routes_and_keeps_healthz_open() {
        let srv = TestServer::start_with(4, Some("secret-token-123"), false);
        let spec = minimal_remote_spec("s3://bucket/out.mp4", serde_json::json!({}));

        // /healthz stays open without credentials.
        let health = ureq::get(&format!("{}/healthz", srv.base_url))
            .call()
            .unwrap();
        assert_eq!(health.status(), 200);

        // Missing Authorization -> 401
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(401, _)));

        // Wrong Bearer token -> 401
        let err = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .set("Authorization", "Bearer wrong")
            .send_string(&spec)
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(401, _)));

        // Correct Bearer token -> 202
        let resp = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .set("Authorization", "Bearer secret-token-123")
            .send_string(&spec)
            .unwrap();
        assert_eq!(resp.status(), 202);
        let accepted: serde_json::Value =
            serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let id = accepted["id"].as_str().unwrap();

        // Status endpoint also requires Bearer token.
        let err = ureq::get(&format!("{}/render/{}", srv.base_url, id))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(401, _)));
        let status = ureq::get(&format!("{}/render/{}", srv.base_url, id))
            .set("Authorization", "Bearer secret-token-123")
            .call()
            .unwrap();
        assert_eq!(status.status(), 200);
    }

    /// Reads a complete HTTP/1.1 request (headers + `Content-Length` body) from
    /// a mock TCP socket so separate TCP writes for headers and body cannot
    /// truncate the payload on loopback.
    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut raw = Vec::new();
        let mut chunk = [0u8; 1024];
        let mut expected_total: Option<usize> = None;

        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    raw.extend_from_slice(&chunk[..n]);
                    if expected_total.is_none() {
                        if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                            let header_end = pos + 4;
                            let headers = String::from_utf8_lossy(&raw[..header_end]);
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    if name.trim().eq_ignore_ascii_case("content-length") {
                                        value.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            expected_total = Some(header_end + content_len);
                        }
                    }
                    if let Some(total) = expected_total {
                        if raw.len() >= total {
                            break;
                        }
                    }
                }
                Err(_) => break,
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn test_delete_cancels_queued_and_running_jobs_and_delivers_webhook() {
        use std::io::Write;
        use std::net::TcpListener;

        // Spin up a tiny local webhook receiver (with allow_private_urls=true for test).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let hook_addr = listener.local_addr().unwrap();
        let hook_handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let req = read_http_request(&mut stream);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            req
        });

        let srv = TestServer::start_with(4, None, true);
        let spec = minimal_remote_spec("s3://bucket/out.mp4", serde_json::json!({}));

        // 1. Submit queued job with webhook URL, cancel immediately -> 200 cancelled + webhook delivered.
        let resp = ureq::post(&format!(
            "{}/render?webhook_url=http://{}/done",
            srv.base_url, hook_addr
        ))
        .set("Content-Type", "application/json")
        .send_string(&spec)
        .unwrap();
        assert_eq!(resp.status(), 202);
        let accepted: serde_json::Value =
            serde_json::from_str(&resp.into_string().unwrap()).unwrap();
        let queued_id = accepted["id"].as_str().unwrap().to_string();

        let del = ureq::delete(&format!("{}/render/{}", srv.base_url, queued_id))
            .call()
            .unwrap();
        assert_eq!(del.status(), 200);
        let del_body: serde_json::Value =
            serde_json::from_str(&del.into_string().unwrap()).unwrap();
        assert_eq!(del_body["status"], "cancelled");

        // Second DELETE on already-cancelled job -> 409 Conflict.
        let err = ureq::delete(&format!("{}/render/{}", srv.base_url, queued_id))
            .call()
            .unwrap_err();
        assert!(matches!(err, ureq::Error::Status(409, _)));

        // Webhook should have received the cancelled JSON payload.
        let hook_req = hook_handle.join().unwrap();
        assert!(
            hook_req.contains(&queued_id) && hook_req.contains("\"status\":\"cancelled\""),
            "unexpected webhook payload: {}",
            hook_req
        );

        // Drain the cancelled queued item and verify its cancel flag was set.
        let item1 = srv.queue_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert!(item1.cancel.load(Ordering::SeqCst));

        // 2. Submit a second job, simulate worker claiming it (started=true), then DELETE -> 202 cancelling.
        let resp2 = ureq::post(&format!("{}/render", srv.base_url))
            .set("Content-Type", "application/json")
            .send_string(&spec)
            .unwrap();
        let accepted2: serde_json::Value =
            serde_json::from_str(&resp2.into_string().unwrap()).unwrap();
        let running_id = accepted2["id"].as_str().unwrap().to_string();
        let item2 = srv.queue_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        item2.started.store(true, Ordering::SeqCst);
        let _ = item2.tx.send(JobState::running(running_id.clone(), None));

        let del2 = ureq::delete(&format!("{}/render/{}", srv.base_url, running_id))
            .call()
            .unwrap();
        assert_eq!(del2.status(), 202);
        assert!(
            item2.cancel.load(Ordering::SeqCst),
            "DELETE should set the cooperative cancel flag for running jobs"
        );
    }

    #[test]
    fn test_worker_loop_honors_cancellation_and_webhook_retries() {
        use std::io::Write;
        use std::net::TcpListener;
        use std::sync::atomic::AtomicUsize;

        // 1. Webhook server returns 503 on first attempt, 200 on second (must retry).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_retry = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = Arc::clone(&hits);
        let retry_srv = std::thread::spawn(move || {
            for attempt in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let resp = if attempt == 0 {
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy"
                        .as_slice()
                } else {
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        .as_slice()
                };
                let _ = stream.write_all(resp);
            }
        });
        deliver_webhook(
            &format!("http://{}/hook", addr_retry),
            &JobState::done("job-retry".into(), "s3://b/o.mp4".into()),
            false,
        );
        retry_srv.join().unwrap();
        assert_eq!(
            hits.load(Ordering::SeqCst),
            2,
            "5xx webhook failure should retry and succeed on attempt 2"
        );

        // 2. Webhook server returns 400 -> must NOT retry.
        let listener_4xx = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr_4xx = listener_4xx.local_addr().unwrap();
        let hits_4xx = Arc::new(AtomicUsize::new(0));
        let hits_4xx_bg = Arc::clone(&hits_4xx);
        let srv_4xx = std::thread::spawn(move || {
            let (mut stream, _) = listener_4xx.accept().unwrap();
            let _ = read_http_request(&mut stream);
            hits_4xx_bg.fetch_add(1, Ordering::SeqCst);
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad",
            );
        });
        deliver_webhook(
            &format!("http://{}/hook", addr_4xx),
            &JobState::failed("job-400".into(), "boom".into()),
            false,
        );
        srv_4xx.join().unwrap();
        assert_eq!(hits_4xx.load(Ordering::SeqCst), 1, "4xx must not retry");

        // 3. Real worker_loop thread skips a cancelled job and emits `cancelled`.
        let (q_tx, q_rx) = mpsc::sync_channel::<QueueItem>(4);
        let (wh_tx, _wh_rx) = mpsc::sync_channel::<WebhookTask>(4);
        let expiry: ExpiryQueue = Arc::new(Mutex::new(VecDeque::new()));
        let shutting_down = Arc::new(AtomicBool::new(false));
        let worker = std::thread::spawn({
            let expiry = Arc::clone(&expiry);
            let shutting_down = Arc::clone(&shutting_down);
            move || {
                worker_loop(
                    0,
                    Arc::new(Mutex::new(q_rx)),
                    RenderOptions::default(),
                    expiry,
                    wh_tx,
                    shutting_down,
                    true,
                )
            }
        });

        let spec = pipeline::finalize_spec(
            serde_json::from_str(&minimal_remote_spec(
                "s3://bucket/out.mp4",
                serde_json::json!({}),
            ))
            .unwrap(),
        )
        .unwrap();
        let (tx, rx) = watch::channel(JobState::queued("job-cancel".into()));
        q_tx.send(QueueItem {
            id: "job-cancel".into(),
            spec,
            tx,
            cancel: Arc::new(AtomicBool::new(true)),
            started: Arc::new(AtomicBool::new(false)),
            finalized: Arc::new(AtomicBool::new(false)),
            webhook_url: None,
        })
        .unwrap();
        drop(q_tx);
        worker.join().unwrap();
        assert_eq!(rx.borrow().status, JobPhase::Cancelled);
    }
}
