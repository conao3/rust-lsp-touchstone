use super::sync::collect_ranges;
use super::*;
use serde_json::json;

struct Fixture {
    monitor: Monitor,
    next_id: i64,
}

impl Fixture {
    fn new(client: Value, server: Value) -> Fixture {
        let (events, _) = broadcast::channel(64);
        let mut fixture = Fixture {
            monitor: Monitor::new(1, vec![], false, events, None),
            next_id: 100,
        };
        fixture.client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": client}}));
        fixture.server(json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": server}}));
        fixture.client(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}));
        fixture
    }

    fn send(&mut self, direction: Direction, message: Value) -> Vec<&'static str> {
        self.monitor
            .observe(direction, message.to_string(), 0, Vec::new(), false)
            .findings
            .iter()
            .map(|f| f.code)
            .collect()
    }

    fn client(&mut self, message: Value) -> Vec<&'static str> {
        self.send(Direction::ClientToServer, message)
    }

    fn server(&mut self, message: Value) -> Vec<&'static str> {
        self.send(Direction::ServerToClient, message)
    }

    fn client_request(&mut self, method: &str, params: Value) -> Vec<&'static str> {
        self.next_id += 1;
        let id = self.next_id;
        self.client(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
    }

    fn notify(&mut self, method: &str, params: Value) -> Vec<&'static str> {
        self.client(json!({"jsonrpc": "2.0", "method": method, "params": params}))
    }

    fn open(&mut self, text: &str) {
        assert!(
            self.notify(
                "textDocument/didOpen",
                json!({"textDocument": {"uri": "file:///a", "languageId": "rust", "version": 1, "text": text}})
            )
            .is_empty()
        );
    }
}

fn range(l1: u64, c1: u64, l2: u64, c2: u64) -> Value {
    json!({"start": {"line": l1, "character": c1}, "end": {"line": l2, "character": c2}})
}

#[test]
fn types_are_checked_against_the_model() {
    let mut f = Fixture::new(json!({}), json!({"hoverProvider": true}));
    assert_eq!(
        f.client_request(
            "textDocument/hover",
            json!({"textDocument": {"uri": "file:///a"}})
        ),
        vec!["types/missing-property"]
    );
    assert_eq!(
        f.client(json!({"jsonrpc": "2.0", "method": "textDocument/hover", "params": {}})),
        vec![
            "types/wrong-message-kind",
            "types/missing-property",
            "types/missing-property"
        ]
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": 5, "method": "textDocument/hover", "params": {"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}})),
        vec!["types/wrong-direction"]
    );
    assert_eq!(
        f.notify("x/custom", json!({})),
        vec!["types/unknown-method"]
    );
    assert!(f.notify("$/custom", json!({})).is_empty());
}

#[test]
fn results_are_checked_against_the_request() {
    let mut f = Fixture::new(json!({}), json!({"hoverProvider": true}));
    f.client_request(
        "textDocument/hover",
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": {"contents": 1}})),
        vec!["types/no-alternative-matches"]
    );
}

#[test]
fn capabilities_are_checked_both_ways() {
    let mut f = Fixture::new(
        json!({"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": false}}}),
        json!({}),
    );
    assert_eq!(
        f.client_request(
            "textDocument/hover",
            json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}})
        ),
        vec!["capability/server-did-not-declare"]
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": 7, "method": "workspace/diagnostic/refresh"})),
        vec!["capability/client-did-not-declare"]
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": 8, "method": "client/registerCapability", "params": {"registrations": [{"id": "r", "method": "workspace/didChangeWatchedFiles", "registerOptions": {"watchers": []}}]}})),
        vec!["capability/dynamic-registration-not-supported"]
    );
}

#[test]
fn a_dynamic_registration_declares_the_server_capability() {
    let mut f = Fixture::new(
        json!({"textDocument": {"hover": {"dynamicRegistration": true}}}),
        json!({}),
    );
    assert!(
        f.server(json!({"jsonrpc": "2.0", "id": 8, "method": "client/registerCapability", "params": {"registrations": [{"id": "r", "method": "textDocument/hover"}]}}))
            .is_empty()
    );
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
    let reply = |id| json!({"jsonrpc": "2.0", "id": id, "result": null});
    f.client(json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -32603, "message": "refused"}}));
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
    f.server(json!({"jsonrpc": "2.0", "id": 9, "method": "client/registerCapability", "params": {"registrations": [{"id": "r", "method": "textDocument/hover"}]}}));
    assert!(f.client(reply(9)).is_empty());
    assert!(hover(&mut f).is_empty());

    let unregister = |id| json!({"jsonrpc": "2.0", "id": id, "method": "client/unregisterCapability", "params": {"unregisterations": [{"id": "r", "method": "textDocument/hover"}]}});
    f.server(unregister(10));
    f.client(json!({"jsonrpc": "2.0", "id": 10, "error": {"code": -32603, "message": "refused"}}));
    assert!(hover(&mut f).is_empty());
    f.server(unregister(11));
    assert!(f.client(reply(11)).is_empty());
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
}

