//! `--serve` mode: a persistent worker that keeps the OCR engines loaded.
//!
//! Protocol v1 is one JSON request per stdin line and one JSON response per
//! stdout line (flushed immediately):
//!
//! ```text
//! {"id":"j1","input":"/abs/path","output":"/abs/path","tier":"small","threads":4,"text_only":false}
//! {"id":"j1","ok":true,"code":0,"out":"/abs/path.md","message":null,"elapsed_ms":1234,"load_ms":3100}
//! ```
//!
//! Protocol v2 keeps those requests and adds a `hello` handshake and an
//! `ocr_page` request whose line is followed by exactly `width * height * 3`
//! raw RGB bytes:
//!
//! ```text
//! {"id":"h1","op":"hello","protocol":2}
//! {"id":"h1","ok":true,"code":0,"protocol":2,"capabilities":["raw_rgb","concurrent"],...}
//! {"id":"p1","op":"ocr_page","width":1654,"height":2339,"pixfmt":"rgb8","tier":"small","timings":true}
//! <1654*2339*3 bytes of row-major RGB>
//! {"id":"p1","ok":true,"code":0,"text":"...","elapsed_ms":1270,"engine":"...","timings_ms":{"preprocess":18.2,"det":41.7,"rec":1120.4,"post":2.9,"ocr":1183.8,"total":1186.7}}
//! ```
//!
//! `timings_ms` is opt-in per `ocr_page` request. `preprocess`/`det`/`rec` are
//! `null` on a backend that does not expose its internals (MNN reports only
//! `ocr`, the whole-call wall time). `post` is caller-side filtering, layout
//! and output; `total` is `ocr + post`.
//!
//! Responses are correlated by `id` and may arrive out of order: `ocr_page`
//! requests run on a bounded worker pool. Path requests keep v1 behaviour and
//! run one at a time on a dedicated lane, so old clients still see their
//! responses in request order.
//!
//! `elapsed_ms` is the conversion wall time; `load_ms` is present only when
//! this request also built the cached engine (the first request for a
//! tier/models-dir/threads combination), so a warm request's `elapsed_ms`
//! excludes model loading.
//!
//! Requests are handled independently: a failed conversion becomes an
//! `ok=false` response and never ends the loop, and a panic is caught and
//! reported as a conversion failure. A malformed or oversized frame is
//! reported and skipped; only a truncated frame or stdin I/O error ends the
//! loop, after the queued work drains. EOF on stdin ends the loop normally.

use std::any::Any;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, StdinLock, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[cfg(unix)]
use std::os::unix::io::AsRawFd;

use anydoc::ocr::{self, EngineChoice, OcrError, OcrOptions, Tier};
use anydoc::serve_protocol::{self, PROTOCOL_VERSION, PageRequest, RESYNC_LIMIT_BYTES, Want};
use anydoc::{ConvertError, Format};

/// One resolved serve request: protocol fields plus the process-wide model
/// directory override taken from the command line.
pub(crate) struct ServeRequest {
    /// Input file or directory.
    pub input: PathBuf,
    /// Output file, or root directory for a directory input.
    pub output: PathBuf,
    /// OCR model tier.
    pub tier: Tier,
    /// OCR backend preference for this request.
    pub engine: EngineChoice,
    /// Worker threads; `0` means every logical core.
    pub threads: usize,
    /// MNN engine count override; `None` uses the env/auto default.
    pub mnn_parallel: Option<usize>,
    /// Keep repeated heads/footers instead of stripping them.
    pub keep_furniture: bool,
    /// Keep page/column breaks as paragraph boundaries.
    pub no_merge_cross_page: bool,

    /// Keep standalone page numbers instead of stripping them.
    pub keep_page_numbers: bool,
    /// Never run OCR for this request.
    pub text_only: bool,
    /// Log per-page OCR stage timings.
    pub timing: bool,
    /// Model directory override; `None` uses the default lookup.
    pub models_dir: Option<PathBuf>,
    /// DPI used when a PDF page has to be rendered before OCR. `None` keeps
    /// the environment/default (150).
    pub dpi: Option<f32>,
    /// Directory for embedded images extracted from the document. `None`
    /// keeps the alt-only rendering (no files are written).
    pub attachments: Option<PathBuf>,
}

/// A request line as it arrives on stdin, before validation.
#[derive(Debug, Deserialize)]
struct RawRequest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default)]
    tier: Option<String>,
    /// `auto`, `mnn` or `qppocr`; omitted means the serve default.
    #[serde(default)]
    engine: Option<String>,
    #[serde(default)]
    threads: Option<usize>,
    /// Independent MNN recognition engines; omitted means the serve default.
    #[serde(default)]
    mnn_engines: Option<usize>,
    /// Keep repeated heads/footers instead of stripping them.
    #[serde(default)]
    keep_furniture: Option<bool>,
    /// Keep standalone page numbers instead of stripping them.
    #[serde(default)]
    keep_page_numbers: Option<bool>,
    #[serde(default)]
    no_merge_cross_page: Option<bool>,
    #[serde(default)]
    text_only: Option<bool>,
    /// Render DPI for scanned PDF pages; omitted keeps the default (150).
    #[serde(default)]
    dpi: Option<f32>,
    #[serde(default)]
    attachments: Option<String>,
}

/// One response line.
#[derive(Debug, Serialize)]
struct Response {
    id: Option<String>,
    ok: bool,
    code: u8,
    out: Option<String>,
    message: Option<String>,
    /// Conversion wall time in milliseconds.
    elapsed_ms: u64,
    /// Model load paid by this request; omitted when the engine was already warm.
    #[serde(skip_serializing_if = "Option::is_none")]
    load_ms: Option<u64>,
    /// Backend that actually served the request (`mnn`, `qppocr`, ...), when
    /// the conversion built or reused an OCR engine. Additive field.
    #[serde(skip_serializing_if = "Option::is_none")]
    engine: Option<String>,
}

impl Response {
    fn success(
        id: Option<String>,
        out: PathBuf,
        elapsed_ms: u64,
        load_ms: Option<u64>,
        engine: Option<String>,
    ) -> Self {
        Self {
            id,
            ok: true,
            code: 0,
            out: Some(out.display().to_string()),
            message: None,
            elapsed_ms,
            load_ms,
            engine,
        }
    }

