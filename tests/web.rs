//! Integration tests for the web UI router and GraphQL API.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::Arc;
use std::time::Duration;

use lsp_touchstone::monitor::{Event, Monitor, SessionInfo, SessionState};
use lsp_touchstone::web::{self, AppState, UiMode};
use serde_json::{Value, json};
use tokio::sync::broadcast;

fn make_state(mode: UiMode) -> (AppState, broadcast::Sender<Event>) {
    let (events, _) = broadcast::channel(64);
    let state = match mode {
        UiMode::Client => AppState::new(None).unwrap(),
        UiMode::Proxy | UiMode::Server => {
            let monitor = Arc::new(Monitor::new(1, vec![], false, events.clone(), None));
            AppState::observing(mode, monitor, events.clone()).unwrap()
        }
    };
    (state, events)
}

struct Ui {
    host: String,
    token: String,
}

fn start(mode: UiMode) -> Ui {
    let (state, _) = make_state(mode);
    let url = web::serve_in_background(state, 0).unwrap();
    let (host, token) = url
        .strip_prefix("http://")
        .and_then(|rest| rest.split_once("/?token="))
        .unwrap();
    Ui {
        host: host.to_string(),
        token: token.to_string(),
    }
}

fn http_request(
    host_port: &str,
    method: &str,
    path: &str,
    host_header: &str,
    origin: Option<&str>,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(host_port).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let payload = body.unwrap_or("");
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\n");
    if let Some(origin) = origin {
        req.push_str(&format!("Origin: {origin}\r\n"));
    }
    if let Some(token) = token {
        req.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        ));
    }
    req.push_str("\r\n");
    req.push_str(payload);
    stream.write_all(req.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    let (head, resp_body) = response.split_once("\r\n\r\n").unwrap();
    let status = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, resp_body.to_string())
}

fn post_gql(ui: &Ui, host_header: &str, origin: Option<&str>, query: &str) -> (u16, Value) {
    let body = serde_json::to_string(&json!({"query": query})).unwrap();
    let (status, resp_body) = http_request(
        &ui.host,
        "POST",
        "/api/graphql",
        host_header,
        origin,
        Some(&ui.token),
        Some(&body),
    );
    let json = serde_json::from_str(&resp_body).unwrap_or(Value::Null);
    (status, json)
}