#[test]
fn the_client_can_retry_an_initialize_error_that_allows_it() {
    let (events, _) = broadcast::channel(64);
    let mut f = Fixture {
        monitor: Monitor::new(1, vec![], false, events, None),
        next_id: 100,
    };
    assert!(
        f.client_request(
            "initialize",
            json!({"processId": null, "rootUri": null, "capabilities": {}})
        )
        .is_empty()
    );
    assert!(f.server(json!({"jsonrpc": "2.0", "id": 101, "error": {"code": -32603, "message": "try again", "data": {"retry": true}}})).is_empty());
    assert_eq!(
        f.notify("initialized", json!({})),
        vec!["lifecycle/initialized-without-success"],
    );
    assert!(
        f.client_request(
            "initialize",
            json!({"processId": null, "rootUri": null, "capabilities": {}})
        )
        .is_empty()
    );
    assert_eq!(
        f.notify("initialized", json!({})),
        vec!["lifecycle/client-message-before-initialize-result"],
    );
    assert!(
        f.server(json!({"jsonrpc": "2.0", "id": 102, "result": {"capabilities": {}}}))
            .is_empty()
    );
    assert!(f.notify("initialized", json!({})).is_empty());
}

#[test]
fn the_position_encoding_must_be_offered() {
    let (events, _) = broadcast::channel(64);
    let monitor = Monitor::new(1, vec![], false, events, None);
    monitor.observe(
        Direction::ClientToServer,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {"general": {"positionEncodings": ["utf-16"]}}}}).to_string(),
        0,
        Vec::new(),
        false,
    );
    let answer = monitor.observe(
        Direction::ServerToClient,
        json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"positionEncoding": "utf-8"}}}).to_string(),
        0,
        Vec::new(),
        false,
    );
    assert_eq!(
        answer.findings[0].code,
        "capability/position-encoding-not-offered"
    );
}

#[test]
fn document_changes_are_applied_and_checked() {
    let mut f = Fixture::new(
        json!({}),
        json!({"textDocumentSync": {"openClose": true, "change": 2, "save": {"includeText": true}}}),
    );
    f.open("a😀b\nline");
    let change = |version: i64, range: Value, text: &str| json!({"textDocument": {"uri": "file:///a", "version": version}, "contentChanges": [{"range": range, "text": text}]});
    assert_eq!(
        f.notify("textDocument/didChange", change(2, range(0, 2, 0, 2), "x")),
        vec!["sync/position-splits-character"]
    );
    f.notify(
        "textDocument/didClose",
        json!({"textDocument": {"uri": "file:///a"}}),
    );
    f.open("a😀b\nline");
    assert!(
        f.notify("textDocument/didChange", change(2, range(0, 1, 0, 3), "X"))
            .is_empty()
    );
    assert_eq!(f.monitor.document("file:///a").unwrap().text, "aXb\nline");
    assert_eq!(
        f.notify("textDocument/didChange", change(2, range(1, 0, 1, 0), "")),
        vec!["sync/version-not-increasing"]
    );
    assert_eq!(
        f.notify("textDocument/didChange", change(4, range(1, 9, 1, 9), "!")),
        vec![
            "sync/character-past-line-end",
            "sync/character-past-line-end"
        ]
    );
    assert_eq!(f.monitor.document("file:///a").unwrap().text, "aXb\nline!");
    assert_eq!(
        f.notify(
            "textDocument/didSave",
            json!({"textDocument": {"uri": "file:///a"}, "text": "other"})
        ),
        vec!["sync/save-text-mismatch"]
    );
    assert_eq!(
        f.notify("textDocument/didOpen", json!({"textDocument": {"uri": "file:///a", "languageId": "rust", "version": 1, "text": ""}})),
        vec!["sync/already-open"]
    );
}

#[test]
fn server_positions_are_checked_against_the_document() {
    let mut f = Fixture::new(
        json!({"textDocument": {"publishDiagnostics": {}}}),
        json!({"textDocumentSync": 2, "definitionProvider": true}),
    );
    f.open("a😀b");
    let diagnostics = |version: i64, range: Value| json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///a", "version": version, "diagnostics": [{"range": range, "message": "m"}]}});
    assert_eq!(
        f.server(diagnostics(1, range(0, 2, 0, 3))),
        vec!["positions/splits-character"]
    );
    assert_eq!(
        f.server(diagnostics(1, range(3, 0, 3, 0))),
        vec!["positions/line-out-of-range"]
    );
    assert_eq!(
        f.server(diagnostics(2, range(0, 0, 0, 0))),
        vec!["sync/diagnostics-for-future-version"]
    );
    f.client_request(
        "textDocument/definition",
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": [{"uri": "file:///a", "range": range(0, 3, 0, 1)}]})),
        vec!["positions/range-reversed"]
    );
}