    fn failure(id: Option<String>, code: u8, message: String) -> Self {
        Self {
            id,
            ok: false,
            code,
            out: None,
            message: Some(message),
            elapsed_ms: 0,
            load_ms: None,
            engine: None,
        }
    }

    fn failure_timed(
        id: Option<String>,
        code: u8,
        message: String,
        elapsed_ms: u64,
        load_ms: Option<u64>,
    ) -> Self {
        Self { elapsed_ms, load_ms, ..Self::failure(id, code, message) }
    }
}

/// Why a serve request could not be completed.
pub(crate) enum RunError {
    /// The request was usable but the input could not be converted.
    Convert(ConvertError),
    /// The request itself was unusable (missing input, empty directory, ...).
    Usage(String),
}

impl RunError {
    /// Exit/response code: 2 for usage, 1/3 for conversion failures.
    pub(crate) fn code(&self) -> u8 {
        match self {
            RunError::Usage(_) => 2,
            RunError::Convert(error) => error_code(error),
        }
    }
}

impl From<ConvertError> for RunError {
    fn from(error: ConvertError) -> Self {
        RunError::Convert(error)
    }
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Usage(message) => f.write_str(message),
            RunError::Convert(error) => write!(f, "{error}"),
        }
    }
}

/// Process-wide limits, resolved before any model load. qppocr's thread pool
/// is process-wide and fixed at first use, so serve picks one thread budget
/// instead of multiplying `max_inflight` by each request's `threads`.
struct ServeConfig {
    models_dir: Option<PathBuf>,
    /// Backend preference for requests that do not name one.
    engine: EngineChoice,
    /// Maximum `ocr_page` requests in flight (also the worker count).
    max_inflight: usize,
    /// Thread budget handed to the OCR engine.
    threads: usize,
    /// MNN engine count from the environment; `None` means auto.
    mnn_parallel: Option<usize>,
    /// Total bytes allowed in queued or running frames.
    memory_budget: usize,
    /// Largest accepted frame; the smaller of `MAX_FRAME_BYTES` and memory.
    frame_limit: u64,
}

impl ServeConfig {
    fn from_env(models_dir: Option<PathBuf>, engine: EngineChoice) -> Self {
        let max_inflight = env_usize("ANYDOC_SERVE_MAX_INFLIGHT").unwrap_or(4).clamp(1, 8);
        let cores = std::thread::available_parallelism().map(|count| count.get()).unwrap_or(4);
        let base = OcrOptions::from_env();
        let threads = if base.threads > 0 { base.threads } else { cores }.clamp(1, 16);
        let memory_mb = env_usize("ANYDOC_SERVE_MEMORY_MB").unwrap_or(256).clamp(16, 4096);
        let memory_budget = memory_mb * 1024 * 1024;
        let frame_limit = serve_protocol::MAX_FRAME_BYTES.min(memory_budget as u64);
        let mnn_parallel = OcrOptions::from_env().mnn_parallel;
        Self { models_dir, engine, max_inflight, threads, mnn_parallel, memory_budget, frame_limit }
    }

    fn ocr_options(&self, tier: Tier, min_confidence: f32) -> OcrOptions {
        let mut options = OcrOptions::from_env();
        options.tier = tier;
        options.engine = self.engine;
        options.threads = self.threads;
        options.mnn_parallel = self.mnn_parallel;
        options.min_confidence = min_confidence;
        if let Some(dir) = &self.models_dir {
            options.models_dir = Some(dir.clone());
        }
        options
    }
}

fn env_usize(name: &str) -> Option<usize> {
    std::env::var(name).ok()?.trim().parse().ok()
}

type SharedWriter = Arc<Mutex<std::io::BufWriter<Box<dyn Write + Send>>>>;

/// Returns the writer for protocol responses.
///
/// Some native libraries (MNN) print diagnostics with plain `printf`, which
/// goes to fd 1 asynchronously. Move fd 1 to stderr for the whole serve
/// process and keep a duplicate of the original stdout for JSON responses, so
/// a library print can never corrupt a response line.
pub(crate) fn response_writer() -> Box<dyn Write + Send> {
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        unsafe {
            let fd = libc::dup(libc::STDOUT_FILENO);
            if fd >= 0 && libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) >= 0 {
                return Box::new(std::fs::File::from_raw_fd(fd));
            }
            if fd >= 0 {
                libc::close(fd);
            }
        }
    }
    Box::new(std::io::stdout())
}

/// Serializes and flushes one response line. Returns `false` when stdout is
/// gone; workers then stop taking new tasks.
fn write_json<T: Serialize>(writer: &SharedWriter, value: &T) -> bool {
    let encoded = match serde_json::to_string(value) {
        Ok(encoded) => encoded,
        Err(error) => {
            eprintln!("anydoc: encoding response: {error}");
            return false;
        }
    };
    let mut out = match writer.lock() {
        Ok(out) => out,
        Err(poisoned) => poisoned.into_inner(),
    };
    writeln!(*out, "{encoded}").and_then(|()| out.flush()).is_ok()
}

/// Bounded in-flight gate for `ocr_page` requests.
struct Semaphore {
    available: Mutex<usize>,
    condvar: Condvar,
}

impl Semaphore {
    fn new(permits: usize) -> Arc<Self> {
        Arc::new(Self { available: Mutex::new(permits), condvar: Condvar::new() })
    }

    fn acquire(self: &Arc<Self>) -> Permit {
        let mut available = self.available.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *available == 0 {
            available =
                self.condvar.wait(available).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *available -= 1;
        drop(available);
        Permit { semaphore: Arc::clone(self) }
    }
}

/// Releases one permit when dropped (normally by the finished task).
struct Permit {
    semaphore: Arc<Semaphore>,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut available =
            self.semaphore.available.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *available += 1;
        self.semaphore.condvar.notify_one();
    }
}

/// Caps the total bytes held by queued/running frames. The reader acquires
/// before allocating, so a slow engine pushes back on the client instead of
/// growing memory without bound.
struct ByteBudget {
    capacity: usize,
    used: Mutex<usize>,
    condvar: Condvar,
}

impl ByteBudget {
    fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self { capacity, used: Mutex::new(0), condvar: Condvar::new() })
    }

    fn acquire(self: &Arc<Self>, bytes: usize) -> BudgetGuard {
        let mut used = self.used.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        while *used + bytes > self.capacity {
            used = self.condvar.wait(used).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        *used += bytes;
        drop(used);
        BudgetGuard { budget: Arc::clone(self), bytes }
    }
}