#[test]
fn index_embeds_package_version() {
    let ui = start(UiMode::Client);
    let (status, html) = http_request(&ui.host, "GET", "/", &ui.host, None, None, None);
    assert_eq!(status, 200);
    assert!(!html.contains("__LSP_TOUCHSTONE_VERSION__"));
    assert!(html.contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn rejects_bad_host_and_origin() {
    let ui = start(UiMode::Client);
    let (status, _) = post_gql(&ui, "evil.example", None, "{ environment { mode } }");
    assert_eq!(status, 403);

    let (status, _) = post_gql(
        &ui,
        &ui.host,
        Some("http://evil.example"),
        "{ environment { mode } }",
    );
    assert_eq!(status, 403);
}

#[test]
fn the_api_needs_the_token_of_the_url() {
    let ui = start(UiMode::Client);
    let body = r#"{"query": "{ environment { version } }"}"#;
    let post = |token: Option<&str>| {
        http_request(
            &ui.host,
            "POST",
            "/api/graphql",
            &ui.host,
            None,
            token,
            Some(body),
        )
    };
    assert_eq!(post(None).0, 401);
    assert_eq!(post(Some("wrong")).0, 401);
    assert_eq!(post(Some(&ui.token[1..])).0, 401);
    let (status, answer) = post(Some(&ui.token));
    assert_eq!(status, 200);
    assert!(answer.contains(env!("CARGO_PKG_VERSION")), "{answer}");

    let (_, html) = http_request(&ui.host, "GET", "/", &ui.host, None, None, None);
    assert!(!html.contains(&ui.token));
}

/// Opens the subscription socket, sends `init` as its first message and returns the answer.
fn websocket_init(ui: &Ui, init: &Value) -> String {
    let mut stream = TcpStream::connect(&ui.host).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write!(
        stream,
        "GET /api/graphql HTTP/1.1\r\nHost: {}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Protocol: graphql-transport-ws\r\n\r\n",
        ui.host
    )
    .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8];
    while !head.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 101"));
    // A masked text frame with an all-zero mask and a 16-bit length.
    let payload = init.to_string();
    let mut frame = vec![0x81, 0x80 | 126];
    frame.extend((payload.len() as u16).to_be_bytes());
    frame.extend([0; 4]);
    frame.extend(payload.as_bytes());
    stream.write_all(&frame).unwrap();
    let mut answer = [0u8; 256];
    let n = stream.read(&mut answer).unwrap();
    String::from_utf8_lossy(&answer[..n]).into_owned()
}

#[test]
fn subscriptions_need_the_token_in_connection_init() {
    let ui = start(UiMode::Client);
    let pad = "x".repeat(126);
    let init =
        |token: &str| json!({"type": "connection_init", "payload": {"token": token, "pad": pad}});
    let accepted = websocket_init(&ui, &init(&ui.token));
    assert!(accepted.contains("connection_ack"), "{accepted}");
    let refused = websocket_init(&ui, &init("wrong"));
    assert!(refused.contains("missing or wrong token"), "{refused}");
    let missing = websocket_init(&ui, &json!({"type": "connection_init", "pad": pad}));
    assert!(!missing.contains("connection_ack"), "{missing}");
}

#[test]
fn open_file_and_messages_stay_in_their_bounds() {
    let ui = start(UiMode::Client);
    let gql = |query: &str| post_gql(&ui, &ui.host, None, query).1;
    gql(
        r#"mutation { startServer(input: { command: ["sleep", "60"], autoRespond: false }) { id } }"#,
    );
    for path in [
        "/etc/hostname",
        "/etc/passwd",
        "../../../../../../etc/passwd",
    ] {
        let answer = gql(&format!(
            r#"mutation {{ openFile(path: "{path}", languageId: "x") {{ seq }} }}"#
        ));
        assert!(answer["errors"].is_array(), "{path}: {answer}");
    }
    for _ in 0..3 {
        gql(r#"mutation { sendRaw(body: "{}") { seq } }"#);
    }
    let page = gql("{ messages(afterSeq: 1, limit: 1) { seq } }");
    assert_eq!(page["data"]["messages"], json!([{"seq": 2}]), "{page}");
    gql("mutation { stopServer { id } }");
}

#[test]
fn watch_only_modes_reject_all_mutations() {
    let mutations = [
        r#"mutation { startServer(input: { command: ["cat"] }) { id } }"#,
        r#"mutation { stopServer { id } }"#,
        r#"mutation { sendRequest(method: "shutdown") { seq } }"#,
        r#"mutation { sendNotification(method: "exit") { seq } }"#,
        r#"mutation { sendRaw(body: "{}") { seq } }"#,
        r#"mutation { openFile(path: "Cargo.toml", languageId: "toml") { seq } }"#,
    ];
    for mode in [UiMode::Proxy, UiMode::Server] {
        let ui = start(mode);
        for query in mutations {
            let (status, payload) = post_gql(&ui, &ui.host, None, query);
            assert_eq!(status, 200);
            assert!(
                payload["errors"].as_array().is_some_and(|e| !e.is_empty()),
                "expected mutation error for {query}: {payload}"
            );
        }
    }
}

#[test]
fn client_mode_executes_session_lifecycle() {
    let ui = start(UiMode::Client);
    let (status, started) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { startServer(input: { command: ["cat"], autoRespond: false }) { id state } }"#,
    );
    assert_eq!(status, 200);
    assert_eq!(
        started["data"]["startServer"]["state"], "RUNNING",
        "{started}"
    );

    let (status, req) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { sendRequest(method: "initialize", params: "{\"processId\":null,\"rootUri\":null,\"capabilities\":{}}") { seq } }"#,
    );
    assert_eq!(status, 200);
    assert!(
        req["data"]["sendRequest"]["seq"].as_u64().is_some(),
        "{req}"
    );

    let (status, notif) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { sendNotification(method: "initialized", params: "{}") { seq } }"#,
    );
    assert_eq!(status, 200);
    assert!(
        notif["data"]["sendNotification"]["seq"].as_u64().is_some(),
        "{notif}"
    );

    let (status, raw) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { sendRaw(body: "{}") { seq } }"#,
    );
    assert_eq!(status, 200);
    assert!(raw["data"]["sendRaw"]["seq"].as_u64().is_some(), "{raw}");

    let (status, opened) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { openFile(path: "Cargo.toml", languageId: "toml") { seq } }"#,
    );
    assert_eq!(status, 200);
    assert!(
        opened["data"]["openFile"]["seq"].as_u64().is_some(),
        "{opened}"
    );

    let (status, stopped) = post_gql(
        &ui,
        &ui.host,
        None,
        r#"mutation { stopServer { id state } }"#,
    );
    assert_eq!(status, 200);
    assert_eq!(
        stopped["data"]["stopServer"]["state"], "EXITED",
        "{stopped}"
    );
}

#[tokio::test]
async fn subscription_stream_terminates_on_lag() {
    use futures_util::StreamExt;

    let (events, _) = broadcast::channel(8);
    let monitor = Arc::new(Monitor::new(1, vec![], false, events.clone(), None));
    let state = Arc::new(AppState::observing(UiMode::Proxy, monitor, events.clone()).unwrap());
    let schema = web::schema(state);
    let mut stream = schema.execute_stream("subscription { sessionChanged { id } }");

    // Force the subscription future to subscribe before overflowing the channel.
    let _ = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;

    for id in 0..64u64 {
        let _ = events.send(Event::Session(SessionInfo {
            id,
            command: vec![],
            state: SessionState::Running,
            exit_code: None,
            auto_respond: false,
        }));
    }
    let result = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("stream must terminate promptly after lagging");
    assert!(
        result.is_none(),
        "expected stream termination, got {result:?}"
    );
}