#[test]
fn ranges_in_arrays_and_bare_results_are_checked() {
    let mut f = Fixture::new(
        json!({}),
        json!({"textDocumentSync": 1, "renameProvider": {"prepareProvider": true}, "linkedEditingRangeProvider": true}),
    );
    f.open("ab\ncd");
    let params =
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}});
    for (method, result, expected) in [
        (
            "textDocument/prepareRename",
            range(9, 0, 9, 1),
            vec!["/result/start: line 9 does not exist"],
        ),
        ("textDocument/prepareRename", range(0, 0, 0, 1), vec![]),
        (
            "textDocument/linkedEditingRange",
            json!({"ranges": [range(0, 0, 0, 1), range(0, 0, 8, 1), range(7, 0, 7, 1)]}),
            vec![
                "/result/ranges/1/end: line 8 does not exist",
                "/result/ranges/2/start: line 7 does not exist",
            ],
        ),
    ] {
        assert!(f.client_request(method, params.clone()).is_empty());
        let id = f.next_id;
        let answer = json!({"jsonrpc": "2.0", "id": id, "result": result});
        let logged = f.monitor.observe(
            Direction::ServerToClient,
            answer.to_string(),
            0,
            Vec::new(),
            false,
        );
        let messages: Vec<_> = logged.findings.iter().map(|f| f.message.as_str()).collect();
        assert_eq!(messages, expected, "{method}");
    }
}

#[test]
fn progress_follows_the_proved_state_machine() {
    let mut f = Fixture::new(json!({"window": {"workDoneProgress": true}}), json!({}));
    let progress = |token: &str, kind: &str| {
        let value = if kind == "begin" {
            json!({"kind": kind, "title": "t"})
        } else {
            json!({"kind": kind})
        };
        self::progress(token, value)
    };
    assert_eq!(
        f.server(progress("x", "begin")),
        vec!["progress/unknown-token"]
    );
    f.server(json!({"jsonrpc": "2.0", "id": 9, "method": "window/workDoneProgress/create", "params": {"token": "t"}}));
    assert_eq!(
        f.server(progress("t", "begin")),
        vec!["progress/before-create-response"]
    );
    f.client(json!({"jsonrpc": "2.0", "id": 9, "result": null}));
    assert!(f.server(progress("t", "report")).is_empty());
    assert!(f.server(progress("t", "end")).is_empty());
    assert_eq!(
        f.server(progress("t", "report")),
        vec!["progress/out-of-order"]
    );
}

#[test]
fn the_end_of_a_session_reports_unanswered_requests_and_a_missing_exit() {
    let mut f = Fixture::new(
        json!({"workspace": {"didChangeWatchedFiles": {"dynamicRegistration": true}}}),
        json!({}),
    );
    f.server(json!({"jsonrpc": "2.0", "id": 8, "method": "client/registerCapability", "params": {"registrations": [{"id": "r", "method": "workspace/didChangeWatchedFiles", "registerOptions": {"watchers": []}}]}}));
    f.client(json!({"jsonrpc": "2.0", "id": 50, "method": "shutdown"}));
    f.server(json!({"jsonrpc": "2.0", "id": 50, "result": null}));
    assert!(
        f.client(json!({"jsonrpc": "2.0", "id": 8, "result": null}))
            .is_empty(),
        "a response after shutdown is allowed"
    );
    f.server(json!({"jsonrpc": "2.0", "id": 9, "method": "client/registerCapability", "params": {"registrations": []}}));
    f.monitor.mark_exited(None, EndedBy::Client);
    let codes: Vec<(String, Vec<&str>)> = f
        .monitor
        .messages(None)
        .iter()
        .filter(|m| !m.findings.is_empty())
        .map(|m| {
            (
                m.method.clone().unwrap_or_default(),
                m.findings.iter().map(|f| f.code).collect(),
            )
        })
        .collect();
    assert_eq!(
        codes,
        vec![
            ("shutdown".to_string(), vec!["lifecycle/exit-not-sent"]),
            (
                "client/registerCapability".to_string(),
                vec!["jsonrpc/request-never-answered"]
            ),
        ]
    );
}

#[test]
fn cancellation_is_tracked() {
    let mut f = Fixture::new(json!({}), json!({"hoverProvider": true}));
    assert_eq!(
        f.notify("$/cancelRequest", json!({"id": 999})),
        vec!["cancel/unknown-request"]
    );
    f.client_request(
        "textDocument/hover",
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}),
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "error": {"code": -32800, "message": "cancelled"}})),
        vec!["cancel/cancelled-without-request"]
    );
    f.client_request(
        "textDocument/hover",
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}),
    );
    assert!(
        f.notify("$/cancelRequest", json!({"id": f.next_id}))
            .is_empty()
    );
    assert!(
        f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "error": {"code": -32800, "message": "cancelled"}}))
            .is_empty()
    );
}

#[test]
fn cancellation_is_scoped_to_the_request_sender() {
    let mut f = Fixture::new(
        json!({"window": {"showMessage": {}}}),
        json!({"hoverProvider": true}),
    );
    assert!(hover(&mut f).is_empty());
    let id = f.next_id;
    assert!(f.server(json!({"jsonrpc": "2.0", "id": id, "method": "window/showMessageRequest", "params": {"type": 3, "message": "test"}})).is_empty());
    assert!(f.notify("$/cancelRequest", json!({"id": id})).is_empty());
    let cancelled =
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32800, "message": "cancelled"}});
    assert_eq!(
        f.client(cancelled.clone()),
        vec!["cancel/cancelled-without-request"]
    );
    assert!(f.server(cancelled).is_empty());
}