/// Releases its bytes back to the budget when the task finishes.
struct BudgetGuard {
    budget: Arc<ByteBudget>,
    bytes: usize,
}

impl Drop for BudgetGuard {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        *used = used.saturating_sub(self.bytes);
        self.budget.condvar.notify_all();
    }
}

/// Work handed from the reader thread to a worker.
enum Task {
    Page { request: PageRequest, pixels: Vec<u8>, _permit: Permit, _budget: BudgetGuard },
    Path(RawRequest),
}

/// A FIFO with a close flag. Workers drain what is queued after `close`, so
/// responses for requests already accepted are never dropped.
struct TaskQueue {
    state: Mutex<QueueState>,
    condvar: Condvar,
}

struct QueueState {
    tasks: VecDeque<Task>,
    closed: bool,
}

impl TaskQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(QueueState { tasks: VecDeque::new(), closed: false }),
            condvar: Condvar::new(),
        })
    }

    fn push(&self, task: Task) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return;
        }
        state.tasks.push_back(task);
        drop(state);
        self.condvar.notify_one();
    }

    fn pop(&self) -> Option<Task> {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(task) = state.tasks.pop_front() {
                return Some(task);
            }
            if state.closed {
                return None;
            }
            state = self.condvar.wait(state).unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.closed = true;
        drop(state);
        self.condvar.notify_all();
    }
}

fn spawn_worker(
    config: Arc<ServeConfig>,
    queue: Arc<TaskQueue>,
    writer: SharedWriter,
    broken: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while let Some(task) = queue.pop() {
            // After stdout breaks there is nobody to answer; drop the work so
            // its permit and memory budget are released promptly.
            if broken.load(Ordering::Relaxed) {
                continue;
            }
            let ok = match task {
                Task::Page { request, pixels, _permit, _budget } => {
                    handle_page(&config, request, &pixels, &writer)
                }
                Task::Path(raw) => {
                    let response = handle_raw(raw, &config);
                    write_json(&writer, &response)
                }
            };
            if !ok {
                broken.store(true, Ordering::Relaxed);
            }
        }
    })
}

/// Runs the serve loop until stdin reaches EOF.
pub(crate) fn run(models_dir: Option<PathBuf>, engine: EngineChoice) -> ExitCode {
    let config = Arc::new(ServeConfig::from_env(models_dir, engine));
    let writer: SharedWriter = Arc::new(Mutex::new(std::io::BufWriter::new(response_writer())));
    let broken = Arc::new(AtomicBool::new(false));
    let page_queue = TaskQueue::new();
    let path_queue = TaskQueue::new();
    let permits = Semaphore::new(config.max_inflight);
    let budget = ByteBudget::new(config.memory_budget);

    let mut workers = Vec::with_capacity(config.max_inflight + 1);
    for _ in 0..config.max_inflight {
        workers.push(spawn_worker(
            Arc::clone(&config),
            Arc::clone(&page_queue),
            Arc::clone(&writer),
            Arc::clone(&broken),
        ));
    }
    // Path requests keep their v1 ordering by running on one lane.
    workers.push(spawn_worker(
        Arc::clone(&config),
        Arc::clone(&path_queue),
        Arc::clone(&writer),
        Arc::clone(&broken),
    ));

    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("anydoc: reading stdin: {error}");
                break;
            }
        }
        if broken.load(Ordering::Relaxed) {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(error) => {
                let response = json!({
                    "id": null,
                    "ok": false,
                    "code": 2,
                    "message": format!("invalid request JSON: {error}"),
                    "elapsed_ms": 0,
                });
                if !write_json(&writer, &response) {
                    break;
                }
                continue;
            }
        };
        match value.get("op").and_then(Value::as_str) {
            Some("hello") => {
                let response = hello_response(&value, &config);
                if !write_json(&writer, &response) {
                    break;
                }
            }
            Some("ocr_page") => {
                if !read_page_request(
                    &mut reader,
                    value,
                    &config,
                    &writer,
                    &permits,
                    &budget,
                    &page_queue,
                    &broken,
                ) {
                    break;
                }
            }
            Some(other) => {
                let response = json!({
                    "id": value.get("id").cloned().unwrap_or(Value::Null),
                    "ok": false,
                    "code": 2,
                    "message": format!(
                        "unknown op `{other}` (hello|ocr_page, or omit op for a path request)"
                    ),
                    "elapsed_ms": 0,
                });
                if !write_json(&writer, &response) {
                    break;
                }
            }
            None => match serde_json::from_value::<RawRequest>(value) {
                Ok(raw) => path_queue.push(Task::Path(raw)),
                Err(error) => {
                    let response = json!({
                        "id": null,
                        "ok": false,
                        "code": 2,
                        "message": format!("invalid request JSON: {error}"),
                        "elapsed_ms": 0,
                    });
                    if !write_json(&writer, &response) {
                        break;
                    }
                }
            },
        }
    }

    page_queue.close();
    path_queue.close();
    for worker in workers {
        let _ = worker.join();
    }
    if let Ok(mut out) = writer.lock() {
        let _ = out.flush();
    }
    ExitCode::SUCCESS
}

/// Builds the `hello` reply. `max_inflight` and `threads` are process limits:
/// a client may ask for less and is expected to self-limit, but the server
/// cannot add workers mid-process.
fn hello_response(request: &Value, config: &ServeConfig) -> Value {
    json!({
        "id": request.get("id").cloned().unwrap_or(Value::Null),
        "ok": true,
        "code": 0,
        "protocol": PROTOCOL_VERSION,
        "capabilities": serve_protocol::CAPABILITIES,
        // Older drafts called this field `features`; keep both spellings so
        // clients written against either name negotiate the same set.
        "features": serve_protocol::CAPABILITIES,
        "pixfmt": serve_protocol::PIXFMTS,
        "max_inflight": config.max_inflight,
        "threads": config.threads,
        "memory_bytes": config.memory_budget,
        "max_frame_bytes": config.frame_limit,
        "engine": "anydoc",
        // Backend preference in effect for requests that omit `engine`.
        "ocr_engine": config.engine.to_string(),
        "build": option_env!("ANYDOC_BUILD_ID").unwrap_or("dev"),
        "elapsed_ms": 0,
    })
}

