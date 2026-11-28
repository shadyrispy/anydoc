//! `anydoc --serve` protocol tests: one JSON request per line in, one JSON
//! response per line out, and a loop that survives failing jobs.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// A valid 4x4 RGB PNG (solid `rgb(200, 40, 60)`), 73 bytes.
const PNG_4X4: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x02, 0x00, 0x00, 0x00, 0x26, 0x93, 0x09,
    0x29, 0x00, 0x00, 0x00, 0x10, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x38, 0xa1, 0x61, 0x03,
    0x47, 0x0c, 0xc4, 0x71, 0x00, 0xf0, 0x83, 0x12, 0xc1, 0xd1, 0x5f, 0xde, 0x61, 0x00, 0x00, 0x00,
    0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

/// Minimal unique directory under the system temp dir; removed on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("anydoc-serve-{}-{name}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A running `anydoc --serve`, with a background stdout reader so a missing
/// response cannot hang the test forever.
struct Serve {
    child: Child,
    stdin: Option<ChildStdin>,
    responses: Receiver<String>,
}

impl Serve {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_anydoc"))
            .arg("--serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn anydoc --serve");
        let stdin = child.stdin.take().expect("serve stdin");
        let stdout = child.stdout.take().expect("serve stdout");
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
        Self { child, stdin: Some(stdin), responses }
    }

    fn send(&mut self, request: Value) {
        let stdin = self.stdin.as_mut().expect("serve stdin open");
        writeln!(stdin, "{request}").expect("write request");
        stdin.flush().expect("flush request");
    }

    fn recv(&self) -> Value {
        let line = self
            .responses
            .recv_timeout(Duration::from_secs(20))
            .expect("timed out waiting for a serve response");
        serde_json::from_str(&line)
            .unwrap_or_else(|error| panic!("invalid response JSON {line:?}: {error}"))
    }

    /// Closes stdin (EOF) and waits for a clean exit.
    fn finish(mut self) -> std::process::ExitStatus {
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
    let dir = TempDir::new("two-jobs");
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
    let dir = TempDir::new("survives-bad-job");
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
    let dir = TempDir::new("text-only-per-request");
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
    assert!(
        first_code == 1 || first_code == 3,
        "unexpected code {first_code}: {first}"
    );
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