#[test]
fn duplicate_ids_and_malformed_responses_do_not_replace_a_pending_request() {
    let mut f = Fixture::new(json!({}), json!({"hoverProvider": true}));
    assert!(hover(&mut f).is_empty());
    let id = f.next_id;
    assert_eq!(
        f.client(json!({"jsonrpc": "2.0", "id": id, "method": "$/test"})),
        vec!["jsonrpc/duplicate-request-id"],
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": id})),
        vec!["jsonrpc/response-without-result"],
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603}})),
        vec!["jsonrpc/error-message"],
    );
    assert!(
        f.server(json!({"jsonrpc": "2.0", "id": id, "result": null}))
            .is_empty()
    );
    let messages = f.monitor.messages(None);
    assert_eq!(messages.last().unwrap().paired_seq, Some(4));
    assert_eq!(
        messages.last().unwrap().method.as_deref(),
        Some("textDocument/hover")
    );
    assert!(
        f.client(json!({"jsonrpc": "2.0", "id": id, "method": "$/test"}))
            .is_empty()
    );
}

#[test]
fn an_uncorrelatable_error_is_not_a_response_to_an_unknown_request() {
    let mut f = Fixture::new(json!({}), json!({}));
    assert!(f.server(json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}})).is_empty());
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": null, "result": null})),
        vec!["jsonrpc/response-id-type"],
    );
}

#[test]
fn a_finding_added_later_is_recorded_and_sent_again() {
    static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "lsp-touchstone-add-finding-{}-{}.ndjson",
        std::process::id(),
        NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let record = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let (events, mut receiver) = broadcast::channel(64);
    let monitor = Monitor::new(1, vec![], false, events, Some(Arc::new(Mutex::new(record))));
    let logged = monitor.observe(
        Direction::ClientToServer,
        json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}).to_string(),
        7,
        Vec::new(),
        false,
    );
    monitor.add_finding(
        logged.seq,
        Finding::new(
            Severity::Error,
            "client/apply-edit-not-reflected",
            "x".to_string(),
            0,
        ),
    );

    let findings = &monitor.messages(None)[0].findings;
    assert_eq!(
        findings.last().unwrap().code,
        "client/apply-edit-not-reflected"
    );
    assert_eq!(findings.last().unwrap().offset, 7);

    let lines: Vec<Value> = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["Seq"], lines[1]["Seq"]);
    assert_eq!(
        lines[1]["Findings"].as_array().unwrap().last().unwrap()["Code"],
        "client/apply-edit-not-reflected"
    );

    let mut sent = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        if let Event::Message(message) = event {
            sent.push(message.findings.len());
        }
    }
    assert_eq!(sent.last(), Some(&(findings.len())));
    assert!(sent.len() >= 2);
}

#[test]
fn a_server_cannot_initialize_the_client() {
    let mut f = Fixture::new(json!({}), json!({}));
    f.server(json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {"workspace": {"diagnostics": {"refreshSupport": true}}}}}));
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "id": 4, "method": "workspace/diagnostic/refresh"})),
        vec!["capability/client-did-not-declare"]
    );
}

#[test]
fn a_progress_create_answered_by_the_server_does_not_ready_the_token() {
    let mut f = Fixture::new(json!({"window": {"workDoneProgress": true}}), json!({}));
    f.server(json!({"jsonrpc": "2.0", "id": 9, "method": "window/workDoneProgress/create", "params": {"token": "t"}}));
    f.client(json!({"jsonrpc": "2.0", "id": 9, "method": "window/workDoneProgress/create", "params": {"token": "t"}}));
    f.server(json!({"jsonrpc": "2.0", "id": 9, "result": null}));
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": "t", "value": {"kind": "begin", "title": "t"}}})),
        vec!["progress/before-create-response"]
    );
}

fn session_end(f: &Fixture) -> Vec<&'static str> {
    f.monitor.mark_exited(None, EndedBy::Client);
    f.monitor
        .messages(None)
        .iter()
        .flat_map(|m| m.findings.iter().map(|x| x.code))
        .filter(|c| *c == "lifecycle/exit-not-sent")
        .collect()
}

#[test]
fn only_the_client_sends_exit() {
    let mut f = Fixture::new(json!({}), json!({}));
    f.client_request("shutdown", Value::Null);
    f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": null}));
    f.server(json!({"jsonrpc": "2.0", "method": "exit"}));
    assert_eq!(session_end(&f), vec!["lifecycle/exit-not-sent"]);

    let mut f = Fixture::new(json!({}), json!({}));
    f.client_request("shutdown", Value::Null);
    f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": null}));
    assert!(
        f.client(json!({"jsonrpc": "2.0", "method": "exit"}))
            .is_empty()
    );
    assert!(session_end(&f).is_empty());
}