/// Reads the frame that follows an `ocr_page` line and queues the task.
///
/// Returns `false` only when the stream can no longer be trusted (truncated
/// frame, oversized frame past the resync ceiling, or broken stdout).
#[allow(clippy::too_many_arguments)]
fn read_page_request<R: FrameStream>(
    reader: &mut R,
    value: Value,
    config: &ServeConfig,
    writer: &SharedWriter,
    permits: &Arc<Semaphore>,
    budget: &Arc<ByteBudget>,
    queue: &Arc<TaskQueue>,
    broken: &AtomicBool,
) -> bool {
    let request: PageRequest = match serde_json::from_value(value) {
        Ok(request) => request,
        Err(error) => {
            let response = PageResponse::failure(
                None,
                2,
                format!("invalid ocr_page request: {error}"),
                0,
                None,
                "none".to_string(),
                config.threads,
            );
            return write_json(writer, &response);
        }
    };
    let id = request.id.clone();
    let Some(frame_bytes) = request.frame_bytes() else {
        let response = PageResponse::failure(
            id,
            2,
            format!(
                "invalid frame size {}x{} (both dimensions must be non-zero)",
                request.width, request.height
            ),
            0,
            None,
            "none".to_string(),
            config.threads,
        );
        return write_json(writer, &response);
    };
    if frame_bytes > config.frame_limit {
        let message = format!(
            "frame of {frame_bytes} bytes ({}x{} rgb8) exceeds the {} byte limit",
            request.width, request.height, config.frame_limit
        );
        if frame_bytes > RESYNC_LIMIT_BYTES {
            let response = PageResponse::failure(
                id,
                2,
                format!("{message}; too large to resynchronize, stopping"),
                0,
                None,
                "none".to_string(),
                config.threads,
            );
            write_json(writer, &response);
            return false;
        }
        if let Err(error) = discard_frame(reader, frame_bytes) {
            let response = PageResponse::failure(
                id,
                1,
                format!("short frame while discarding {frame_bytes} bytes: {error}"),
                0,
                None,
                "none".to_string(),
                config.threads,
            );
            write_json(writer, &response);
            return false;
        }
        skip_frame_separator(reader);
        let response =
            PageResponse::failure(id, 2, message, 0, None, "none".to_string(), config.threads);
        return write_json(writer, &response);
    }

    let permit = permits.acquire();
    let guard = budget.acquire(frame_bytes as usize);
    let mut pixels = vec![0u8; frame_bytes as usize];
    if let Err(error) = reader.read_exact(&mut pixels) {
        drop(guard);
        drop(permit);
        let response = PageResponse::failure(
            id,
            1,
            format!("truncated frame: expected {frame_bytes} bytes: {error}"),
            0,
            None,
            "none".to_string(),
            config.threads,
        );
        write_json(writer, &response);
        return false;
    }
    skip_frame_separator(reader);
    if broken.load(Ordering::Relaxed) {
        return false;
    }
    queue.push(Task::Page { request, pixels, _permit: permit, _budget: guard });
    true
}

/// Input stream for raw frames: can inspect already-buffered bytes and ask
/// whether the OS has more data without blocking.
trait FrameStream: BufRead {
    /// Bytes already sitting in the buffer; never touches the OS.
    fn buffered(&self) -> &[u8];

    /// Whether more input is available right now. This is a zero-timeout
    /// readiness probe, not a read.
    fn readable(&self) -> bool;
}

impl FrameStream for BufReader<StdinLock<'_>> {
    fn buffered(&self) -> &[u8] {
        self.buffer()
    }

    fn readable(&self) -> bool {
        #[cfg(unix)]
        {
            stdin_readable(self.get_ref().as_raw_fd())
        }
        #[cfg(not(unix))]
        {
            false
        }
    }
}

#[cfg(test)]
impl FrameStream for BufReader<std::io::Cursor<Vec<u8>>> {
    fn buffered(&self) -> &[u8] {
        self.buffer()
    }

    fn readable(&self) -> bool {
        true
    }
}

/// Zero-timeout `poll(2)` on stdin. Returns `false` on any error: a missed
/// separator only costs an extra empty line, which the request loop skips.
#[cfg(unix)]
fn stdin_readable(fd: std::os::unix::io::RawFd) -> bool {
    let mut descriptor = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
        if ready > 0 {
            return true;
        }
        if ready == 0 {
            return false;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return false;
        }
    }
}

/// Consumes a single optional line terminator between a frame and the next
/// NDJSON request. Both `...bytes\n{...}` and `...bytes{...}` are accepted.
///
/// The probe must never block: a client may send exactly `W*H*3` bytes and
/// then wait for this page's response, with no next request and no newline
/// in flight. If nothing is buffered and stdin is not readable, return and
/// process the page; a late separator is consumed as an empty line later.
fn skip_frame_separator<R: FrameStream>(reader: &mut R) {
    let buffered = !reader.buffered().is_empty();
    if !buffered && !reader.readable() {
        return;
    }
    let skip = match reader.fill_buf() {
        Ok(buffer) if buffer.starts_with(b"\r\n") => Some(2),
        Ok(buffer) if buffer.first() == Some(&b'\n') => Some(1),
        _ => None,
    };
    if let Some(bytes) = skip {
        reader.consume(bytes);
    }
}

/// Reads and drops `bytes` of frame data so the next request line parses.
fn discard_frame<R: Read>(reader: &mut R, bytes: u64) -> std::io::Result<()> {
    let mut scratch = [0u8; 64 * 1024];
    let mut left = bytes;
    while left > 0 {
        let chunk = left.min(scratch.len() as u64) as usize;
        reader.read_exact(&mut scratch[..chunk])?;
        left -= chunk as u64;
    }
    Ok(())
}

/// One `ocr_page` response.
#[derive(Debug, Serialize)]
struct PageResponse {
    id: Option<String>,
    ok: bool,
    code: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    out: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
    elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    load_ms: Option<u64>,
    engine: String,
    /// Thread budget actually in effect (not the request's advisory value).
    threads: usize,
    /// Per-stage OCR timings; only when the request asked for `timings`.
    #[serde(rename = "timings_ms", skip_serializing_if = "Option::is_none")]
    timings_ms: Option<ocr::StageTimings>,
}

