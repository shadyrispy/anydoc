//! `anydoc --serve` protocol tests: one JSON request per line in, one JSON
//! response per line out, and a loop that survives failing jobs.

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::{PNG_4X4, TempDir};
use serde_json::{Value, json};

use common::inline_image_pdf;
/// A running `anydoc --serve`, with a background stdout reader so a missing
/// response cannot hang the test forever.
struct Serve {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<String>,
    stderr: Option<StderrCapture>,
}

/// Lines the server wrote to stderr, once the process has exited.
struct StderrCapture {
    lines: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    reader: std::thread::JoinHandle<()>,
}

impl Serve {
    fn spawn() -> Self {
        Self::spawn_with(&[], &[])
    }

    fn spawn_with(envs: &[(&str, &str)], args: &[&str]) -> Self {
        Self::spawn_inner(envs, args, false)
    }

    /// Like [`Serve::spawn_with`], but pipes stderr instead of inheriting it so
    /// a test can assert what the server did or did not log.
    fn spawn_capturing_stderr(envs: &[(&str, &str)], args: &[&str]) -> Self {
        Self::spawn_inner(envs, args, true)
    }

    fn spawn_inner(envs: &[(&str, &str)], args: &[&str], capture_stderr: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_anydoc"));
        command
            .arg("--serve")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if capture_stderr { Stdio::piped() } else { Stdio::inherit() });
        for (name, value) in envs {
            command.env(name, value);
        }
        let mut child = command.spawn().expect("spawn anydoc --serve");
        let stdin = child.stdin.take().expect("serve stdin");
        let stdout = child.stdout.take().expect("serve stdout");
        let stderr = if capture_stderr {
            let pipe = child.stderr.take().expect("serve stderr");
            let lines = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let sink = std::sync::Arc::clone(&lines);
            let reader = std::thread::spawn(move || {
                for line in BufReader::new(pipe).lines() {
                    let Ok(line) = line else {
                        break;
                    };
                    sink.lock().expect("stderr sink").push(line);
                }
            });
            Some(StderrCapture { lines, reader })
        } else {
            None
        };
        let (sender, responses) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self { child, stdin: Some(stdin), responses, stderr }
    }

    fn send(&mut self, request: Value) {
        let stdin = self.stdin.as_mut().expect("serve stdin open");
        writeln!(stdin, "{request}").expect("write request");
        stdin.flush().expect("flush request");
    }

    /// Sends an `ocr_page` request line followed by its raw frame and one
    /// newline, as protocol v2 clients do.
    fn send_frame(&mut self, request: Value, frame: &[u8]) {
        let stdin = self.stdin.as_mut().expect("serve stdin open");
        writeln!(stdin, "{request}").expect("write request");
        stdin.write_all(frame).expect("write frame");
        stdin.write_all(b"\n").expect("write frame terminator");
        stdin.flush().expect("flush frame");
    }

    fn send_bytes(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("serve stdin open");
        stdin.write_all(bytes).expect("write bytes");
        stdin.flush().expect("flush bytes");
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    fn recv(&self) -> Value {
        self.recv_within(Duration::from_secs(180))
    }

    fn recv_within(&self, timeout: Duration) -> Value {
        let line =
            self.responses.recv_timeout(timeout).expect("timed out waiting for a serve response");
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid response JSON {line:?}: {error}"))
    }

    /// Closes stdin (EOF) and waits for a clean exit.
    fn finish(mut self) -> std::process::ExitStatus {
        self.wait_for_exit()
    }

    /// Like [`Serve::finish`], but also returns everything logged to stderr.
    /// Only valid on a server started with [`Serve::spawn_capturing_stderr`].
    fn finish_capturing_stderr(mut self) -> (std::process::ExitStatus, String) {
        let status = self.wait_for_exit();
        let stderr = match self.stderr.take() {
            Some(capture) => {
                capture.reader.join().expect("join stderr reader");
                let lines = capture.lines.lock().expect("stderr sink");
                lines.join("\n")
            }
            None => String::new(),
        };
        (status, stderr)
    }

    fn wait_for_exit(&mut self) -> std::process::ExitStatus {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.child.try_wait().expect("wait for serve") {
                return status;
            }
            if Instant::now() > deadline {
                let _ = self.child.kill();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn code(response: &Value) -> u64 {
    response["code"].as_u64().unwrap_or_else(|| panic!("missing code: {response}"))
}

fn message(response: &Value) -> &str {
    response["message"].as_str().unwrap_or_else(|| panic!("missing message: {response}"))
}

#[test]
fn serves_two_jobs_and_reports_errors() {
    let dir = TempDir::new("serve", "two-jobs");
    let csv = dir.join("input.csv");
    std::fs::write(&csv, "a,b\n1,2\n").unwrap();
    let output = dir.join("input.md");

    let mut serve = Serve::spawn();
    serve.send(json!({
        "id": "j1",
        "input": csv,
        "output": output,
        "text_only": true,
    }));
    let first = serve.recv();
    assert_eq!(first["id"], "j1");
    assert_eq!(first["ok"].as_bool(), Some(true), "unexpected response: {first}");
    assert_eq!(code(&first), 0);
    assert_eq!(first["message"], Value::Null);
    let written = first["out"].as_str().unwrap_or_else(|| panic!("missing out: {first}"));
    assert!(Path::new(written).is_file(), "out file not written: {written}");
    assert!(std::fs::read_to_string(written).unwrap().contains("| a | b |"));
    // Timing fields: every response carries elapsed_ms; a text-only request
    // never builds the engine, so it must not report load_ms.
    assert!(first["elapsed_ms"].as_u64().is_some(), "missing elapsed_ms: {first}");
    assert!(first.get("load_ms").is_none(), "text-only reported load_ms: {first}");

    let missing = dir.join("missing.csv");
    serve.send(json!({
        "id": "j2",
        "input": missing,
        "output": dir.join("missing.md"),
    }));
    let second = serve.recv();
    assert_eq!(second["id"], "j2");
    assert_eq!(second["ok"].as_bool(), Some(false), "unexpected response: {second}");
    assert_eq!(code(&second), 1);
    assert_eq!(second["out"], Value::Null);
    assert!(
        message(&second).to_lowercase().contains("no such file"),
        "unexpected message: {second}"
    );

    assert!(serve.finish().success(), "serve did not exit cleanly on EOF");
}

#[test]
fn a_bad_job_does_not_kill_the_loop() {
    let dir = TempDir::new("serve", "survives-bad-job");
    let csv = dir.join("page.csv");
    std::fs::write(&csv, "x,y\n5,6\n").unwrap();
    let bad = dir.join("nope.csv");

    let mut serve = Serve::spawn();
    serve.send(json!({"id": "j1", "input": csv, "output": dir.join("page.md")}));
    serve.send(json!({"id": "j2", "input": bad, "output": dir.join("nope.md")}));
    serve.send(json!({"id": "j3", "input": csv, "output": dir.join("page2.md")}));

    let first = serve.recv();
    assert_eq!(first["id"], "j1");
    assert_eq!(first["ok"].as_bool(), Some(true));

    let second = serve.recv();
    assert_eq!(second["id"], "j2");
    assert_eq!(second["ok"].as_bool(), Some(false));

    let third = serve.recv();
    assert_eq!(third["id"], "j3");
    assert_eq!(third["ok"].as_bool(), Some(true), "loop died after a bad job: {third}");
    assert_eq!(code(&third), 0);
    assert!(dir.join("page2.md").is_file());

    assert!(serve.finish().success());
}

#[test]
fn text_only_flag_is_per_request() {
    let dir = TempDir::new("serve", "text-only-per-request");
    let png = dir.join("page.png");
    std::fs::write(&png, PNG_4X4).unwrap();
    let image_out = dir.join("page.md");

    let mut serve = Serve::spawn();
    // Text-only images have no text layer: the request fails without ever
    // touching the OCR models.
    serve.send(json!({
        "id": "t1",
        "input": png,
        "output": image_out,
        "text_only": true,
    }));
    let first = serve.recv();
    assert_eq!(first["id"], "t1");
    assert_eq!(first["ok"].as_bool(), Some(false), "unexpected response: {first}");
    let first_code = code(&first);
    assert!(first_code == 1 || first_code == 3, "unexpected code {first_code}: {first}");
    assert!(message(&first).to_lowercase().contains("ocr"), "unexpected message: {first}");
    assert!(!image_out.exists(), "text-only image must not write output");

    // The next request defaults to OCR enabled and must not inherit the flag;
    // CSV needs no models, so it completes either way.
    let csv = dir.join("plain.csv");
    std::fs::write(&csv, "p,q\n7,8\n").unwrap();
    serve.send(json!({
        "id": "t2",
        "input": csv,
        "output": dir.join("plain.md"),
        "text_only": false,
    }));
    let second = serve.recv();
    assert_eq!(second["id"], "t2");
    assert_eq!(second["ok"].as_bool(), Some(true), "unexpected response: {second}");
    assert_eq!(code(&second), 0);

    assert!(serve.finish().success());
}

/// An image has no text layer, so `text_only` must report "needs OCR" with the
/// same `code:3`/exit-code-3 contract as an image-only PDF.
#[test]
fn text_only_image_reports_needs_ocr() {
    let dir = TempDir::new("serve", "text-only-image-code");
    let png = dir.join("page.png");
    std::fs::write(&png, PNG_4X4).unwrap();

    let mut serve = Serve::spawn();
    serve.send(json!({
        "id": "img",
        "input": png,
        "output": dir.join("page.md"),
        "text_only": true,
    }));
    let response = serve.recv();
    assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
    assert_eq!(code(&response), 3, "text-only image must ask for OCR: {response}");
    assert_eq!(message(&response), "page 1 of 1 needs OCR");
    assert!(response.get("engine").is_none(), "text-only image named an engine: {response}");
    assert!(response.get("load_ms").is_none(), "text-only image loaded a model: {response}");
    assert!(serve.finish().success());

    // The CLI writes the same message and exit code.
    let cli = run_cli(&["--text-only", png.to_str().expect("utf-8 fixture path")], &[]);
    assert_eq!(
        cli.status.code(),
        Some(3),
        "unexpected CLI exit: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&cli.stderr).trim_end(), "anydoc: page 1 of 1 needs OCR");
}
// ---------------------------------------------------------------------------
// Protocol v2: hello handshake, raw RGB frames, and the concurrent page pool.
// ---------------------------------------------------------------------------

const SMALL_MODELS: &[&str] =
    &["pp-ocrv6_small_det.onnx", "pp-ocrv6_small_rec.onnx", "ppocrv6_dict.txt"];
const TINY_MODELS: &[&str] =
    &["pp-ocrv6_tiny_det.onnx", "pp-ocrv6_tiny_rec.onnx", "ppocrv6_tiny_dict.txt"];

/// The model directory from `ANYDOC_MODELS` when it holds every file a tier
/// needs. Tests that need real inference skip (rather than fail) otherwise.
fn models_dir(files: &[&str]) -> Option<PathBuf> {
    let dir = std::env::var_os("ANYDOC_MODELS").map(PathBuf::from)?;
    files.iter().all(|name| dir.join(name).is_file()).then_some(dir)
}

/// A committed page capture with recognizable text, decoded to raw RGB.
fn page_image() -> qppocr::Image {
    qppocr::decode_bytes(include_bytes!("serve-data/page-text.png")).expect("decode page fixture")
}

fn page_request(id: &str, image: &qppocr::Image, tier: &str) -> Value {
    json!({
        "id": id,
        "op": "ocr_page",
        "width": image.w as u32,
        "height": image.h as u32,
        "pixfmt": "rgb8",
        "tier": tier,
    })
}

#[test]
fn hello_advertises_protocol_v2() {
    let mut serve = Serve::spawn();
    serve.send(json!({"id": "h1", "op": "hello", "protocol": 2}));
    let hello = serve.recv();
    assert_eq!(hello["id"], "h1");
    assert_eq!(hello["ok"].as_bool(), Some(true), "unexpected hello: {hello}");
    assert_eq!(code(&hello), 0);
    assert_eq!(hello["protocol"].as_u64(), Some(2));
    let capabilities = hello["capabilities"].as_array().expect("capabilities array");
    for needed in ["raw_rgb", "concurrent", "ocr_page"] {
        assert!(
            capabilities.iter().any(|value| value.as_str() == Some(needed)),
            "missing capability {needed}: {hello}"
        );
    }
    assert_eq!(
        hello["features"].as_array(),
        Some(capabilities),
        "features must stay an alias of capabilities: {hello}"
    );
    assert!(hello["max_inflight"].as_u64().unwrap() >= 1, "max_inflight: {hello}");
    assert!(hello["threads"].as_u64().unwrap() >= 1, "threads: {hello}");
    assert!(hello["max_frame_bytes"].as_u64().unwrap() >= 3, "max frame: {hello}");
    assert_eq!(hello["build"].as_str(), Some(option_env!("ANYDOC_BUILD_ID").unwrap_or("dev")));
    assert!(serve.finish().success());
}

#[test]
fn malformed_lines_and_unknown_ops_keep_the_loop_alive() {
    let mut serve = Serve::spawn();
    serve.send_bytes(b"{not json}\n");
    let bad_json = serve.recv();
    assert_eq!(bad_json["ok"].as_bool(), Some(false));
    assert_eq!(code(&bad_json), 2);
    assert!(message(&bad_json).contains("invalid request JSON"));

    serve.send(json!({"id": "u1", "op": "wat"}));
    let unknown = serve.recv();
    assert_eq!(unknown["id"], "u1");
    assert_eq!(code(&unknown), 2);
    assert!(message(&unknown).contains("unknown op"));

    serve.send(json!({"id": "h2", "op": "hello"}));
    assert_eq!(serve.recv()["ok"].as_bool(), Some(true));
    assert!(serve.finish().success());
}

#[test]
fn invalid_pixfmt_frame_is_consumed_and_serving_continues() {
    let mut serve = Serve::spawn();
    let frame = vec![0u8; 4 * 4 * 3];
    serve.send_frame(
        json!({"id": "e1", "op": "ocr_page", "width": 4, "height": 4, "pixfmt": "bgr8"}),
        &frame,
    );
    let error = serve.recv();
    assert_eq!(error["id"], "e1");
    assert_eq!(error["ok"].as_bool(), Some(false), "unexpected: {error}");
    assert_eq!(code(&error), 2);
    assert!(message(&error).contains("unsupported pixfmt"), "unexpected: {error}");

    // The frame was consumed, so the next line still parses as a request.
    serve.send(json!({"id": "h1", "op": "hello"}));
    assert_eq!(serve.recv()["ok"].as_bool(), Some(true));
    assert!(serve.finish().success());
}

#[test]
fn frame_without_separator_is_served_without_more_input() {
    // The client sends exactly W*H*3 bytes and then waits for the response.
    // Nothing follows on stdin, so a blocking separator probe would deadlock.
    let mut serve = Serve::spawn();
    serve.send(json!({"id": "p1", "op": "ocr_page", "width": 1, "height": 1, "pixfmt": "bgr8"}));
    serve.send_bytes(&[1, 2, 3]);
    let page = serve.recv_within(Duration::from_secs(10));
    assert_eq!(page["id"], "p1");
    assert_eq!(page["ok"].as_bool(), Some(false), "unexpected: {page}");
    assert_eq!(code(&page), 2);

    // The stream is still aligned: the next request parses without a separator.
    serve.send(json!({"id": "h1", "op": "hello"}));
    let hello = serve.recv();
    assert_eq!(hello["id"], "h1");
    assert_eq!(hello["ok"].as_bool(), Some(true));
    assert!(serve.finish().success());
}

#[test]
fn frame_with_lf_separator_then_next_request_is_parsed() {
    let mut serve = Serve::spawn();
    serve.send(json!({"id": "p2", "op": "ocr_page", "width": 1, "height": 1, "pixfmt": "bgr8"}));
    // Frame + LF + next request in one write. The reader may answer hello
    // before the worker answers p2, so collect both by id.
    serve.send_bytes(b"\x01\x02\x03\n{\"id\":\"h2\",\"op\":\"hello\"}\n");

    let mut saw_page = false;
    let mut saw_hello = false;
    for _ in 0..2 {
        let response = serve.recv();
        match response["id"].as_str() {
            Some("p2") => {
                assert_eq!(code(&response), 2);
                saw_page = true;
            }
            Some("h2") => {
                assert_eq!(response["ok"].as_bool(), Some(true));
                saw_hello = true;
            }
            other => panic!("unexpected id {other:?}: {response}"),
        }
    }
    assert!(saw_page && saw_hello);
    assert!(serve.finish().success());
}

#[test]
fn oversized_frame_is_discarded_and_serving_continues() {
    // 16 MiB budget makes the 4000x1400 frame (16.8 MB) oversized but still
    // cheap enough to discard in a test.
    let mut serve = Serve::spawn_with(&[("ANYDOC_SERVE_MEMORY_MB", "16")], &[]);
    let (width, height) = (4000u32, 1400u32);
    let bytes = width as usize * height as usize * 3;
    assert!(bytes > 16 * 1024 * 1024);
    serve.send(json!({"id": "big", "op": "ocr_page", "width": width, "height": height}));
    serve.send_bytes(&vec![0u8; bytes]);
    serve.send_bytes(b"\n");
    let error = serve.recv();
    assert_eq!(error["id"], "big");
    assert_eq!(error["ok"].as_bool(), Some(false));
    assert_eq!(code(&error), 2);
    assert!(message(&error).contains("exceeds"), "unexpected: {error}");

    serve.send(json!({"id": "h1", "op": "hello"}));
    let hello = serve.recv();
    assert_eq!(hello["ok"].as_bool(), Some(true), "unexpected: {hello}");
    assert_eq!(hello["max_frame_bytes"].as_u64(), Some(16 * 1024 * 1024));
    assert!(serve.finish().success());
}

#[test]
fn truncated_frame_reports_an_error() {
    let mut serve = Serve::spawn();
    serve.send(json!({"id": "short", "op": "ocr_page", "width": 4, "height": 4}));
    serve.send_bytes(&[1, 2, 3]);
    serve.close_stdin();
    let error = serve.recv();
    assert_eq!(error["id"], "short");
    assert_eq!(error["ok"].as_bool(), Some(false));
    assert_eq!(code(&error), 1);
    assert!(message(&error).contains("truncated frame"), "unexpected: {error}");
    assert!(serve.finish().success());
}

#[test]
fn raw_frame_matches_the_png_path() {
    let Some(models) = models_dir(SMALL_MODELS) else {
        eprintln!("skipping raw-vs-png: ANYDOC_MODELS does not provide the small tier");
        return;
    };
    let models = models.to_str().expect("utf-8 models path").to_string();
    let image = page_image();
    let dir = TempDir::new("serve", "raw-vs-png");
    let png = dir.join("page.png");
    std::fs::write(&png, include_bytes!("serve-data/page-text.png")).unwrap();
    let out = dir.join("page.md");

    let mut serve = Serve::spawn_with(&[], &["--models-dir", &models]);
    let mut request = page_request("raw", &image, "small");
    request["want"] = json!("md");
    serve.send_frame(request, &image.data);
    let raw = serve.recv();
    assert_eq!(raw["ok"].as_bool(), Some(true), "unexpected raw response: {raw}");
    assert_eq!(code(&raw), 0);
    let raw_text = raw["text"].as_str().expect("text field").to_string();
    assert!(!raw_text.trim().is_empty(), "fixture produced no text: {raw}");

    serve.send(json!({
        "id": "png",
        "input": png,
        "output": out,
        "tier": "small",
    }));
    let png_response = serve.recv();
    assert_eq!(png_response["ok"].as_bool(), Some(true), "unexpected: {png_response}");
    let png_text = std::fs::read_to_string(&out).unwrap();
    assert_eq!(raw_text, png_text, "raw frame and PNG paths disagree");
    assert!(serve.finish().success());
}

#[test]
fn four_pages_in_flight_are_correlated_and_arrive_out_of_order() {
    let Some(models) = models_dir(TINY_MODELS) else {
        eprintln!("skipping concurrency: ANYDOC_MODELS does not provide the tiny tier");
        return;
    };
    let models = models.to_str().expect("utf-8 models path").to_string();
    let image = page_image();
    let mut serve =
        Serve::spawn_with(&[("ANYDOC_SERVE_MAX_INFLIGHT", "4")], &["--models-dir", &models]);

    // Warm the engine so the batch below measures inference only.
    serve.send_frame(page_request("warm", &image, "tiny"), &image.data);
    let warm = serve.recv();
    assert_eq!(warm["ok"].as_bool(), Some(true), "warmup failed: {warm}");
    let expected = warm["text"].as_str().expect("text field").to_string();

    // One real page plus three 1x1 frames: the tiny frames should finish first.
    serve.send_frame(page_request("big", &image, "tiny"), &image.data);
    for index in 0..3 {
        serve.send_frame(
            json!({
                "id": format!("tiny-{index}"),
                "op": "ocr_page",
                "width": 1,
                "height": 1,
                "pixfmt": "rgb8",
                "tier": "tiny",
            }),
            &[0, 0, 0],
        );
    }

    let mut ids = Vec::new();
    let mut first_id = String::new();
    let mut big_text = None;
    for _ in 0..4 {
        let response = serve.recv();
        assert_eq!(response["ok"].as_bool(), Some(true), "unexpected: {response}");
        let id = response["id"].as_str().expect("id").to_string();
        if first_id.is_empty() {
            first_id = id.clone();
        }
        if id == "big" {
            big_text = Some(response["text"].as_str().expect("text").to_string());
        }
        ids.push(id);
    }
    ids.sort();
    assert_eq!(ids, ["big", "tiny-0", "tiny-1", "tiny-2"]);
    assert_eq!(big_text.as_deref(), Some(expected.as_str()), "concurrent page text changed");
    assert!(first_id.starts_with("tiny-"), "expected out-of-order responses, got {first_id} first");
    assert!(serve.finish().success());
}

#[cfg(unix)]
#[test]
fn model_errors_are_per_request() {
    let Some(models) = models_dir(SMALL_MODELS) else {
        eprintln!("skipping model-error test: ANYDOC_MODELS does not provide the small tier");
        return;
    };
    let partial = TempDir::new("serve", "partial-models");
    for name in SMALL_MODELS {
        std::os::unix::fs::symlink(models.join(name), partial.join(name)).unwrap();
    }
    let partial_arg = partial.path().to_str().unwrap().to_string();
    let mut serve = Serve::spawn_with(&[], &["--models-dir", &partial_arg]);

    // tiny models are absent, so this page fails without ending the process.
    serve.send_frame(
        json!({"id": "bad", "op": "ocr_page", "width": 1, "height": 1, "tier": "tiny"}),
        &[10, 20, 30],
    );
    let bad = serve.recv();
    assert_eq!(bad["id"], "bad");
    assert_eq!(bad["ok"].as_bool(), Some(false), "unexpected: {bad}");
    assert_eq!(code(&bad), 3, "model errors are code 3: {bad}");
    assert_eq!(bad["engine"].as_str(), Some("none"));

    // The small tier is present and must still serve.
    serve.send_frame(
        json!({"id": "good", "op": "ocr_page", "width": 1, "height": 1, "tier": "small"}),
        &[255, 255, 255],
    );
    let good = serve.recv();
    assert_eq!(good["ok"].as_bool(), Some(true), "unexpected: {good}");
    assert_eq!(good["id"], "good");
    assert_ne!(good["engine"].as_str(), Some("none"));
    assert!(serve.finish().success());
}

/// The PDF fixtures cover the three shapes the `text_only` promise names: a
/// pure text layer, text plus a full-page image, and image-only pages.
const TEXT_ONLY_PDFS: &[&str] = &["text.pdf", "handmade-mixed.pdf", "handmade-scanned.pdf"];

/// A directory that cannot hold models, so OCR is guaranteed to be attempted
/// and to fail on every machine.
const MISSING_MODELS: &str = "/nonexistent/anydoc-serve-test-models";

fn fixture_pdf(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("fixtures").join("pdf").join(name)
}

fn run_cli(args: &[&str], envs: &[(&str, &str)]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_anydoc"));
    command.args(args);
    for (name, value) in envs {
        command.env(name, value);
    }
    command.output().expect("run anydoc")
}

#[test]
fn text_only_pdf_never_initializes_ocr() {
    let dir = TempDir::new("serve", "text-only-pdf-models");
    let mut serve = Serve::spawn_capturing_stderr(&[], &[]);
    for name in TEXT_ONLY_PDFS {
        let id = name.trim_end_matches(".pdf");
        let file = format!("{id}.md");
        let output = dir.join(&file);
        serve.send(json!({
            "id": id,
            "input": fixture_pdf(name),
            "output": output,
            "text_only": true,
        }));
        let response = serve.recv();
        assert_eq!(response["id"], id);
        assert!(response.get("engine").is_none(), "text-only request named an engine: {response}");
        assert!(response.get("load_ms").is_none(), "text-only request loaded a model: {response}");
        if *name == "text.pdf" {
            assert_eq!(response["ok"].as_bool(), Some(true), "unexpected: {response}");
            assert_eq!(code(&response), 0);
            let markdown = std::fs::read_to_string(&output).expect("text-only output");
            assert!(markdown.contains("Fixture Document"), "unexpected output: {markdown}");
        } else {
            // Image pages have no text layer to fall back on.
            assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
            assert_eq!(code(&response), 3, "image pages must ask for OCR: {response}");
            assert!(!output.exists(), "a failed text-only request must not write output");
        }
    }
    let (status, stderr) = serve.finish_capturing_stderr();
    assert!(status.success(), "serve did not exit cleanly");
    // Without pdfium/MNN the old code failed OCR and then fell back, so the
    // output alone cannot tell the two behaviours apart: only the absence of
    // these lines proves no engine was built and no pipeline was tried.
    assert!(!stderr.contains("OCR engine"), "text-only PDF built an OCR engine:\n{stderr}");
    assert!(
        !stderr.contains("local OCR pipeline failed"),
        "text-only PDF ran the OCR pipeline:\n{stderr}"
    );
}

#[test]
fn text_only_pdf_matches_the_text_only_cli() {
    let dir = TempDir::new("serve", "text-only-pdf-cli");
    let mut serve = Serve::spawn();
    for name in TEXT_ONLY_PDFS {
        let id = name.trim_end_matches(".pdf");
        let input = fixture_pdf(name);
        let file = format!("{id}.md");
        let output = dir.join(&file);
        serve.send(json!({
            "id": id,
            "input": input,
            "output": output,
            "text_only": true,
        }));
        let response = serve.recv();
        assert_eq!(response["id"], id);

        let cli = run_cli(&["--text-only", input.to_str().expect("utf-8 fixture path")], &[]);
        if cli.status.success() {
            assert_eq!(response["ok"].as_bool(), Some(true), "unexpected: {response}");
            let served = std::fs::read(&output).expect("serve output");
            assert_eq!(served, cli.stdout, "{name}: serve and `anydoc --text-only` disagree");
        } else {
            assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
            let stderr = String::from_utf8(cli.stderr).expect("utf-8 CLI stderr");
            let expected = stderr.strip_prefix("anydoc: ").expect("anydoc error prefix").trim_end();
            assert_eq!(message(&response), expected, "{name}: different failure");
            assert_eq!(Some(code(&response) as i32), cli.status.code(), "{name}: different code");
            assert!(!output.exists(), "{name}: a failed text-only request wrote output");
        }
    }
    assert!(serve.finish().success(), "serve did not exit cleanly");
}

#[test]
fn pdf_without_text_only_still_runs_the_ocr_pipeline() {
    let dir = TempDir::new("serve", "pdf-ocr-on");
    let text = fixture_pdf("text.pdf");
    let mixed = fixture_pdf("handmade-mixed.pdf");
    let mut serve = Serve::spawn_capturing_stderr(&[("ANYDOC_MODELS", MISSING_MODELS)], &[]);

    // No `text_only`: the request keeps taking the OCR frontend, whose
    // line-level assembly writes the text layer differently from
    // pdf-inspector's own Markdown.
    serve.send(json!({"id": "text", "input": text, "output": dir.join("text.md")}));
    let response = serve.recv();
    assert_eq!(response["ok"].as_bool(), Some(true), "unexpected: {response}");
    let cli = run_cli(
        &[text.to_str().expect("utf-8 fixture path")],
        &[("ANYDOC_MODELS", MISSING_MODELS)],
    );
    assert!(
        cli.status.success(),
        "anydoc without --text-only failed: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let served = std::fs::read(dir.join("text.md")).expect("serve output");
    assert_eq!(served, cli.stdout, "the OCR-on path is no longer the default");

    // A scanned page still reaches the engine; with the models missing the
    // request fails rather than quietly returning the text layer.
    serve.send(json!({"id": "mixed", "input": mixed, "output": dir.join("mixed.md")}));
    let response = serve.recv();
    assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
    assert!(message(&response).contains("local OCR pipeline failed"), "unexpected: {response}");
    assert!(!dir.join("mixed.md").exists(), "a failed request must not write output");

    let (status, stderr) = serve.finish_capturing_stderr();
    assert!(status.success(), "serve did not exit cleanly");
    assert!(stderr.contains("local OCR pipeline failed"), "OCR was never attempted:\n{stderr}");
}

#[test]
fn text_only_pdf_survives_a_parser_panic() {
    let dir = TempDir::new("serve", "text-only-pdf-panic");
    let input = dir.join("panic.pdf");
    std::fs::write(&input, inline_image_pdf(b"/G true")).expect("write panic fixture");
    let output = dir.join("panic.md");

    let mut serve = Serve::spawn();
    serve.send(json!({"id": "panic", "input": input, "output": output, "text_only": true}));
    let response = serve.recv();
    assert_eq!(response["id"], "panic");
    assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
    assert_eq!(code(&response), 1, "a parser panic is a conversion error: {response}");
    assert!(message(&response).contains("PDF parser panicked"), "unexpected: {response}");
    assert!(!output.exists(), "a failed text-only request must not write output");

    // The panic is confined to its request: the loop and the next conversion
    // keep working.
    serve.send(json!({
        "id": "text",
        "input": fixture_pdf("text.pdf"),
        "output": dir.join("text.md"),
        "text_only": true,
    }));
    let response = serve.recv();
    assert_eq!(response["id"], "text");
    assert_eq!(response["ok"].as_bool(), Some(true), "unexpected: {response}");
    assert!(serve.finish().success(), "serve did not exit cleanly");

    // The CLI takes the same text-only entry and must report the panic as an
    // ordinary error instead of aborting (the pre-fix process exited 101).
    let cli = run_cli(&["--text-only", input.to_str().expect("utf-8 fixture path")], &[]);
    assert_eq!(
        cli.status.code(),
        Some(1),
        "the text-only CLI did not turn the panic into an error: {}",
        String::from_utf8_lossy(&cli.stderr)
    );
    assert!(String::from_utf8_lossy(&cli.stderr).contains("PDF parser panicked"));
    assert!(cli.stdout.is_empty(), "a failed text-only run wrote output");
}

#[test]
fn ocr_failure_falls_back_to_the_text_layer_once() {
    let dir = TempDir::new("serve", "ocr-fallback-once");
    let input = fixture_pdf("handmade-mixed.pdf");
    let output = dir.join("mixed.md");

    let mut serve = Serve::spawn_capturing_stderr(&[("ANYDOC_MODELS", MISSING_MODELS)], &[]);
    serve.send(json!({"id": "mixed", "input": input, "output": output}));
    let response = serve.recv();
    let (status, stderr) = serve.finish_capturing_stderr();
    assert!(status.success(), "serve did not exit cleanly");
    assert_eq!(response["ok"].as_bool(), Some(false), "unexpected: {response}");
    assert!(message(&response).contains("local OCR pipeline failed"), "unexpected: {response}");

    // The fallback is the text layer, not a second OCR attempt.
    let attempts = stderr
        .lines()
        .filter(|line| line.starts_with("anydoc WARN: local OCR pipeline failed"))
        .count();
    assert_eq!(attempts, 1, "the OCR fallback ran twice:\n{stderr}");

    // The final result must be what `anydoc --text-only` produces: with the
    // models missing that is no output at all, plus the text-layer diagnosis.
    let cli = run_cli(&["--text-only", input.to_str().expect("utf-8 fixture path")], &[]);
    assert!(!cli.status.success(), "text-only unexpectedly converted a scanned page");
    assert!(cli.stdout.is_empty(), "text-only wrote output for a scanned page");
    let served = std::fs::read(&output).unwrap_or_default();
    assert_eq!(served, cli.stdout, "serve and `anydoc --text-only` disagree");
    let cli_error = String::from_utf8(cli.stderr).expect("utf-8 CLI stderr");
    let cli_error = cli_error.strip_prefix("anydoc: ").expect("anydoc error prefix").trim_end();
    assert!(
        message(&response).contains(&format!("({cli_error})")),
        "the fallback lost the text-layer diagnosis: {response}"
    );
}