#[test]
fn document_notifications_from_the_server_leave_the_mirror_alone() {
    let wrong = vec!["types/wrong-direction"];
    let mut f = Fixture::new(json!({}), json!({"textDocumentSync": 2}));
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "method": "textDocument/didOpen", "params": {"textDocument": {"uri": "file:///a", "languageId": "rust", "version": 1, "text": "x"}}})),
        wrong
    );
    f.open("abc\n");
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "method": "textDocument/didChange", "params": {"textDocument": {"uri": "file:///a", "version": 2}, "contentChanges": [{"range": range(0, 0, 0, 1), "text": "z"}]}})),
        wrong
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "method": "textDocument/didSave", "params": {"textDocument": {"uri": "file:///a"}, "text": "other"}})),
        wrong
    );
    assert_eq!(
        f.server(json!({"jsonrpc": "2.0", "method": "textDocument/didClose", "params": {"textDocument": {"uri": "file:///a"}}})),
        wrong
    );
    assert!(
        f.notify(
            "textDocument/didChange",
            json!({"textDocument": {"uri": "file:///a", "version": 2}, "contentChanges": [{"range": range(0, 0, 0, 1), "text": "y"}]})
        )
        .is_empty()
    );
    assert_eq!(f.monitor.document("file:///a").unwrap().text, "ybc\n");
}

fn hover(f: &mut Fixture) -> Vec<&'static str> {
    f.client_request(
        "textDocument/hover",
        json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}}),
    )
}

#[test]
fn requests_of_the_other_side_leave_the_lifecycle_and_registrations_alone() {
    let wrong = vec!["types/wrong-direction"];
    let mut f = Fixture::new(
        json!({"textDocument": {"hover": {"dynamicRegistration": true}}}),
        json!({"hoverProvider": true}),
    );
    f.server(json!({"jsonrpc": "2.0", "id": 3, "method": "shutdown"}));
    assert!(hover(&mut f).is_empty());

    let mut f = Fixture::new(
        json!({"textDocument": {"hover": {"dynamicRegistration": true}}}),
        json!({}),
    );
    let registration = json!({"registrations": [{"id": "r", "method": "textDocument/hover"}]});
    assert_eq!(
        f.client_request("client/registerCapability", registration.clone()),
        wrong
    );
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);

    f.server(json!({"jsonrpc": "2.0", "id": 4, "method": "client/registerCapability", "params": registration}));
    f.client(json!({"jsonrpc": "2.0", "id": 4, "result": null}));
    let unregistration = json!({"unregisterations": [{"id": "r", "method": "textDocument/hover"}]});
    assert_eq!(
        f.client_request("client/unregisterCapability", unregistration.clone()),
        wrong
    );
    assert!(hover(&mut f).is_empty());
    f.server(json!({"jsonrpc": "2.0", "id": 5, "method": "client/unregisterCapability", "params": unregistration}));
    f.client(json!({"jsonrpc": "2.0", "id": 5, "result": null}));
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
}

#[test]
fn only_the_server_creates_progress_tokens() {
    let mut f = Fixture::new(json!({"window": {"workDoneProgress": true}}), json!({}));
    let progress = |token: &str| json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": {"kind": "begin", "title": "t"}}});
    assert_eq!(
        f.client_request("window/workDoneProgress/create", json!({"token": "c"})),
        vec!["types/wrong-direction"]
    );
    assert_eq!(f.server(progress("c")), vec!["progress/unknown-token"]);
    assert!(f.client(progress("c")).is_empty());

    let create = |id: i64| json!({"jsonrpc": "2.0", "id": id, "method": "window/workDoneProgress/create", "params": {"token": "t"}});
    assert!(f.server(create(20)).is_empty());
    assert_eq!(f.server(create(21)), vec!["progress/token-already-exists"]);
}

fn references(f: &mut Fixture, tokens: Value) -> Vec<&'static str> {
    let mut params = json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}, "context": {"includeDeclaration": true}});
    params
        .as_object_mut()
        .unwrap()
        .extend(tokens.as_object().unwrap().clone());
    f.client_request("textDocument/references", params)
}

fn progress(token: &str, value: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": value}})
}

fn references_fixture() -> Fixture {
    Fixture::new(
        json!({"window": {"workDoneProgress": true}}),
        json!({"referencesProvider": {"workDoneProgress": true}}),
    )
}

#[test]
fn a_response_ends_the_tokens_of_its_request() {
    let mut f = references_fixture();
    let begin = || json!({"kind": "begin", "title": "t"});
    references(
        &mut f,
        json!({"workDoneToken": "w", "partialResultToken": "p"}),
    );
    assert!(f.server(progress("w", begin())).is_empty());
    f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": []}));
    for (token, value) in [("p", json!([])), ("w", json!({"kind": "end"}))] {
        assert_eq!(
            f.server(progress(token, value)),
            vec!["progress/unknown-token"]
        );
    }
    assert!(references(&mut f, json!({"workDoneToken": "w"})).is_empty());
}

#[test]
fn a_request_token_in_use_is_not_given_again() {
    let mut f = references_fixture();
    assert!(references(&mut f, json!({"workDoneToken": "w"})).is_empty());
    assert_eq!(
        references(&mut f, json!({"partialResultToken": "w"})),
        vec!["progress/token-already-exists"]
    );
}