impl PageResponse {
    fn failure(
        id: Option<String>,
        code: u8,
        message: String,
        elapsed_ms: u64,
        load_ms: Option<u64>,
        engine: String,
        threads: usize,
    ) -> Self {
        Self {
            id,
            ok: false,
            code,
            text: None,
            out: None,
            message: Some(message),
            elapsed_ms,
            load_ms,
            engine,
            threads,
            timings_ms: None,
        }
    }
}

struct PageOutcome {
    text: Option<String>,
    out: Option<String>,
    load_ms: Option<u64>,
    engine: String,
    timings: Option<ocr::StageTimings>,
}

struct PageFailure {
    code: u8,
    message: String,
    load_ms: Option<u64>,
    engine: String,
}

/// Runs one raw page and isolates panics from the worker loop.
fn handle_page(
    config: &ServeConfig,
    request: PageRequest,
    pixels: &[u8],
    writer: &SharedWriter,
) -> bool {
    let id = request.id.clone();
    let threads = config.threads;
    let started = Instant::now();
    let params = match request.params() {
        Ok(params) => params,
        Err(message) => {
            let response = PageResponse::failure(
                id,
                2,
                message,
                started.elapsed().as_millis() as u64,
                None,
                "none".to_string(),
                threads,
            );
            return write_json(writer, &response);
        }
    };
    let outcome = std::panic::catch_unwind(AssertUnwindSafe(|| {
        recognize_page(config, &request, &params, pixels)
    }));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let response = match outcome {
        Ok(Ok(page)) => PageResponse {
            id,
            ok: true,
            code: 0,
            text: page.text,
            out: page.out,
            message: None,
            elapsed_ms,
            load_ms: page.load_ms,
            engine: page.engine,
            threads,
            timings_ms: page.timings,
        },
        Ok(Err(failure)) => PageResponse::failure(
            id,
            failure.code,
            failure.message,
            elapsed_ms,
            failure.load_ms,
            failure.engine,
            threads,
        ),
        Err(payload) => PageResponse::failure(
            id,
            1,
            format!("panic: {}", panic_message(&*payload)),
            elapsed_ms,
            None,
            "none".to_string(),
            threads,
        ),
    };
    write_json(writer, &response)
}

fn recognize_page(
    config: &ServeConfig,
    request: &PageRequest,
    params: &serve_protocol::PageParams,
    pixels: &[u8],
) -> Result<PageOutcome, PageFailure> {
    let options = config.ocr_options(params.tier, params.min_confidence);
    let load_started = Instant::now();
    let mut load_ms = None;
    match ocr::engine::preload(&options) {
        Ok(true) => load_ms = Some(load_started.elapsed().as_millis() as u64),
        Ok(false) => {}
        Err(error) => {
            return Err(PageFailure {
                code: ocr_code(&error),
                message: error.to_string(),
                load_ms: None,
                engine: "none".to_string(),
            });
        }
    }
    let engine = match ocr::engine::engine_for(&options) {
        Ok(engine) => engine,
        Err(error) => {
            return Err(PageFailure {
                code: ocr_code(&error),
                message: error.to_string(),
                load_ms,
                engine: "none".to_string(),
            });
        }
    };
    let identity = engine.model().to_string();
    let recognize_started = Instant::now();
    let (mut width, mut height) = (request.width, request.height);
    let (mut lines, mut timings) = if params.timings {
        let (w, h, lines, timings) = anydoc::ocr::recognize_page_upright_timed(
            engine.as_ref(),
            request.width,
            request.height,
            pixels,
        )
        .map_err(|error| PageFailure {
            code: ocr_code(&error),
            message: error.to_string(),
            load_ms,
            engine: identity.clone(),
        })?;
        width = w;
        height = h;
        (lines, Some(timings))
    } else {
        // A screenshot of a rotated page arrives with sideways glyphs. Turn
        // the pixels and recognize again, like the PDF frontend does, so the
        // 见字 path sees the same reading orientation as every other entry.
        let (w, h, lines) = anydoc::ocr::recognize_page_upright(
            engine.as_ref(),
            request.width,
            request.height,
            pixels,
        )
        .map_err(|error| PageFailure {
            code: ocr_code(&error),
            message: error.to_string(),
            load_ms,
            engine: identity.clone(),
        })?;
        width = w;
        height = h;
        (lines, None)
    };
    if params.min_confidence > 0.0 {
        lines.retain(|line| line.confidence >= params.min_confidence);
    }
    let rendered = match params.want {
        Want::Text => render_plain_text(&lines),
        Want::Markdown => ocr::assemble::assemble_page_with_options(
            lines,
            width as f32,
            height as f32,
            options.strip_furniture,
            options.merge_cross_page,
            options.strip_page_numbers,
        ),
    };
    let outcome = match &params.output {
        Some(path) => {
            write_file(path, &rendered).map_err(|error| PageFailure {
                code: error_code(&error),
                message: error.to_string(),
                load_ms,
                engine: identity.clone(),
            })?;
            PageOutcome {
                text: None,
                out: Some(path.display().to_string()),
                load_ms,
                engine: identity,
                timings: None,
            }
        }
        None => PageOutcome {
            text: Some(rendered),
            out: None,
            load_ms,
            engine: identity,
            timings: None,
        },
    };
    if let Some(timings) = timings.as_mut() {
        let total = ocr::timing::millis(recognize_started.elapsed());
        let ocr_ms = timings.ocr_ms;
        *timings = timings.with_post(total - ocr_ms);
    }
    Ok(PageOutcome { timings, ..outcome })
}

/// Plain-text rendering: one recognized line per output line.
fn render_plain_text(lines: &[ocr::OcrLine]) -> String {
    let mut text = String::new();
    for line in lines {
        text.push_str(line.text.trim_end());
        text.push('\n');
    }
    text
}

fn ocr_code(error: &OcrError) -> u8 {
    match error {
        OcrError::Models(_) => 3,
        _ => 1,
    }
}

