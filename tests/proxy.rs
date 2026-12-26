//! The executable proxy's transport and exit status over real pipes.

use std::io::Write;
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_lsp-touchstone");

fn proxy(script: &str) -> Child {
    proxy_with(&[], script)
}

fn proxy_with(options: &[&str], script: &str) -> Child {
    Command::new(BIN)
        .args(["proxy", "run-proxy"])
        .args(options)
        .args(["--server-command-args", "sh", "-c", script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

fn finish(mut child: Child) -> Output {
    let deadline = Instant::now() + Duration::from_secs(10);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("proxy did not exit");
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}

#[test]
fn forwards_body_bytes_and_reaps_the_server_after_editor_eof() {
    let mut child = proxy("exec cat");
    let input = b"Content-Length: 3\r\n\r\n\"\xff\"Content-Length: 2\r\n\r\n{}";
    child.stdin.take().unwrap().write_all(input).unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(output.stdout, input);
}

#[test]
fn server_exit_does_not_wait_for_the_editors_stdin() {
    // Keep a separate handle alive until after the proxy has finished.
    let mut child = proxy("exit 7");
    let editor = child.stdin.take().unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(7), "{output:?}");
    drop(editor);
}

#[test]
fn fatal_server_framing_stops_a_server_still_waiting_for_input() {
    let mut child =
        proxy("printf 'Content-Type: application/vscode-jsonrpc\\r\\n\\r\\n'; exec cat >/dev/null");
    let editor = child.stdin.take().unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    drop(editor);
}

#[test]
fn a_server_ended_by_a_signal_gives_128_plus_the_signal() {
    let mut child = proxy("kill -9 $$");
    let editor = child.stdin.take().unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(128 + 9), "{output:?}");
    drop(editor);
}

#[test]
fn the_last_stderr_line_of_a_server_is_forwarded() {
    let output = finish(proxy("seq 2000 >&2; echo last >&2; exit 1"));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.ends_with(b"2000\nlast\n"), "{output:?}");
}

#[test]
fn only_a_framing_violation_explains_a_254_on_stderr() {
    let marker =
        "lsp-touchstone: the framing from Server cannot be read further: framing/content-too-large";
    let child = proxy("exit 254");
    let output = finish(child);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    let mut child = proxy_with(
        &["--max-content-bytes", "4"],
        "printf 'Content-Length: 5\\r\\n\\r\\n12345'; exec cat >/dev/null",
    );
    let editor = child.stdin.take().unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.starts_with(marker), "{stderr}");
    drop(editor);
}

#[test]
fn the_shutdown_grace_can_be_shortened() {
    let mut child = proxy_with(&["--shutdown-grace-seconds", "0"], "exec sleep 60");
    let started = Instant::now();
    drop(child.stdin.take());
    let output = finish(child);
    assert_eq!(output.status.code(), Some(255), "{output:?}");
    assert!(started.elapsed() < Duration::from_secs(4));
}

#[test]
fn fatal_editor_framing_stops_the_server_instead_of_inheriting_success() {
    let mut child = proxy("exec cat >/dev/null");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Content-Length: 2\r\nContent-Length: 3\r\n\r\n{}")
        .unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
}

#[test]
fn reports_a_broken_editor_output_pipe_as_an_io_failure() {
    let mut child = proxy("cat >/dev/null; printf 'Content-Length: 2\\r\\n\\r\\n{}'");
    drop(child.stdout.take());
    drop(child.stdin.take());
    let output = finish(child);
    assert_eq!(output.status.code(), Some(255), "{output:?}");
    assert!(
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("writing to Client:")
    );
}

#[test]
fn framing_cli_reports_distinct_usage_violation_and_read_failures() {
    let usage = Command::new(BIN)
        .args(["framing", "check-frames"])
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(252));

    let missing = Command::new(BIN)
        .args([
            "framing",
            "check-frames",
            "--input-file",
            "/dev/null/not-a-file",
        ])
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(255));

    let mut child = Command::new(BIN)
        .args(["framing", "check-frames", "--input-file", "/dev/stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Content-Length: 2\r\n\r\n{")
        .unwrap();
    let output = finish(child);
    assert_eq!(output.status.code(), Some(254), "{output:?}");
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["Fatal"]["Code"], "framing/unexpected-eof-in-body");
    assert_eq!(report["Fatal"]["Offset"], 21);
}

#[test]
fn strict_server_does_not_dispatch_the_lossy_rendering_of_a_frame() {
    let mut child = Command::new(BIN)
        .args(["server", "run-server"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let malformed_exit = b"{\"jsonrpc\":\"2.0\",\"method\":\"exit\",\"params\":{\"bad\":\"\xff\"}}";
    let initialize = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"capabilities\":{},\"processId\":null,\"rootUri\":null}}";
    let initialized = b"{\"jsonrpc\":\"2.0\",\"method\":\"initialized\",\"params\":{}}";
    let shutdown = b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"shutdown\"}";
    let exit = b"{\"jsonrpc\":\"2.0\",\"method\":\"exit\"}";
    for body in [
        malformed_exit.as_slice(),
        initialize,
        initialized,
        shutdown,
        exit,
    ] {
        lsp_touchstone::session::write_frame(&mut stdin, body).unwrap();
    }
    drop(stdin);
    let output = finish(child);
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let mut frames = lsp_touchstone::framing::FrameReader::new(output.stdout.as_slice());
    let mut ids = Vec::new();
    while let Some(frame) = frames.read_frame().unwrap() {
        let response: Value = serde_json::from_slice(&frame.body).unwrap();
        if let Some(id) = response.get("id") {
            ids.push(id.clone());
        }
    }
    assert_eq!(ids, [1, 2]);
}