#[test]
fn progress_values_are_checked_against_their_types() {
    let mut f = references_fixture();
    references(
        &mut f,
        json!({"workDoneToken": "w", "partialResultToken": "p"}),
    );
    assert_eq!(
        f.server(progress("w", json!({"title": "t"}))),
        vec!["progress/unknown-kind"]
    );
    assert_eq!(
        f.server(progress("w", json!({"kind": "begin"}))),
        vec!["types/missing-property"]
    );
    assert_eq!(
        f.server(progress("w", json!({"kind": "report", "percentage": "1"}))),
        vec!["types/wrong-type"]
    );
    assert_eq!(
        f.server(progress("p", json!({"kind": "begin", "title": "t"}))),
        vec!["types/wrong-type"]
    );
    let location = json!({"uri": "file:///a", "range": range(0, 0, 0, 1)});
    assert!(f.server(progress("p", json!([location]))).is_empty());

    references(
        &mut f,
        json!({"workDoneToken": "s", "partialResultToken": "s"}),
    );
    assert!(f.server(progress("s", json!([location]))).is_empty());
    assert!(
        f.server(progress("s", json!({"kind": "begin", "title": "t"})))
            .is_empty()
    );
}

#[test]
fn ranges_in_data_and_command_arguments_are_not_positions() {
    let mut f = Fixture::new(json!({}), json!({"textDocumentSync": 1}));
    f.open("a");
    let far = range(9, 0, 9, 1);
    let diagnostics = |data: Value| json!({"jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": {"uri": "file:///a", "diagnostics": [{"range": range(0, 0, 0, 1), "message": "m", "data": data}]}});
    let codes = f.server(diagnostics(
        json!({"range": far, "nested": [{"range": far}]}),
    ));
    assert!(
        !codes.iter().any(|c| c.starts_with("positions/")),
        "{codes:?}"
    );
    let mut out = Vec::new();
    let lens = json!([{"range": range(0, 0, 0, 1), "command": {"title": "t", "command": "c", "arguments": [{"range": far}]}, "data": far}]);
    collect_ranges(&lens, Some("file:///a"), None, "/result", &mut out);
    assert_eq!(out.len(), 1);
}

#[test]
fn retention_drops_old_messages_but_not_the_findings_of_the_end() {
    let monitor_with = |retention| {
        let (events, receiver) = broadcast::channel(64);
        let fixture = Fixture {
            monitor: Monitor::new(1, vec![], false, events, None).with_retention(retention),
            next_id: 100,
        };
        (fixture, receiver)
    };
    let (mut f, mut events) = monitor_with(Retention::NONE);
    f.client(json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}));
    f.server(
        json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"hoverProvider": true}}}),
    );
    f.notify("initialized", json!({}));
    hover(&mut f);
    for _ in 0..5 {
        f.notify("$/custom", json!({}));
    }
    let seqs =
        |f: &Fixture| -> Vec<u64> { f.monitor.messages(None).iter().map(|m| m.seq).collect() };
    assert_eq!(seqs(&f), vec![1, 2, 4]);
    f.monitor.mark_exited(None, EndedBy::Server);
    let mut last = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let Event::Message(m) = event
            && m.findings.iter().any(|f| {
                f.code == "jsonrpc/request-never-answered"
                    || f.code == "lifecycle/server-exited-without-exit"
            })
        {
            last.push(m.seq);
        }
    }
    assert_eq!(last, vec![2, 4]);

    let (mut f, _events) = monitor_with(Retention {
        max_messages: Some(2),
        max_bytes: None,
    });
    for _ in 0..5 {
        f.notify("$/custom", json!({}));
    }
    assert_eq!(seqs(&f), vec![4, 5]);
    f.monitor.add_finding(
        5,
        Finding::new(Severity::Warning, "cancel/unknown-request", "x", 0),
    );
    assert_eq!(f.monitor.messages(Some(4))[0].findings.len(), 2);
}

#[test]
fn the_client_cannot_answer_initialize() {
    let mut f = Fixture::new(json!({}), json!({}));
    f.server(json!({"jsonrpc": "2.0", "id": 3, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}));
    f.client(
        json!({"jsonrpc": "2.0", "id": 3, "result": {"capabilities": {"hoverProvider": true}}}),
    );
    assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
}

#[test]
fn edits_and_diagnostics_are_checked_only_from_the_server() {
    let wrong = vec!["types/wrong-direction"];
    let mut f = Fixture::new(
        json!({"workspace": {"applyEdit": true}}),
        json!({"textDocumentSync": 2}),
    );
    f.open("abc\n");
    let edit =
        json!({"edit": {"changes": {"file:///a": [{"range": range(5, 0, 5, 1), "newText": "x"}]}}});
    assert_eq!(f.client_request("workspace/applyEdit", edit.clone()), wrong);
    assert_eq!(
        f.server(
            json!({"jsonrpc": "2.0", "id": 30, "method": "workspace/applyEdit", "params": edit})
        ),
        vec!["positions/line-out-of-range"]
    );
    let diagnostics =
        json!({"uri": "file:///a", "diagnostics": [{"range": range(5, 0, 5, 1), "message": "m"}]});
    assert_eq!(
        f.notify("textDocument/publishDiagnostics", diagnostics),
        wrong
    );
}

fn end_codes(f: &Fixture, ended_by: EndedBy) -> Vec<&'static str> {
    f.monitor.mark_exited(None, ended_by);
    f.monitor
        .messages(None)
        .iter()
        .flat_map(|m| m.findings.iter().map(|x| x.code))
        .filter(|c| c.starts_with("lifecycle/"))
        .collect()
}