/// Validates one v1 path request line and converts it, isolating panics.
fn handle_raw(raw: RawRequest, config: &ServeConfig) -> Response {
    let id = raw.id;
    let Some(input) = non_empty(raw.input) else {
        return Response::failure(id, 2, "missing required field `input`".to_string());
    };
    let Some(output) = non_empty(raw.output) else {
        return Response::failure(id, 2, "missing required field `output`".to_string());
    };
    let tier = match raw.tier.as_deref() {
        None => Tier::Tiny,
        Some(value) => match Tier::parse(value) {
            Some(tier) => tier,
            None => {
                return Response::failure(
                    id,
                    2,
                    format!("unknown tier `{value}` (tiny|small|medium)"),
                );
            }
        },
    };
    let engine = match raw.engine.as_deref() {
        None => config.engine,
        Some(value) => match EngineChoice::parse(value) {
            Some(engine) => engine,
            None => {
                return Response::failure(
                    id,
                    2,
                    format!("unknown engine `{value}` (auto|mnn|qppocr)"),
                );
            }
        },
    };
    let attachments = raw.attachments.and_then(|value| {
        let value = value.trim().to_string();
        (!value.is_empty()).then(|| PathBuf::from(value))
    });
    let dpi = match raw.dpi {
        None => None,
        Some(value) if value.is_finite() && value > 0.0 => Some(value),
        Some(_) => {
            return Response::failure(id, 2, "dpi must be a positive number".to_string());
        }
    };
    let request = ServeRequest {
        input: PathBuf::from(input),
        output: PathBuf::from(output),
        tier,
        engine,
        threads: raw.threads.unwrap_or(0),
        mnn_parallel: raw.mnn_engines.or(config.mnn_parallel),
        keep_furniture: raw.keep_furniture.unwrap_or(false),
        no_merge_cross_page: raw.no_merge_cross_page.unwrap_or(false),

        keep_page_numbers: raw.keep_page_numbers.unwrap_or(false),
        text_only: raw.text_only.unwrap_or(false),
        timing: false,
        models_dir: config.models_dir.clone(),
        dpi,
        attachments,
    };
    // Build (or hit) the engine before timing the conversion, so a warm
    // request reports inference only and the first request reports its load.
    // Office/CSV inputs never OCR, so they must not pay a model load.
    let load_ms = match std::panic::catch_unwind(AssertUnwindSafe(|| {
        if request.text_only || !may_use_ocr(&request.input) {
            return None;
        }
        let load_started = std::time::Instant::now();
        let built = ocr::engine::preload(&options_for(&request)).unwrap_or(false);
        built.then(|| load_started.elapsed().as_millis() as u64)
    })) {
        Ok(load_ms) => load_ms,
        Err(payload) => {
            return Response::failure_timed(
                id,
                1,
                format!("panic: {}", panic_message(&*payload)),
                0,
                None,
            );
        }
    };
    let started = std::time::Instant::now();
    let converted = std::panic::catch_unwind(AssertUnwindSafe(|| run_one(&request)));
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let engine = match &converted {
        // `text_only` never reads the engine cache: PDF/OFD take the
        // text-layer path and images fail before OCR, so a warm engine from an
        // earlier request did not serve this one.
        Ok(Ok(_)) if !request.text_only && may_use_ocr(&request.input) => {
            ocr::engine::cached_model(&options_for(&request))
        }
        _ => None,
    };
    match converted {
        Ok(Ok(out)) => Response::success(id, out, elapsed_ms, load_ms, engine),
        Ok(Err(error)) => {
            Response::failure_timed(id, error.code(), error.to_string(), elapsed_ms, load_ms)
        }
        Err(payload) => Response::failure_timed(
            id,
            1,
            format!("panic: {}", panic_message(&*payload)),
            elapsed_ms,
            load_ms,
        ),
    }
}

/// Whether this input can reach the OCR engine: page directories, PDFs, OFDs
/// and images. Office/CSV/text inputs never do, so preloading for them would
/// waste a model load.
fn may_use_ocr(input: &Path) -> bool {
    if input.is_dir() {
        return true;
    }
    let extension =
        input.extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "pdf" | "ofd" | "png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp"
    ) {
        return true;
    }
    // 无扩展名/罕见扩展名靠内容嗅探兜底：PDF 与 zip（OFD 可能改名 .zip）
    // 都会走到 OCR 管线，别让模型加载被记进 elapsed_ms 而不是 load_ms。
    match std::fs::File::open(input) {
        Ok(mut file) => {
            let mut magic = [0u8; 4];
            use std::io::Read as _;
            match file.read(&mut magic) {
                Ok(n) if n >= 4 => magic == *b"%PDF" || magic == *b"PK\x03\x04",
                _ => false,
            }
        }
        Err(_) => false,
    }
}

/// Converts one request and returns the path that was written.
pub(crate) fn run_one(request: &ServeRequest) -> Result<PathBuf, RunError> {
    let options = options_for(request);
    let ocr_on = !request.text_only;
    let metadata = std::fs::metadata(&request.input).map_err(ConvertError::from)?;
    if metadata.is_dir() {
        run_dir(&request.input, &request.output, &options, ocr_on)?;
        Ok(request.output.clone())
    } else {
        let target = target_for(request, &request.output);
        convert_one(&request.input, &target, &options, ocr_on, request.attachments.as_deref())?;
        Ok(target)
    }
}

/// Converts one file to `target`. With an attachments directory, embedded
/// images are written next to the output and referenced relatively.
fn convert_one(
    input: &Path,
    target: &Path,
    options: &OcrOptions,
    ocr_on: bool,
    attachments: Option<&Path>,
) -> Result<(), ConvertError> {
    if is_image(input) {
        if ocr_on {
            let markdown = ocr::image::to_markdown(input, options)
                .map_err(|error| ConvertError::Unsupported(error.to_string()))?;
            return write_file(target, &markdown);
        }
        return Err(ConvertError::NeedsOcr { pages: vec![1], page_count: 1 });
    }

    let bytes = std::fs::read(input)?;
    let format = Format::from_bytes(&bytes).or_else(|| Format::from_path(input));
    let Some(format) = format else {
        return Err(ConvertError::Unsupported(format!(
            "unrecognized file content and extension: {}",
            input.display()
        )));
    };
    if matches!(format, Format::Pdf | Format::Ofd) {
        let markdown = anydoc::flow::to_markdown(&bytes, format, ocr_on.then_some(options))?;
        return write_file(target, &markdown);
    }
    // Document-model formats: assets are only available here.
    let document = anydoc::to_document(&bytes, format)?;
    let markdown = match attachments {
        Some(dir) => {
            // Assets live beside the note, so `./附件/` resolves in Obsidian.
            let rel = target
                .parent()
                .and_then(|parent| dir.strip_prefix(parent).ok())
                .map(|rel| rel.to_string_lossy().replace('\\', "/"))
                .unwrap_or_else(|| dir.to_string_lossy().replace('\\', "/"));
            let (markdown, _) = anydoc::document_to_markdown_with_assets(&document, dir);
            link_assets(&markdown, &rel)
        }
        None => anydoc::document_to_markdown(&document),
    };
    write_file(target, &markdown)
}

