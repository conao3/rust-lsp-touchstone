//! The scoring commands end to end: the strict client scored as a client against the strict
//! server, and a record replayed to the findings that only the end of its session decides.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_lsp-touchstone");

fn scratch(name: &str) -> PathBuf {
    static NEXT_SCRATCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "lsp-touchstone-check-{name}-{}-{}",
        std::process::id(),
        NEXT_SCRATCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> (Option<i32>, Value) {
    let output = Command::new(BIN).args(args).output().unwrap();
    let report = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{err}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    (output.status.code(), report)
}

fn codes(report: &Value) -> Vec<(u64, String, String)> {
    report["Findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            (
                f["Seq"].as_u64().unwrap(),
                f["Code"].as_str().unwrap().to_string(),
                f["Source"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn the_strict_client_scores_clean_as_a_client_of_the_strict_server() {
    let dir = scratch("pair");
    let client_record = dir.join("client.ndjson");
    let server_record = dir.join("server.ndjson");
    let (code, report) = run(&[
        "check",
        "check-client",
        "--record-file",
        client_record.to_str().unwrap(),
        "--client-command-args",
        BIN,
        "check",
        "check-server",
        "--record-file",
        server_record.to_str().unwrap(),
        "--open-file",
        "tests/agents/sample.tch",
        "--language-id",
        "rust",
        "--settle-seconds",
        "0",
        "--server-command-args",
        BIN,
        "server",
        "run-server",
    ]);
    assert_eq!(code, Some(0), "{report:#}");
    assert_eq!(report["Errors"], 0);
    assert_eq!(report["Warnings"], 0);
    assert_eq!(report["CommandExitCode"], 0);
    assert_eq!(report["Sessions"].as_array().unwrap().len(), 1);
    let rules = report["Rules"].as_array().unwrap();
    assert!(rules.iter().all(|r| r["Outcome"] == "no-finding"));

    let (code, again) = run(&[
        "check",
        "check-record",
        "--record-file",
        server_record.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(0), "{again:#}");
    assert!(again["Sessions"][0]["Messages"].as_u64().unwrap() >= 10);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_replayed_record_gets_the_findings_of_its_end() {
    let dir = scratch("replay");
    let record = dir.join("record.ndjson");
    let line = |seq: u64, direction: &str, body: Value| {
        json!({"SessionId": 7, "Seq": seq, "Direction": direction, "Offset": 0, "Body": body.to_string(), "Findings": [], "Auto": false}).to_string()
    };
    let lines = [
        line(
            1,
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        ),
        line(
            2,
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        ),
        line(
            3,
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ),
        line(
            4,
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/documentSymbol", "params": {"textDocument": {"uri": "file:///a"}}}),
        ),
    ];
    fs::write(&record, lines.join("\n") + "\n").unwrap();
    let (code, report) = run(&[
        "check",
        "check-record",
        "--record-file",
        record.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(254), "{report:#}");
    assert_eq!(
        codes(&report),
        vec![
            (
                1,
                "lifecycle/shutdown-not-sent".to_string(),
                "replay".to_string()
            ),
            (
                4,
                "capability/server-did-not-declare".to_string(),
                "replay".to_string()
            ),
            (
                4,
                "jsonrpc/request-never-answered".to_string(),
                "replay".to_string()
            ),
        ]
    );
    let violated: Vec<&str> = report["Rules"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["Outcome"] == "violated")
        .map(|r| r["Code"].as_str().unwrap())
        .collect();
    assert_eq!(
        violated,
        vec![
            "jsonrpc/request-never-answered",
            "capability/server-did-not-declare"
        ]
    );

    fs::write(&record, "").unwrap();
    let output = Command::new(BIN)
        .args([
            "check",
            "check-record",
            "--record-file",
            record.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(255));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn findings_count_for_the_side_they_are_about() {
    let dir = scratch("party");
    let record = dir.join("record.ndjson");
    let line = |seq: u64, direction: &str, body: Value| {
        json!({"SessionId": 3, "Seq": seq, "Direction": direction, "Offset": 0, "Body": body.to_string(), "Findings": [], "Auto": false}).to_string()
    };
    let lines = [
        line(
            1,
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        ),
        line(
            2,
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        ),
        line(
            3,
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ),
        line(
            4,
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 1, "method": "workspace/configuration", "params": {"items": [{}]}}),
        ),
    ];
    fs::write(&record, lines.join("\n") + "\n").unwrap();
    let path = record.to_str().unwrap();
    let parties = |report: &Value| -> Vec<(String, String)> {
        report["Findings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| {
                (
                    f["Code"].as_str().unwrap().to_string(),
                    f["Party"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };

    let (code, client) = run(&[
        "check",
        "check-record",
        "--target",
        "client",
        "--record-file",
        path,
    ]);
    assert_eq!(code, Some(254), "{client:#}");
    assert_eq!(
        parties(&client),
        vec![
            (
                "lifecycle/shutdown-not-sent".to_string(),
                "client".to_string()
            ),
            (
                "capability/client-did-not-declare".to_string(),
                "server".to_string()
            ),
            (
                "jsonrpc/request-never-answered".to_string(),
                "client".to_string()
            ),
        ]
    );
    assert_eq!(client["Errors"], 1);
    assert_eq!(client["Warnings"], 1);
    assert_eq!(client["CounterpartFindings"], 1);

    let (code, server) = run(&[
        "check",
        "check-record",
        "--target",
        "server",
        "--record-file",
        path,
    ]);
    assert_eq!(code, Some(254), "{server:#}");
    assert_eq!(server["Errors"], 1);
    assert_eq!(server["CounterpartFindings"], 2);

    fs::write(
        &record,
        lines.join("\n")
            + "\n"
            + &json!({"SessionEnd": {"SessionId": 3, "EndedBy": "server", "ExitCode": 1}})
                .to_string()
            + "\n",
    )
    .unwrap();
    let (_, ended) = run(&[
        "check",
        "check-record",
        "--target",
        "client",
        "--record-file",
        path,
    ]);
    assert_eq!(ended["Sessions"][0]["EndedBy"], "server");
    assert!(parties(&ended).contains(&(
        "lifecycle/server-exited-without-exit".to_string(),
        "server".to_string()
    )));
    assert!(
        !parties(&ended)
            .iter()
            .any(|(code, _)| code == "lifecycle/shutdown-not-sent")
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_server_that_exits_early_is_scored() {
    let dir = scratch("early-exit");
    let record = dir.join("record.ndjson");
    let script = r#"
        read -r header
        len=$(printf '%s' "$header" | tr -d '\r' | sed 's/Content-Length: *//')
        read -r _blank
        dd bs=1 count="$len" of=/dev/null 2>/dev/null
        body='{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}'
        printf 'Content-Length: %d\r\n\r\n%s' "${#body}" "$body"
        sleep 0.2
        exit 3
    "#;
    let (code, report) = run(&[
        "check",
        "check-server",
        "--record-file",
        record.to_str().unwrap(),
        "--settle-seconds",
        "1",
        "--server-command-args",
        "sh",
        "-c",
        script,
    ]);
    assert_eq!(code, Some(0), "{report:#}");
    assert_eq!(report["CommandExitCode"], 3);
    assert_eq!(report["Errors"], 0);
    assert_eq!(report["Warnings"], 1);
    let findings = report["Findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| {
            f["Code"] == "lifecycle/server-exited-without-exit" && f["Party"] == "server"
        }),
        "{report:#}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn a_client_that_does_not_exit_is_scored_at_its_timeout() {
    let dir = scratch("timeout");
    let record = dir.join("client.ndjson");
    let check = |script: &str| {
        Command::new(BIN)
            .args(["check", "check-client", "--timeout-seconds", "1"])
            .args(["--record-file", record.to_str().unwrap()])
            .args(["--client-command-args", "sh", "-c", script])
            .output()
            .unwrap()
    };
    // The strict server records its first messages, then the client hangs.
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}"#;
    let script = format!(
        "{{ printf 'Content-Length: {}\\r\\n\\r\\n%s' '{body}'; sleep 60; }} | '{BIN}' server run-server",
        body.len()
    );
    let output = check(&script);
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(255), "{report:#}");
    assert_eq!(report["TimedOut"], true);
    assert!(report["CommandExitCode"].is_null());
    assert_eq!(report["Errors"], 0, "{report:#}");
    assert!(report["Sessions"][0]["Messages"].as_u64().unwrap() >= 2);

    let output = check("sleep 60");
    assert_eq!(output.status.code(), Some(255));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("was stopped after 1 seconds without a session"),
        "{stderr}"
    );
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn check_frames_takes_a_file_url_and_a_content_limit() {
    let dir = scratch("frames");
    let stream = dir.join("stream.bin");
    fs::write(&stream, "Content-Length: 5\r\n\r\n[1,2]").unwrap();
    let url = format!("file://{}", stream.display());
    let (code, result) = run(&["framing", "check-frames", "--input-file", &url]);
    assert_eq!(code, Some(0), "{result:#}");
    let (code, result) = run(&[
        "framing",
        "check-frames",
        "--no-debug",
        "--max-content-bytes",
        "4",
        "--input-file",
        &url,
    ]);
    assert_eq!(code, Some(254), "{result:#}");
    assert_eq!(result["Fatal"]["Code"], "framing/content-too-large");
    fs::remove_dir_all(dir).unwrap();
}

/// The methods of the requests `run-server` sends to a client that declared nothing.
fn probes(options: &[&str]) -> Vec<String> {
    let mut child = Command::new(BIN)
        .args(["server", "run-server"])
        .args(options)
        .env("LSP_TOUCHSTONE_PROBE_UNDECLARED_REQUESTS", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for body in [
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":null,"capabilities":{}}}"#,
        r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#,
    ] {
        lsp_touchstone::session::write_frame(&mut stdin, body.as_bytes()).unwrap();
    }
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(!output.stdout.is_empty(), "{output:?}");
    let mut reader = lsp_touchstone::framing::FrameReader::new(output.stdout.as_slice());
    let mut methods = Vec::new();
    while let Some(frame) = reader.read_frame().unwrap() {
        let message: Value = serde_json::from_slice(&frame.body).unwrap();
        if message.get("id").is_some()
            && let Some(method) = message["method"].as_str()
        {
            methods.push(method.to_string());
        }
    }
    methods
}

#[test]
fn a_no_option_overrides_the_environment_variable() {
    let register = "client/registerCapability".to_string();
    assert!(probes(&[]).contains(&register));
    assert_eq!(
        probes(&["--no-probe-undeclared-requests"]),
        Vec::<String>::new()
    );
    assert!(
        probes(&[
            "--no-probe-undeclared-requests",
            "--probe-undeclared-requests"
        ])
        .contains(&register)
    );
}

#[test]
fn check_frames_reads_piped_stdin_for_dev_stdin() {
    let mut child = Command::new(BIN)
        .args(["framing", "check-frames", "--input-file", "/dev/stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Content-Length: 2\r\n\r\n{}")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let result: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "{err}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(output.status.code(), Some(0), "{result:#}");
    assert_eq!(result["Frames"].as_array().unwrap().len(), 1);
    assert!(result["Fatal"].is_null());
}

#[test]
fn replay_reports_handshake_misordering_on_the_client_only() {
    let dir = scratch("handshake");
    let record = dir.join("record.ndjson");
    let messages = [
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        ),
        (
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "$/early"}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 2, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        ),
        (
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 2, "result": {"capabilities": {}}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown"}),
        ),
        (
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 3, "result": null}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "exit"}),
        ),
    ];
    let mut out = fs::File::create(&record).unwrap();
    for (i, (direction, body)) in messages.into_iter().enumerate() {
        writeln!(out, "{}", json!({"SessionId": 1, "Seq": i + 1, "Direction": direction, "Body": body.to_string(), "Findings": []})).unwrap();
    }
    drop(out);
    let args = [
        "check",
        "check-record",
        "--record-file",
        record.to_str().unwrap(),
        "--target",
    ];
    let (code, client) = run(&[args.as_slice(), &["client"]].concat());
    assert_eq!(code, Some(254), "{client:#}");
    assert_eq!(client["Errors"], 3);
    assert_eq!(
        codes(&client),
        vec![
            (
                3,
                "lifecycle/client-message-before-initialized".into(),
                "replay".into()
            ),
            (5, "lifecycle/initialized-repeated".into(), "replay".into()),
            (6, "lifecycle/initialize-repeated".into(), "replay".into()),
        ]
    );
    let (code, server) = run(&[args.as_slice(), &["server"]].concat());
    assert_eq!(code, Some(0), "{server:#}");
    assert_eq!(server["CounterpartFindings"], 3);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn lossy_frames_do_not_change_the_state_of_a_replayed_session() {
    let dir = scratch("lossy-frame");
    let record = dir.join("record.ndjson");
    let mut out = fs::File::create(&record).unwrap();
    let messages = [
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}),
        ),
        (
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {}}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "id": 2, "method": "shutdown"}),
        ),
        (
            "server-to-client",
            json!({"jsonrpc": "2.0", "id": 2, "result": null}),
        ),
        (
            "client-to-server",
            json!({"jsonrpc": "2.0", "method": "exit", "params": {"bad": "�"}}),
        ),
    ];
    for (i, (direction, body)) in messages.into_iter().enumerate() {
        let findings = if i == 5 {
            json!([{"Code": "framing/content-not-utf8", "Severity": "error", "Message": "invalid UTF-8"}])
        } else {
            json!([])
        };
        writeln!(out, "{}", json!({"SessionId": 1, "Seq": i + 1, "Direction": direction, "Body": body.to_string(), "Findings": findings})).unwrap();
    }
    writeln!(
        out,
        "{}",
        json!({"SessionEnd": {"SessionId": 1, "EndedBy": "client"}})
    )
    .unwrap();
    drop(out);
    let (code, report) = run(&[
        "check",
        "check-record",
        "--record-file",
        record.to_str().unwrap(),
    ]);
    assert_eq!(code, Some(254), "{report:#}");
    assert_eq!(
        codes(&report),
        vec![
            (4, "lifecycle/exit-not-sent".into(), "replay".into()),
            (6, "framing/content-not-utf8".into(), "record".into()),
        ]
    );
    fs::remove_dir_all(dir).unwrap();
}