#[test]
fn the_side_that_ended_the_session_gets_the_finding() {
    let f = Fixture::new(json!({}), json!({}));
    assert_eq!(
        end_codes(&f, EndedBy::Client),
        vec!["lifecycle/shutdown-not-sent"]
    );
    let f = Fixture::new(json!({}), json!({}));
    assert_eq!(
        end_codes(&f, EndedBy::Server),
        vec!["lifecycle/server-exited-without-exit"]
    );
    let ended = f.monitor.messages(None);
    let at = ended.iter().find(|m| !m.findings.is_empty()).unwrap();
    assert_eq!(at.direction, Direction::ServerToClient);

    let mut f = Fixture::new(json!({}), json!({}));
    f.client_request("shutdown", Value::Null);
    f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": null}));
    assert_eq!(
        end_codes(&f, EndedBy::Server),
        vec!["lifecycle/server-exited-without-exit"]
    );

    let mut f = Fixture::new(json!({}), json!({}));
    f.client(json!({"jsonrpc": "2.0", "method": "exit"}));
    assert_eq!(
        end_codes(&f, EndedBy::Server),
        vec!["lifecycle/shutdown-not-sent"]
    );
}

#[test]
fn the_record_ends_with_who_ended_the_session() {
    static NEXT_TMP: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "lsp-touchstone-session-end-{}-{}.ndjson",
        std::process::id(),
        NEXT_TMP.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&path);
    let record = File::options()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    let (events, _) = broadcast::channel(64);
    let monitor = Monitor::new(9, vec![], false, events, Some(Arc::new(Mutex::new(record))));
    monitor.mark_exited(Some(3), EndedBy::Server);
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    assert_eq!(
        last,
        json!({"SessionEnd": {"SessionId": 9, "EndedBy": "server", "ExitCode": 3}})
    );
}

#[test]
fn text_document_sync_object_and_dynamic_registration_govern_did_change() {
    let open = json!({
        "jsonrpc": "2.0",
        "method": "textDocument/didOpen",
        "params": {"textDocument": {"uri": "file:///a", "languageId": "rust", "version": 1, "text": "hello"}}
    });
    let range_change = |version: i64| {
        json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": {"uri": "file:///a", "version": version},
                "contentChanges": [{"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "text": "H"}]
            }
        })
    };

    for caps in [
        json!({"textDocumentSync": 0}),
        json!({"textDocumentSync": {"openClose": true, "change": 0}}),
        json!({"textDocumentSync": {"openClose": true}}),
    ] {
        let mut f = Fixture::new(json!({}), caps);
        f.client(open.clone());
        let found = f.client(range_change(2));
        assert!(
            found.contains(&"capability/server-did-not-declare"),
            "expected capability/server-did-not-declare: {found:?}"
        );
        assert!(
            found.contains(&"sync/incremental-not-negotiated"),
            "expected sync/incremental-not-negotiated: {found:?}"
        );
    }

    for caps in [
        json!({"textDocumentSync": 1}),
        json!({"textDocumentSync": {"openClose": true, "change": 1}}),
    ] {
        let mut f = Fixture::new(json!({}), caps);
        f.client(open.clone());
        let found = f.client(range_change(2));
        assert!(
            !found.contains(&"capability/server-did-not-declare"),
            "unexpected capability finding: {found:?}"
        );
        assert!(
            found.contains(&"sync/incremental-not-negotiated"),
            "expected sync/incremental-not-negotiated: {found:?}"
        );
    }

    for caps in [
        json!({"textDocumentSync": 2}),
        json!({"textDocumentSync": {"openClose": true, "change": 2}}),
    ] {
        let mut f = Fixture::new(json!({}), caps);
        f.client(open.clone());
        assert!(f.client(range_change(2)).is_empty());
    }

    let mut f = Fixture::new(
        json!({"textDocument": {"synchronization": {"dynamicRegistration": true}}}),
        json!({"textDocumentSync": 0}),
    );
    f.client(open);
    f.server(json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "client/registerCapability",
        "params": {"registrations": [{"id": "sync-1", "method": "textDocument/didChange", "registerOptions": {"syncKind": 2}}]}
    }));
    f.client(json!({"jsonrpc": "2.0", "id": 10, "result": null}));
    assert!(f.client(range_change(2)).is_empty());

    f.server(json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "client/unregisterCapability",
        "params": {"unregisterations": [{"id": "sync-1", "method": "textDocument/didChange"}]}
    }));
    f.client(json!({"jsonrpc": "2.0", "id": 11, "result": null}));
    let after_unreg = f.client(range_change(3));
    assert!(after_unreg.contains(&"capability/server-did-not-declare"));
    assert!(after_unreg.contains(&"sync/incremental-not-negotiated"));
}

#[test]
fn semantic_tokens_dynamic_registration_picks_shortest_capability_path() {
    let mut f = Fixture::new(json!({}), json!({}));
    f.server(json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "client/registerCapability",
        "params": {"registrations": [{"id": "sem", "method": "textDocument/semanticTokens"}]}
    }));
    let messages = f.monitor.messages(None);
    let finding = messages
        .iter()
        .flat_map(|m| &m.findings)
        .find(|x| x.code == "capability/dynamic-registration-not-supported")
        .unwrap();
    assert!(
        finding
            .message
            .contains("textDocument.semanticTokens.dynamicRegistration"),
        "{}",
        finding.message
    );
}