/// Rewrites the written attachment file names into relative links under
/// `base` (the attachments directory relative to the note).
fn link_assets(markdown: &str, base: &str) -> String {
    markdown.replace("](image-", &format!("]({}/image-", base.trim_end_matches('/')))
}

/// Resolution order for the output of a single-file request: an existing
/// directory gets the input stem with a `.md` extension, anything else is the
/// target file itself.
fn target_for(request: &ServeRequest, output: &Path) -> PathBuf {
    if output.is_dir() {
        let name = request.input.file_name().unwrap_or_default();
        let mut target = output.join(name);
        target.set_extension("md");
        target
    } else {
        output.to_path_buf()
    }
}

/// Builds per-request OCR options; the engine cache keys on tier, directory
/// and thread count.
pub(crate) fn options_for(request: &ServeRequest) -> OcrOptions {
    let mut options = OcrOptions::from_env();
    options.tier = request.tier;
    options.engine = request.engine;
    options.threads = request.threads;
    options.mnn_parallel = request.mnn_parallel;
    options.strip_furniture = !request.keep_furniture;
    if request.no_merge_cross_page {
        options.merge_cross_page = false;
    }
    options.strip_page_numbers = !request.keep_page_numbers;
    options.timing |= request.timing;
    if let Some(dir) = &request.models_dir {
        options.models_dir = Some(dir.clone());
    }
    if let Some(dpi) = request.dpi {
        options.dpi = dpi;
    }
    options
}

/// Converts one file, with `ocr_on` deciding per request rather than through
/// the process-wide `ANYDOC_OCR` switch.
pub(crate) fn convert_path(
    path: &Path,
    options: &OcrOptions,
    ocr_on: bool,
) -> Result<String, ConvertError> {
    if is_image(path) {
        if ocr_on {
            return ocr::image::to_markdown(path, options)
                .map_err(|error| ConvertError::Unsupported(error.to_string()));
        }
        return Err(ConvertError::NeedsOcr { pages: vec![1], page_count: 1 });
    }

    let bytes = std::fs::read(path)?;
    match Format::from_bytes(&bytes).or_else(|| Format::from_path(path)) {
        Some(format @ (Format::Pdf | Format::Ofd)) => {
            anydoc::flow::to_markdown(&bytes, format, ocr_on.then_some(options))
        }
        Some(format) => anydoc::to_markdown_bytes(&bytes, Some(format)),
        None => Err(ConvertError::Unsupported(format!(
            "unrecognized file content and extension: {}",
            path.display()
        ))),
    }
}

/// Converts a directory recursively, writing one Markdown file per input.
fn run_dir(
    input: &Path,
    out_root: &Path,
    options: &OcrOptions,
    ocr_on: bool,
) -> Result<(), RunError> {
    let mut files = Vec::new();
    collect_files(input, &mut files);
    if files.is_empty() {
        return Err(RunError::Usage(format!("{}: no supported files", input.display())));
    }
    // A batch of page captures is one document: assemble it as a whole so
    // running heads, folios and paragraphs across page breaks are handled.
    if files.len() > 1 && ocr_on && files.iter().all(|file| is_image(file)) {
        return run_image_batch(&files, input, out_root, options);
    }
    let mut first_error = None;
    for file in files {
        let relative = file.strip_prefix(input).unwrap_or(&file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        match convert_path(&file, options, ocr_on)
            .and_then(|markdown| write_file(&target, &markdown))
        {
            Ok(()) => {}
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(RunError::Convert(contextual(&file, error)));
                }
            }
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

/// Keeps a directory batch running past a failing file but names it in the
/// final error.
fn contextual(path: &Path, error: ConvertError) -> ConvertError {
    match error {
        ConvertError::NeedsOcr { .. } => error,
        other => ConvertError::Unsupported(format!("{}: {other}", path.display())),
    }
}

/// Per-page Markdown gets the same single trailing newline the single-file
/// path produces (`assemble_page` → `join_pages`), so the bytes of a page do
/// not depend on whether it was converted alone or inside a batch.
fn page_markdown(mut markdown: String) -> String {
    if !markdown.is_empty() && !markdown.ends_with('\n') {
        markdown.push('\n');
    }
    markdown
}

/// OCRs every page capture and writes one Markdown file per input.
fn run_image_batch(
    files: &[PathBuf],
    input: &Path,
    out_root: &Path,
    options: &OcrOptions,
) -> Result<(), RunError> {
    let engine = ocr::engine::engine_for(options)
        .map_err(|error| RunError::Convert(ConvertError::Unsupported(error.to_string())))?;
    let mut pages = Vec::with_capacity(files.len());
    for (index, file) in files.iter().enumerate() {
        let (width, height, lines) = ocr::image::lines_for(engine.as_ref(), file, options)
            .map_err(|error| {
                RunError::Convert(ConvertError::Unsupported(format!("{}: {error}", file.display())))
            })?;
        pages.push(ocr::assemble::PageLines {
            number: index as u32 + 1,
            width: width as f32,
            height: height as f32,
            lines,
        });
    }
    let assembled = ocr::assemble::assemble_with_options(
        &pages,
        options.strip_furniture,
        options.merge_cross_page,
        options.strip_page_numbers,
    );
    let mut first_error: Option<(PathBuf, ConvertError)> = None;
    for (number, markdown) in assembled {
        let Some(file) = files.get(number as usize - 1) else {
            continue;
        };
        let relative = file.strip_prefix(input).unwrap_or(file);
        let mut target = out_root.join(relative);
        target.set_extension("md");
        // One page must look the same whether it was converted alone (the
        // single-file path ends with a newline via `assemble_page`) or as part
        // of a directory batch, so give every non-empty page that newline.
        let markdown = page_markdown(markdown);
        // 与 run_dir 一致：一页写失败不吞掉后面的页，最后统一报第一处错误。
        if let Err(error) = write_file(&target, &markdown)
            && first_error.is_none()
        {
            first_error = Some((target, error));
        }
    }
    if let Some((path, error)) = first_error {
        return Err(RunError::Convert(ConvertError::Unsupported(format!(
            "{}: {error}",
            path.display()
        ))));
    }
    Ok(())
}

pub(crate) fn write_file(path: &Path, markdown: &str) -> Result<(), ConvertError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, markdown)?;
    Ok(())
}

