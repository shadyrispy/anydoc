//! CLI contract tests: the batch layout `ocrscan` depends on.

use std::path::{Path, PathBuf};
use std::process::Command;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "anydoc-cli-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn anydoc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_anydoc"))
}

#[test]
fn version_prints_one_token_without_build_suffix() {
    let output = anydoc().arg("--version").output().unwrap();
    assert!(output.status.success(), "--version failed: {}", output.status);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, format!("anydoc {}\n", env!("CARGO_PKG_VERSION")));
    assert_eq!(stdout.split_whitespace().count(), 2, "{stdout:?}");
    assert!(!stdout.contains("dev") && !stdout.contains('+'), "{stdout:?}");
}

#[test]
fn directory_input_writes_one_markdown_per_file() {
    let root = scratch("batch");
    let input = root.join("in");
    std::fs::create_dir_all(input.join("nested")).unwrap();
    std::fs::write(input.join("page_0001.csv"), "a,b\n1,2\n").unwrap();
    std::fs::write(input.join("nested/page_0002.csv"), "c,d\n3,4\n").unwrap();

    let output = root.join("out");
    let status = anydoc().arg(&input).arg("-o").arg(&output).arg("--text-only").status().unwrap();
    assert!(status.success(), "batch conversion failed: {status}");

    assert!(output.join("page_0001.md").is_file());
    assert!(output.join("nested/page_0002.md").is_file());
    let body = std::fs::read_to_string(output.join("page_0001.md")).unwrap();
    assert!(body.contains("| a | b |"), "unexpected markdown: {body}");
}

#[test]
fn single_file_prints_to_stdout() {
    let root = scratch("single");
    let file = root.join("one.csv");
    std::fs::write(&file, "x,y\n5,6\n").unwrap();

    let output = anydoc().arg(&file).arg("--text-only").output().unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("| x | y |"), "unexpected stdout: {stdout}");
}

#[test]
fn empty_directory_is_a_usage_error() {
    let root = scratch("empty");
    let input = root.join("in");
    std::fs::create_dir_all(&input).unwrap();
    let status = anydoc().arg(&input).arg("--text-only").status().unwrap();
    assert_eq!(status.code(), Some(2));
}

#[test]
fn unsupported_file_keeps_no_output() {
    let root = scratch("unsupported");
    let file = root.join("note.txt");
    std::fs::write(&file, "plain text").unwrap();
    let output = root.join("out.md");
    let status =
        anydoc().arg(&file).arg("-o").arg(Path::new(&output)).arg("--text-only").status().unwrap();
    assert_eq!(status.code(), Some(1));
    assert!(!output.exists());
}