#[test]
fn workspace_edit_changes_keys_are_rfc6901_escaped() {
    let uri = "file:///tmp/a~b/c.rs";
    let edit = json!({
        "changes": {
            uri: [{
                "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                "newText": "x"
            }]
        }
    });
    let mut out = Vec::new();
    collect_ranges(&edit, None, None, "/params/edit", &mut out);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, uri);
    assert_eq!(
        out[0].2,
        "/params/edit/changes/file:~1~1~1tmp~1a~0b~1c.rs/0/range"
    );
}

#[test]
fn server_exit_without_exit_prefers_server_message_over_stderr() {
    let f = Fixture::new(json!({}), json!({}));
    f.monitor.observe_stderr("boom".to_string());
    f.monitor.mark_exited(Some(1), EndedBy::Server);
    let messages = f.monitor.messages(None);
    let flagged: Vec<_> = messages
        .iter()
        .filter(|m| {
            m.findings
                .iter()
                .any(|x| x.code == "lifecycle/server-exited-without-exit")
        })
        .collect();
    assert_eq!(flagged.len(), 1);
    assert_eq!(flagged[0].direction, Direction::ServerToClient);
}

const TOKENS: &str = "textDocument/semanticTokens/full";

/// Opens "a", "😀b" and an empty line, and answers a full request and a delta to `data`.
fn token_findings(client: Value, encoding: &str, data: Value) -> [Vec<&'static str>; 2] {
    let mut f = Fixture::new(
        client,
        json!({
            "positionEncoding": encoding,
            "textDocumentSync": 2,
            "semanticTokensProvider": {
                "legend": {"tokenTypes": ["variable"], "tokenModifiers": []},
                "full": {"delta": true}
            }
        }),
    );
    f.open("a\n😀b\n");
    let document = json!({"uri": "file:///a"});
    f.client_request(TOKENS, json!({"textDocument": document}));
    let id = f.next_id;
    let full =
        f.server(json!({"jsonrpc": "2.0", "id": id, "result": {"resultId": "1", "data": data}}));
    f.client_request(TOKENS, json!({"textDocument": document}));
    let id = f.next_id;
    f.server(json!({"jsonrpc": "2.0", "id": id, "result": {"resultId": "2", "data": []}}));
    f.client_request(
        "textDocument/semanticTokens/full/delta",
        json!({"textDocument": document, "previousResultId": "2"}),
    );
    let id = f.next_id;
    let edits = json!([{"start": 0, "deleteCount": 0, "data": data}]);
    let delta = f.server(json!({"jsonrpc": "2.0", "id": id, "result": {"edits": edits}}));
    [full, delta]
}

#[test]
fn semantic_tokens_are_checked_against_the_document() {
    let client = |multiline: bool| {
        json!({
            "general": {"positionEncodings": ["utf-8", "utf-16", "utf-32"]},
            "textDocument": {"semanticTokens": {
                "requests": {"full": {"delta": true}},
                "tokenTypes": ["variable"],
                "tokenModifiers": [],
                "formats": ["relative"],
                "multilineTokenSupport": multiline
            }}
        })
    };
    let splits = "positions/splits-character";
    let past = "positions/character-past-line-end";
    let cases = [
        (
            "utf-16",
            json!([0, 0, 1, 0, 0, 1, 0, 2, 0, 0, 0, 2, 1, 0, 0]),
            vec![],
        ),
        ("utf-8", json!([1, 0, 4, 0, 0, 0, 4, 1, 0, 0]), vec![]),
        ("utf-32", json!([1, 0, 1, 0, 0, 0, 1, 1, 0, 0]), vec![]),
        // UTF-32 lengths where UTF-16 was negotiated.
        (
            "utf-16",
            json!([1, 0, 1, 0, 0, 0, 1, 1, 0, 0]),
            vec![splits],
        ),
        ("utf-16", json!([1, 1, 1, 0, 0]), vec![splits]),
        // UTF-8 lengths where UTF-16 was negotiated.
        ("utf-16", json!([1, 0, 4, 0, 0, 0, 4, 1, 0, 0]), vec![past]),
        ("utf-16", json!([0, 2, 1, 0, 0, 0, 9, 9, 0, 0]), vec![past]),
        (
            "utf-16",
            json!([0, 0, 9, 0, 0, 1, 1, 1, 0, 0]),
            vec![past, splits],
        ),
        ("utf-16", json!([2, 0, 0, 0, 0]), vec![]),
        (
            "utf-16",
            json!([3, 0, 1, 0, 0]),
            vec!["positions/line-out-of-range"],
        ),
    ];
    for (encoding, data, expected) in cases {
        for found in token_findings(client(false), encoding, data.clone()) {
            assert_eq!(found, expected, "{encoding} {data}");
        }
    }
    // A client with multilineTokenSupport takes a length that goes on to the next line.
    let [full, delta] = token_findings(client(true), "utf-16", json!([0, 0, 3, 0, 0]));
    assert_eq!((full, delta), (vec![], vec![]));
    let [full, _] = token_findings(client(true), "utf-16", json!([0, 2, 1, 0, 0]));
    assert_eq!(full, vec![past]);
}