/// Exit code/cli code for a conversion failure.
pub(crate) fn error_code(error: &ConvertError) -> u8 {
    match error {
        ConvertError::NeedsOcr { .. } => 3,
        _ => 1,
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|value| !value.trim().is_empty())
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "unknown panic".to_string()
    }
}

pub(crate) fn is_image(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|value| value.to_str())
            .map(|value| value.to_ascii_lowercase())
            .as_deref(),
        Some("png" | "jpg" | "jpeg" | "bmp" | "gif" | "tif" | "tiff" | "webp")
    )
}

pub(crate) fn supported(path: &Path) -> bool {
    is_image(path) || Format::from_path(path).is_some()
}

pub(crate) fn collect_files(root: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
    // 自然排序：按"数字段当数字"比较，10.jpg 排在 2.jpg 后面。纯字典序会把
    // 非零填充的页图（第三方直接扔进来的 1..10.png）拼成 1,10,2… 的顺序，
    // 跨页拼接/家具检测全错。ocrscan 自己零填充命名，不受影响。
    entries.sort_by(|a, b| {
        natural_cmp(&a.file_name().to_string_lossy(), &b.file_name().to_string_lossy())
    });
    for entry in entries {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // macOS/Windows 的元数据（._*、.DS_Store、Thumbs.db）不是页面；
        // 隐藏目录（.git 等）也不该被递归扫描。否则一个 ._page.png 会让
        // 整个页面目录的批处理失败。
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name.eq_ignore_ascii_case("Thumbs.db") {
            continue;
        }
        if file_type.is_dir() {
            collect_files(&path, out);
        } else if file_type.is_file() && supported(&path) {
            out.push(path);
        }
    }
}

/// 数字段按数值比较的自然排序；其余字节逐位比较。
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;

    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    while !a.is_empty() && !b.is_empty() {
        let (a_digit, b_digit) = (a[0].is_ascii_digit(), b[0].is_ascii_digit());
        if a_digit && b_digit {
            let (na, rest_a) = split_digits(a);
            let (nb, rest_b) = split_digits(b);
            // 先按数值、再按长度（0012 vs 12）：两者都等值时退回字符串序，
            // 保证排序全序稳定。
            let ord = na
                .cmp(&nb)
                .then(na.to_string().len().cmp(&nb.to_string().len()))
                .then(rest_a.cmp(rest_b));
            if ord != Ordering::Equal {
                return ord;
            }
            a = rest_a;
            b = rest_b;
        } else {
            let ord = a[0].cmp(&b[0]);
            if ord != Ordering::Equal {
                return ord;
            }
            a = &a[1..];
            b = &b[1..];
        }
    }
    a.len().cmp(&b.len())
}

/// 拆出前导数字段，返回（数值, 余下字节）。
fn split_digits(bytes: &[u8]) -> (u64, &[u8]) {
    let end = bytes.iter().position(|b| !b.is_ascii_digit()).unwrap_or(bytes.len());
    let value = std::str::from_utf8(&bytes[..end])
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(u64::MAX);
    (value, &bytes[end..])
}
#[cfg(test)]
mod natural_order_tests {
    use super::natural_cmp;

    #[test]
    fn numeric_segments_sort_numerically() {
        let mut names = ["10.jpg", "2.jpg", "1.jpg"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["1.jpg", "2.jpg", "10.jpg"]);
    }

    #[test]
    fn mixed_digits_and_text_stay_ordered() {
        let mut names = ["page_10.png", "page_2.png", "page_back.png"];
        names.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(names, ["page_2.png", "page_10.png", "page_back.png"]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_files_skips_hidden_and_metadata_entries() {
        let dir = std::env::temp_dir().join(format!(
            "anydoc-collect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        for name in ["page-1.png", "._page-1.png", ".DS_Store", "Thumbs.db", "notes.txt"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("sub/page-2.png"), b"x").unwrap();
        std::fs::write(dir.join("sub/.hidden.png"), b"x").unwrap();
        let mut out = Vec::new();
        collect_files(&dir, &mut out);
        let mut names: Vec<String> = out
            .iter()
            .map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, vec!["page-1.png", "sub/page-2.png"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn page_markdown_ends_like_a_single_file() {
        assert_eq!(page_markdown("正文".to_string()), "正文\n");
        assert_eq!(page_markdown("正文\n".to_string()), "正文\n");
        assert_eq!(page_markdown(String::new()), "");
    }

    #[test]
    fn discard_frame_consumes_exactly_the_declared_bytes() {
        let mut cursor = std::io::Cursor::new(vec![7u8; 1024 * 1024 + 5]);
        discard_frame(&mut cursor, 1024 * 1024).unwrap();
        assert_eq!(cursor.position(), 1024 * 1024);
        let mut rest = Vec::new();
        cursor.read_to_end(&mut rest).unwrap();
        assert_eq!(rest.len(), 5, "discard must not eat the next request");
    }

    #[test]
    fn discard_frame_reports_truncation() {
        let mut cursor = std::io::Cursor::new(vec![0u8; 10]);
        assert!(discard_frame(&mut cursor, 11).is_err());
    }

    #[test]
    fn frame_separator_accepts_lf_crlf_or_none() {
        for (input, expected) in [
            (&b"\n{\"id\":1}"[..], "{\"id\":1}"),
            (&b"\r\n{\"id\":1}"[..], "{\"id\":1}"),
            (&b"{\"id\":1}"[..], "{\"id\":1}"),
        ] {
            let mut reader = std::io::BufReader::new(std::io::Cursor::new(input.to_vec()));
            skip_frame_separator(&mut reader);
            let mut rest = String::new();
            reader.read_to_string(&mut rest).unwrap();
            assert_eq!(rest, expected, "input {input:?}");
        }
    }
}
