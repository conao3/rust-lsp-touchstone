//! The message log of one LSP session and every check on it. A monitor sees the messages of both
//! sides, whoever sends them: the strict client, the proxy or the strict server.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::document::{self, Document, Located};
use crate::finding::{Finding, Severity};
use crate::framing::INVALID_UTF8;
use crate::jsonrpc::{self, Kind};
use crate::model::{self, MessageDef, MessageDirection};
use crate::position::Encoding;
use crate::progress::{self, TokenState};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Direction {
    ClientToServer,
    ServerToClient,
    ServerStderr,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct LoggedMessage {
    pub session_id: u64,
    pub seq: u64,
    pub direction: Direction,
    /// The byte offset of the frame in its direction's stream; none for stderr lines.
    pub offset: Option<u64>,
    pub time_ms: f64,
    pub kind: Option<Kind>,
    pub method: Option<String>,
    pub id: Option<String>,
    pub body: String,
    pub findings: Vec<Finding>,
    pub paired_seq: Option<u64>,
    pub auto: bool,
}

/// The side that ended a session: the client by closing the stream or ending the server's process,
/// or the server by exiting on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EndedBy {
    Client,
    Server,
}

/// The line a record gets when its session ends.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
struct SessionEnd {
    session_id: u64,
    ended_by: EndedBy,
    exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize)]
struct SessionEndLine {
    #[serde(rename = "SessionEnd")]
    end: SessionEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionState {
    Running,
    Exited,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionInfo {
    pub id: u64,
    pub command: Vec<String>,
    pub state: SessionState,
    pub exit_code: Option<i32>,
    pub auto_respond: bool,
}

#[derive(Debug, Clone)]
pub enum Event {
    Message(Box<LoggedMessage>),
    Session(SessionInfo),
}

const NOTIFICATIONS_BEFORE_INITIALIZE_RESULT: &[&str] = &[
    "window/showMessage",
    "window/logMessage",
    "telemetry/event",
    "$/progress",
];

const REQUEST_CANCELLED: i64 = -32800;

#[derive(Debug, Clone)]
struct Pending {
    seq: u64,
    method: String,
    params: Value,
    /// The version of the request's `textDocument` when the request was sent.
    document_version: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenOrigin {
    /// Created by `window/workDoneProgress/create`; `ready` once the client answered.
    Created { ready: bool },
    /// A `workDoneToken` of a request.
    WorkDone,
    /// A `partialResultToken` of a request.
    PartialResult,
}

#[derive(Debug, Clone)]
struct Token {
    state: TokenState,
    origin: TokenOrigin,
    /// The key of the request that carried the token.
    request: Option<String>,
}

#[derive(Debug, Clone)]
struct TrackedDocument {
    document: Document,
    /// The text is no longer known after a change that could not be applied.
    lost: bool,
}

#[derive(Default)]
struct Protocol {
    /// Requests waiting for a response, by the side that sent them.
    pending_client: HashMap<String, Pending>,
    pending_server: HashMap<String, Pending>,
    cancelled_client: HashSet<String>,
    cancelled_server: HashSet<String>,
    initialize_answered: bool,
    initialize_succeeded: bool,
    initialize_retry_allowed: bool,
    initialized: bool,
    initialize_seq: Option<u64>,
    shutdown_sent: bool,
    shutdown_seq: Option<u64>,
    exit_sent: bool,
    client_capabilities: Value,
    server_capabilities: Value,
    encoding: Option<Encoding>,
    sync_kind: i64,
    sync_registrations: HashMap<String, i64>,
    registrations: HashMap<String, String>,
    documents: HashMap<String, TrackedDocument>,
    tokens: HashMap<String, Token>,
    /// Keys of `window/workDoneProgress/create` requests and their tokens.
    creating: HashMap<String, String>,
}

struct State {
    log: Vec<LoggedMessage>,
    protocol: Protocol,
    state: SessionState,
    exit_code: Option<i32>,
}

pub struct Monitor {
    id: u64,
    command: Vec<String>,
    auto_respond: bool,
    started: Instant,
    state: Mutex<State>,
    events: broadcast::Sender<Event>,
    record: Option<Arc<Mutex<File>>>,
    record_error: Mutex<Option<String>>,
}

impl Monitor {
    pub fn new(
        id: u64,
        command: Vec<String>,
        auto_respond: bool,
        events: broadcast::Sender<Event>,
        record: Option<Arc<Mutex<File>>>,
    ) -> Monitor {
        let monitor = Monitor {
            id,
            command,
            auto_respond,
            started: Instant::now(),
            state: Mutex::new(State {
                log: Vec::new(),
                protocol: Protocol::default(),
                state: SessionState::Running,
                exit_code: None,
            }),
            events,
            record,
            record_error: Mutex::new(None),
        };
        let _ = monitor.events.send(Event::Session(monitor.info()));
        monitor
    }

    /// Returns an I/O error if writing to the NDJSON record file failed during the session.
    pub fn check_record_ok(&self) -> std::io::Result<()> {
        if let Some(err) = self.record_error.lock().unwrap().as_ref() {
            return Err(std::io::Error::other(format!(
                "failed to write record: {err}"
            )));
        }
        Ok(())
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn info(&self) -> SessionInfo {
        self.info_from(&self.state.lock().unwrap())
    }

    fn info_from(&self, state: &State) -> SessionInfo {
        SessionInfo {
            id: self.id,
            command: self.command.clone(),
            state: state.state,
            exit_code: state.exit_code,
            auto_respond: self.auto_respond,
        }
    }

    pub fn messages(&self, after_seq: Option<u64>) -> Vec<LoggedMessage> {
        let state = self.state.lock().unwrap();
        state
            .log
            .iter()
            .filter(|m| after_seq.is_none_or(|after| m.seq > after))
            .cloned()
            .collect()
    }

    /// Adds a finding to a logged message, for checks that need later messages to decide; the
    /// finding gets the message's offset, and the message is sent to subscribers again.
    pub fn add_finding(&self, seq: u64, mut finding: Finding) {
        let mut state = self.state.lock().unwrap();
        if state.state == SessionState::Exited {
            return;
        }
        let Some(message) = seq
            .checked_sub(1)
            .and_then(|i| state.log.get_mut(i as usize))
        else {
            return;
        };
        finding.offset = message.offset.unwrap_or_default();
        message.findings.push(finding);
        self.emit(message);
    }

    /// Ends the session: requests still waiting never got a response. A client that ended the
    /// session without `shutdown` or `exit` left the server to be ended another way; a server that
    /// ended it before `exit` stopped on its own. The record gets a `SessionEnd` line.
    pub fn mark_exited(&self, exit_code: Option<i32>, ended_by: EndedBy) {
        let mut state = self.state.lock().unwrap();
        if state.state == SessionState::Exited {
            return;
        }
        state.state = SessionState::Exited;
        state.exit_code = exit_code;
        let protocol = &state.protocol;
        let mut additions = Vec::new();
        for (key, pending) in protocol
            .pending_client
            .iter()
            .chain(protocol.pending_server.iter())
        {
            additions.push((
                pending.seq,
                Finding::new(
                    Severity::Error,
                    "jsonrpc/request-never-answered",
                    format!(
                        "{} (id {key}) got no response before the session ended",
                        pending.method
                    ),
                    0,
                ),
            ));
        }
        let last_from_server = state
            .log
            .iter()
            .rev()
            .find(|m| m.direction == Direction::ServerToClient)
            .or_else(|| {
                state
                    .log
                    .iter()
                    .rev()
                    .find(|m| m.direction == Direction::ServerStderr)
            })
            .map(|m| m.seq);
        if ended_by == EndedBy::Server
            && !protocol.exit_sent
            && let Some(seq) = last_from_server.or(protocol.initialize_seq)
        {
            additions.push((
                seq,
                Finding::new(
                    Severity::Warning,
                    "lifecycle/server-exited-without-exit",
                    if protocol.shutdown_sent {
                        "the server ended the session after shutdown without receiving exit"
                    } else {
                        "the server ended the session before shutdown and exit"
                    }
                    .to_string(),
                    0,
                ),
            ));
        }
        let by_client = ended_by == EndedBy::Client || protocol.exit_sent;
        if by_client
            && !protocol.shutdown_sent
            && let Some(seq) = protocol.initialize_seq
        {
            additions.push((
                seq,
                Finding::new(
                    Severity::Warning,
                    "lifecycle/shutdown-not-sent",
                    "the session ended before the client sent shutdown".to_string(),
                    0,
                ),
            ));
        }
        if by_client
            && protocol.shutdown_sent
            && !protocol.exit_sent
            && let Some(seq) = protocol.shutdown_seq
        {
            additions.push((
                seq,
                Finding::new(
                    Severity::Warning,
                    "lifecycle/exit-not-sent",
                    "the client did not send exit after shutdown; the server was ended another way"
                        .to_string(),
                    0,
                ),
            ));
        }
        additions.sort_by_key(|(seq, _)| *seq);
        let mut changed = Vec::new();
        for (seq, mut finding) in additions {
            if let Some(index) = (seq as usize).checked_sub(1)
                && let Some(message) = state.log.get_mut(index)
            {
                finding.offset = message.offset.unwrap_or_default();
                message.findings.push(finding);
                changed.push(message.clone());
            }
        }
        for message in changed {
            self.emit(&message);
        }
        self.write_record(&SessionEndLine {
            end: SessionEnd {
                session_id: self.id,
                ended_by,
                exit_code,
            },
        });
        let _ = self.events.send(Event::Session(self.info_from(&state)));
    }

    /// The text of an open document as the monitor reconstructed it.
    pub fn document(&self, uri: &str) -> Option<Document> {
        let state = self.state.lock().unwrap();
        state
            .protocol
            .documents
            .get(uri)
            .filter(|d| !d.lost)
            .map(|d| d.document.clone())
    }

    pub fn encoding(&self) -> Encoding {
        self.state
            .lock()
            .unwrap()
            .protocol
            .encoding
            .unwrap_or(Encoding::Utf16)
    }

    pub fn observe_stderr(&self, line: String) -> LoggedMessage {
        let state = self.state.lock().unwrap();
        let message = self.message(&state, Direction::ServerStderr, line, Vec::new(), false);

        self.publish(state, message)
    }

    /// Logs and checks one message; `findings` are those found while reading its frame.
    pub fn observe(
        &self,
        direction: Direction,
        body: String,
        offset: u64,
        mut findings: Vec<Finding>,
        auto: bool,
    ) -> LoggedMessage {
        let mut state = self.state.lock().unwrap();
        let seq = state.log.len() as u64 + 1;
        let mut kind = None;
        let mut method = None;
        let mut id = None;
        let mut paired_seq = None;
        // Byte-invalid content can look like valid JSON after replacement characters are
        // inserted for display. Never let that rendering change the protocol state.
        if state.state == SessionState::Running
            && !body.is_empty()
            && !findings.iter().any(|f| f.code == INVALID_UTF8)
        {
            match serde_json::from_str::<Value>(&body) {
                Err(err) => findings.push(Finding::new(
                    Severity::Error,
                    "jsonrpc/not-json",
                    format!("the content is not JSON: {err}"),
                    offset,
                )),
                Ok(value) => {
                    let classified = jsonrpc::classify(&value, offset, &mut findings);
                    let mut check = Check {
                        protocol: &mut state.protocol,
                        findings: &mut findings,
                        offset,
                        from_client: direction == Direction::ClientToServer,
                    };
                    let paired = check.message(&classified, &value, seq);
                    kind = Some(classified.kind);
                    method = classified
                        .method
                        .clone()
                        .or_else(|| paired.as_ref().map(|p| p.method.clone()));
                    paired_seq = paired.map(|p| p.seq);
                    id = classified.id.as_ref().map(jsonrpc::id_key);
                }
            }
        }
        let mut message = self.message(&state, direction, body, findings, auto);
        message.kind = kind;
        message.method = method;
        message.id = id;
        message.paired_seq = paired_seq;
        message.offset = Some(offset);
        self.publish(state, message)
    }

    fn message(
        &self,
        state: &State,
        direction: Direction,
        body: String,
        findings: Vec<Finding>,
        auto: bool,
    ) -> LoggedMessage {
        LoggedMessage {
            session_id: self.id,
            seq: state.log.len() as u64 + 1,
            offset: None,
            direction,
            time_ms: self.started.elapsed().as_secs_f64() * 1000.0,
            kind: None,
            method: None,
            id: None,
            body,
            findings,
            paired_seq: None,
            auto,
        }
    }

    fn publish(
        &self,
        mut state: std::sync::MutexGuard<'_, State>,
        message: LoggedMessage,
    ) -> LoggedMessage {
        // Keep record/subscription order aligned with the sequence numbers, and never
        // write a delayed pipe read after the session's end marker.
        if state.state == SessionState::Running {
            state.log.push(message.clone());
            self.emit(&message);
        }
        message
    }

    /// Writes a message to the record and to subscribers. A message whose findings grow later is
    /// written again with the same seq; the last line of a seq is the final one.
    fn emit(&self, message: &LoggedMessage) {
        self.write_record(message);
        let _ = self.events.send(Event::Message(Box::new(message.clone())));
    }

    fn write_record<T: Serialize>(&self, item: &T) {
        let Some(record) = &self.record else {
            return;
        };
        let result = serde_json::to_vec(item)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
            .and_then(|mut bytes| {
                bytes.push(b'\n');
                record.lock().unwrap().write_all(&bytes)
            });
        if let Err(err) = result {
            let mut slot = self.record_error.lock().unwrap();
            if slot.is_none() {
                eprintln!("lsp-touchstone: failed to write record: {err}");
                *slot = Some(err.to_string());
            }
        }
    }
}

struct Check<'a> {
    protocol: &'a mut Protocol,
    findings: &'a mut Vec<Finding>,
    offset: u64,
    from_client: bool,
}

fn token_key(value: &Value) -> Option<String> {
    jsonrpc::is_message_id(value).then(|| jsonrpc::id_key(value))
}

fn text_document_uri(params: &Value) -> Option<&str> {
    params["textDocument"]["uri"].as_str()
}

impl Check<'_> {
    fn push(&mut self, severity: Severity, code: &'static str, message: String) {
        self.findings
            .push(Finding::new(severity, code, message, self.offset));
    }

    fn error(&mut self, code: &'static str, message: String) {
        self.push(Severity::Error, code, message);
    }

    fn warning(&mut self, code: &'static str, message: String) {
        self.push(Severity::Warning, code, message);
    }

    fn issues(&mut self, issues: Vec<model::Issue>) {
        for issue in issues {
            self.push(
                issue.severity,
                issue.code,
                format!("{}: {}", issue.path, issue.message),
            );
        }
    }

    /// Checks one parsed message and returns the request it answers, if any.
    fn message(
        &mut self,
        message: &jsonrpc::Classified,
        value: &Value,
        seq: u64,
    ) -> Option<Pending> {
        let method = message.method.clone().unwrap_or_default();
        let params = value.get("params").cloned().unwrap_or(Value::Null);
        self.lifecycle(message.kind, &method);
        let def = model::model().message(&method);

        match message.kind {
            Kind::Request | Kind::Notification => {
                self.types(message.kind, &method, def, value);
                if let Some(def) = def {
                    self.capability(message.kind, def, &params);
                }
            }
            Kind::Response | Kind::Invalid => {}
        }

        let paired = self.pairing(message, &method, &params, seq);

        match message.kind {
            Kind::Request => {
                let pending = self.own_pending();
                if message.id.as_ref().is_some_and(|id| {
                    pending
                        .get(&jsonrpc::id_key(id))
                        .is_some_and(|p| p.seq == seq)
                }) {
                    self.on_request(&method, &params, message.id.as_ref());
                }
            }
            Kind::Notification => self.on_notification(&method, &params),
            Kind::Response => {
                if let Some(pending) = &paired {
                    self.on_response(pending, value, message.id.as_ref());
                }
            }
            Kind::Invalid => {}
        }
        paired
    }

    fn lifecycle(&mut self, kind: Kind, method: &str) {
        let p = &self.protocol;
        if self.from_client && matches!(kind, Kind::Response | Kind::Invalid) {
            return;
        }
        if self.from_client {
            if kind == Kind::Request
                && method == "initialize"
                && p.initialize_seq.is_some()
                && !p.initialize_retry_allowed
            {
                self.error(
                    "lifecycle/initialize-repeated",
                    "the client must not repeat initialize unless the last response allowed a retry"
                        .to_string(),
                );
            } else if kind == Kind::Notification && method == "initialized" && p.initialized {
                self.error(
                    "lifecycle/initialized-repeated",
                    "the client must send initialized only once".to_string(),
                );
            } else if kind == Kind::Notification
                && method == "initialized"
                && p.initialize_answered
                && !p.initialize_succeeded
            {
                self.error(
                    "lifecycle/initialized-without-success",
                    "the client must not send initialized after an initialize error".to_string(),
                );
            } else if p.shutdown_sent && !(kind == Kind::Notification && method == "exit") {
                self.error(
                    "lifecycle/client-message-after-shutdown",
                    "after a shutdown request the client may send no request or notification but exit"
                        .to_string(),
                );
            } else if !p.initialize_answered
                && !(kind == Kind::Request && method == "initialize")
                && !(kind == Kind::Notification && method == "exit")
            {
                self.error(
                    "lifecycle/client-message-before-initialize-result",
                    "the client must not send requests or notifications before the server answers initialize".to_string(),
                );
            } else if p.initialize_answered
                && !p.initialized
                && !(kind == Kind::Notification && matches!(method, "initialized" | "exit"))
                && !(kind == Kind::Request && method == "initialize" && p.initialize_retry_allowed)
            {
                self.error(
                    "lifecycle/client-message-before-initialized",
                    "the client must complete the initialize handshake before other requests or notifications"
                        .to_string(),
                );
            }
        } else if !p.initialize_answered {
            let allowed = match kind {
                Kind::Notification => NOTIFICATIONS_BEFORE_INITIALIZE_RESULT.contains(&method),
                Kind::Request => method == "window/showMessageRequest",
                Kind::Response | Kind::Invalid => true,
            };
            if !allowed {
                self.error(
                    "lifecycle/server-message-before-initialize-result",
                    format!("the server must not send {method} before it answers initialize"),
                );
            }
        }
    }

    fn types(&mut self, kind: Kind, method: &str, def: Option<&MessageDef>, value: &Value) {
        let Some(def) = def else {
            if !method.starts_with("$/") {
                self.warning(
                    "types/unknown-method",
                    format!("the specification defines no method {method}"),
                );
            }
            return;
        };
        let expected_direction = if self.from_client {
            MessageDirection::ClientToServer
        } else {
            MessageDirection::ServerToClient
        };
        if def.direction != MessageDirection::Both && def.direction != expected_direction {
            self.error(
                "types/wrong-direction",
                format!(
                    "{method} is sent from the {}",
                    if def.direction == MessageDirection::ClientToServer {
                        "client to the server"
                    } else {
                        "server to the client"
                    }
                ),
            );
        }
        if def.is_request != (kind == Kind::Request) {
            self.error(
                "types/wrong-message-kind",
                format!(
                    "{method} is a {}",
                    if def.is_request {
                        "request"
                    } else {
                        "notification"
                    }
                ),
            );
        }
        match (&def.params, value.get("params")) {
            (Some(ty), Some(params)) => {
                let issues = model::model().validate(ty, params, "/params");
                self.issues(issues);
            }
            (Some(_), None) => {
                self.error("types/missing-params", format!("{method} requires params"))
            }
            (None, Some(_)) => self.warning(
                "types/unexpected-params",
                format!("{method} takes no params"),
            ),
            (None, None) => {}
        }
    }

    fn server_declares(&self, path: &str) -> bool {
        let caps = &self.protocol.server_capabilities;
        if let Some(rest) = path.strip_prefix("textDocumentSync") {
            if let Some(kind) = caps["textDocumentSync"].as_i64() {
                return match rest {
                    "" | ".openClose" | ".change" => kind > 0,
                    _ => false,
                };
            }
            if matches!(rest, "" | ".change") && caps["textDocumentSync"].is_object() {
                return caps["textDocumentSync"]["change"]
                    .as_i64()
                    .is_some_and(|k| k > 0);
            }
        }
        model::capability(caps, path).is_some()
    }

    fn capability(&mut self, kind: Kind, def: &MessageDef, params: &Value) {
        if !self.protocol.initialize_answered
            || (def.direction == MessageDirection::ClientToServer) != self.from_client
                && def.direction != MessageDirection::Both
        {
            return;
        }
        let severity = if kind == Kind::Request {
            Severity::Error
        } else {
            Severity::Warning
        };
        if self.from_client {
            let Some(path) = &def.server_capability else {
                return;
            };
            let registration = def.registration_method.as_deref().unwrap_or(&def.method);
            let registered = self
                .protocol
                .registrations
                .values()
                .any(|m| m == registration);
            if !self.server_declares(path) && !registered {
                self.push(
                    severity,
                    "capability/server-did-not-declare",
                    format!(
                        "the server declared neither {path} nor a dynamic registration of {registration}"
                    ),
                );
            }
        } else {
            if let Some(path) = &def.client_capability
                && model::capability(&self.protocol.client_capabilities, path).is_none()
            {
                self.push(
                    severity,
                    "capability/client-did-not-declare",
                    format!("the client did not declare {path}"),
                );
            }
            if def.method == "client/registerCapability" {
                self.dynamic_registrations(params);
            }
        }
    }

    fn dynamic_registrations(&mut self, params: &Value) {
        for registration in params["registrations"].as_array().into_iter().flatten() {
            let Some(method) = registration["method"].as_str() else {
                continue;
            };
            let Some(path) = model::model()
                .registered_by(method)
                .filter_map(|def| def.client_capability.clone())
                .min_by_key(|p| (p.len(), p.clone()))
            else {
                continue;
            };
            let caps = &self.protocol.client_capabilities;
            let supported = std::iter::successors(Some(path.as_str()), |p| {
                p.rsplit_once('.').map(|(parent, _)| parent)
            })
            .any(|p| {
                model::capability(caps, &format!("{p}.dynamicRegistration"))
                    .is_some_and(|v| v == &Value::Bool(true))
            });
            if !supported {
                self.error(
                    "capability/dynamic-registration-not-supported",
                    format!("the client did not declare {path}.dynamicRegistration for {method}"),
                );
            }
        }
    }

    fn own_pending(&mut self) -> &mut HashMap<String, Pending> {
        if self.from_client {
            &mut self.protocol.pending_client
        } else {
            &mut self.protocol.pending_server
        }
    }

    fn pairing(
        &mut self,
        message: &jsonrpc::Classified,
        method: &str,
        params: &Value,
        seq: u64,
    ) -> Option<Pending> {
        let id = message.id.as_ref()?;
        if id.is_null() {
            // Parse and invalid-request errors can legitimately have no correlatable id.
            return None;
        }
        let key = jsonrpc::id_key(id);
        let from_client = self.from_client;
        match message.kind {
            Kind::Request => {
                let document_version = text_document_uri(params)
                    .and_then(|uri| self.protocol.documents.get(uri))
                    .map(|d| d.document.version);
                match self.own_pending().entry(key) {
                    std::collections::hash_map::Entry::Occupied(entry) => {
                        let key = entry.key().clone();
                        self.error(
                            "jsonrpc/duplicate-request-id",
                            format!("the id {key} is already used by a request without a response"),
                        );
                    }
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert(Pending {
                            seq,
                            method: method.to_string(),
                            params: params.clone(),
                            document_version,
                        });
                    }
                }
                None
            }
            Kind::Response => {
                let other = if from_client {
                    &mut self.protocol.pending_server
                } else {
                    &mut self.protocol.pending_client
                };
                match other.remove(&key) {
                    Some(pending) => Some(pending),
                    None => {
                        self.error(
                            "jsonrpc/response-to-unknown-request",
                            format!("no request with the id {key} is waiting for a response"),
                        );
                        None
                    }
                }
            }
            Kind::Notification | Kind::Invalid => None,
        }
    }

    fn on_request(&mut self, method: &str, params: &Value, id: Option<&Value>) {
        let key = id.map(jsonrpc::id_key);
        match method {
            "initialize"
                if self.from_client
                    && (self.protocol.initialize_seq.is_none()
                        || self.protocol.initialize_retry_allowed) =>
            {
                self.protocol.initialize_answered = false;
                self.protocol.initialize_retry_allowed = false;
                self.protocol.client_capabilities = params["capabilities"].clone();
                self.protocol.initialize_seq = key
                    .as_ref()
                    .and_then(|k| self.protocol.pending_client.get(k))
                    .map(|p| p.seq);
            }
            "shutdown" if self.from_client => {
                self.protocol.shutdown_sent = true;
                if let Some(seq) = key
                    .as_ref()
                    .and_then(|k| self.protocol.pending_client.get(k))
                    .map(|p| p.seq)
                {
                    self.protocol.shutdown_seq.get_or_insert(seq);
                }
            }
            "window/workDoneProgress/create" if !self.from_client => {
                if let (Some(token), Some(key)) = (token_key(&params["token"]), key.clone()) {
                    if self
                        .protocol
                        .tokens
                        .get(&token)
                        .is_some_and(|t| t.state != TokenState::Ended)
                    {
                        self.error(
                            "progress/token-already-exists",
                            format!("the progress token {token} is already in use"),
                        );
                    }
                    self.protocol.tokens.insert(
                        token.clone(),
                        Token {
                            state: TokenState::Created,
                            origin: TokenOrigin::Created { ready: false },
                            request: None,
                        },
                    );
                    self.protocol.creating.insert(key, token);
                }
            }
            "workspace/applyEdit" if !self.from_client => {
                self.check_ranges_in(&params["edit"], None, None, "/params/edit");
            }
            _ => {}
        }
        for (field, origin) in [
            ("workDoneToken", TokenOrigin::WorkDone),
            ("partialResultToken", TokenOrigin::PartialResult),
        ] {
            if self.from_client
                && let Some(token) = token_key(&params[field])
            {
                self.protocol.tokens.insert(
                    token,
                    Token {
                        state: TokenState::Created,
                        origin,
                        request: key.clone(),
                    },
                );
            }
        }
    }

    fn on_response(&mut self, pending: &Pending, value: &Value, id: Option<&Value>) {
        let key = id.map(jsonrpc::id_key).unwrap_or_default();
        let def = model::model().message(&pending.method);
        if let (Some(result), Some(ty)) = (value.get("result"), def.and_then(|d| d.result.as_ref()))
        {
            let issues = model::model().validate(ty, result, "/result");
            self.issues(issues);
        }
        let cancelled = if self.from_client {
            self.protocol.cancelled_server.remove(&key)
        } else {
            self.protocol.cancelled_client.remove(&key)
        };
        if value["error"]["code"].as_i64() == Some(REQUEST_CANCELLED) && !cancelled {
            self.warning(
                "cancel/cancelled-without-request",
                "the response is RequestCancelled, but the request was not cancelled".to_string(),
            );
        }
        let succeeded = value.get("result").is_some();
        match pending.method.as_str() {
            "initialize"
                if !self.from_client && Some(pending.seq) == self.protocol.initialize_seq =>
            {
                self.protocol.initialize_answered = true;
                self.protocol.initialize_succeeded = succeeded;
                self.protocol.initialize_retry_allowed =
                    value["error"]["data"]["retry"].as_bool() == Some(true);
                if succeeded {
                    self.initialize_result(&value["result"]);
                }
            }
            "client/registerCapability"
                if self.from_client && value.get("result") == Some(&Value::Null) =>
            {
                for registration in pending.params["registrations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if let (Some(id), Some(method)) =
                        (registration["id"].as_str(), registration["method"].as_str())
                    {
                        self.protocol
                            .registrations
                            .insert(id.to_string(), method.to_string());
                        if method == "textDocument/didChange"
                            && let Some(kind) = registration["registerOptions"]["syncKind"].as_i64()
                        {
                            self.protocol
                                .sync_registrations
                                .insert(id.to_string(), kind);
                        }
                    }
                }
            }
            "client/unregisterCapability"
                if self.from_client && value.get("result") == Some(&Value::Null) =>
            {
                for registration in pending.params["unregisterations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                {
                    if let (Some(id), Some(method)) =
                        (registration["id"].as_str(), registration["method"].as_str())
                        && self
                            .protocol
                            .registrations
                            .get(id)
                            .is_some_and(|registered| registered == method)
                    {
                        self.protocol.registrations.remove(id);
                        if method == "textDocument/didChange" {
                            self.protocol.sync_registrations.remove(id);
                        }
                    }
                }
            }
            "window/workDoneProgress/create" if self.from_client => {
                if let Some(token) = self.protocol.creating.remove(&key)
                    && let Some(t) = self.protocol.tokens.get_mut(&token)
                {
                    if succeeded {
                        t.origin = TokenOrigin::Created { ready: true };
                    } else {
                        self.protocol.tokens.remove(&token);
                    }
                }
            }
            _ => {}
        }
        if !self.from_client
            && succeeded
            && let Some(uri) = text_document_uri(&pending.params)
        {
            let unchanged = self
                .protocol
                .documents
                .get(uri)
                .is_some_and(|d| Some(d.document.version) == pending.document_version);
            if unchanged {
                let uri = uri.to_string();
                self.check_ranges_in(&value["result"], Some(&uri), Some(&uri), "/result");
            }
        }
        let request = Some(key);
        if !self.from_client {
            self.protocol
                .tokens
                .retain(|_, t| !(t.request == request && t.origin == TokenOrigin::PartialResult));
        }
    }

    fn initialize_result(&mut self, result: &Value) {
        let caps = result["capabilities"].clone();
        let offered: Vec<String> =
            self.protocol.client_capabilities["general"]["positionEncodings"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_else(|| vec!["utf-16".to_string()]);
        let chosen = caps["positionEncoding"]
            .as_str()
            .unwrap_or("utf-16")
            .to_string();
        if chosen != "utf-16" && !offered.contains(&chosen) {
            self.error(
                "capability/position-encoding-not-offered",
                format!("the server chose {chosen}, which the client did not offer ({offered:?})"),
            );
        }
        let encoding = match document::encoding_of(&chosen) {
            Some(encoding) => encoding,
            None => {
                self.warning(
                    "capability/unknown-position-encoding",
                    format!("lsp-touchstone does not know the position encoding {chosen}; positions are read as utf-16"),
                );
                Encoding::Utf16
            }
        };
        self.protocol.encoding = Some(encoding);
        self.protocol.sync_kind = caps["textDocumentSync"]
            .as_i64()
            .or_else(|| caps["textDocumentSync"]["change"].as_i64())
            .unwrap_or(0);
        self.protocol.server_capabilities = caps;
    }

    fn on_notification(&mut self, method: &str, params: &Value) {
        match method {
            "initialized" if self.from_client && self.protocol.initialize_succeeded => {
                self.protocol.initialized = true;
            }
            "exit" if self.from_client => self.protocol.exit_sent = true,
            "textDocument/didOpen" if self.from_client => self.did_open(params),
            "textDocument/didChange" if self.from_client => self.did_change(params),
            "textDocument/didClose" if self.from_client => {
                if let Some(uri) = text_document_uri(params)
                    && self.protocol.documents.remove(uri).is_none()
                {
                    self.error(
                        "sync/not-open",
                        format!("{uri} is closed without being open"),
                    );
                }
            }
            "textDocument/didSave" if self.from_client => self.did_save(params),
            "textDocument/publishDiagnostics" if !self.from_client => {
                self.publish_diagnostics(params)
            }
            "$/cancelRequest" => {
                let id = &params["id"];
                if jsonrpc::is_message_id(id) {
                    let key = jsonrpc::id_key(id);
                    if self.own_pending().contains_key(&key) {
                        if self.from_client {
                            self.protocol.cancelled_client.insert(key);
                        } else {
                            self.protocol.cancelled_server.insert(key);
                        }
                    } else {
                        self.warning(
                            "cancel/unknown-request",
                            format!("no request with the id {key} is waiting; it may have been answered already"),
                        );
                    }
                }
            }
            "$/progress" if !self.from_client => self.progress(params),
            _ => {}
        }
    }

    fn did_open(&mut self, params: &Value) {
        let doc = &params["textDocument"];
        let (Some(uri), Some(version), Some(text)) = (
            doc["uri"].as_str(),
            doc["version"].as_i64(),
            doc["text"].as_str(),
        ) else {
            return;
        };
        if self.protocol.documents.contains_key(uri) {
            self.error(
                "sync/already-open",
                format!("{uri} is opened again without being closed"),
            );
        }
        self.protocol.documents.insert(
            uri.to_string(),
            TrackedDocument {
                document: Document {
                    version,
                    text: text.to_string(),
                },
                lost: false,
            },
        );
    }

    fn did_change(&mut self, params: &Value) {
        let (Some(uri), Some(version)) = (
            text_document_uri(params),
            params["textDocument"]["version"].as_i64(),
        ) else {
            return;
        };
        let encoding = self.protocol.encoding.unwrap_or(Encoding::Utf16);
        let sync_kind = self
            .protocol
            .sync_registrations
            .values()
            .copied()
            .fold(self.protocol.sync_kind, i64::max);
        let Some(mut tracked) = self.protocol.documents.remove(uri) else {
            self.error(
                "sync/not-open",
                format!("{uri} is changed without being open"),
            );
            return;
        };
        if version <= tracked.document.version {
            self.error(
                "sync/version-not-increasing",
                format!(
                    "the version {version} is not greater than the previous version {}",
                    tracked.document.version
                ),
            );
        }
        tracked.document.version = version;
        for (i, change) in params["contentChanges"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let Some(text) = change["text"].as_str() else {
                continue;
            };
            let Some(range) = change.get("range") else {
                tracked.document.text = text.to_string();
                tracked.lost = false;
                continue;
            };
            if sync_kind != 2 {
                let message = if sync_kind == 1 {
                    format!(
                        "contentChanges/{i} has a range, but the server asked for full text (TextDocumentSyncKind.Full)"
                    )
                } else {
                    format!(
                        "contentChanges/{i} has a range, but the server did not negotiate incremental sync (syncKind {sync_kind})"
                    )
                };
                self.error("sync/incremental-not-negotiated", message);
            }
            if tracked.lost {
                continue;
            }
            let path = format!("/params/contentChanges/{i}/range");
            match self.locate_range(&tracked.document.text, encoding, range, &path, "sync") {
                Some((start, end)) => {
                    if let Some(length) = change["rangeLength"].as_u64() {
                        let units = units(&tracked.document.text[start..end], encoding);
                        if units != length {
                            self.warning(
                                "sync/range-length-mismatch",
                                format!("{path}: rangeLength is {length}, but the range spans {units} code units"),
                            );
                        }
                    }
                    tracked.document.text =
                        document::replace(&tracked.document.text, start, end, text);
                }
                None => tracked.lost = true,
            }
        }
        self.protocol.documents.insert(uri.to_string(), tracked);
    }

    fn did_save(&mut self, params: &Value) {
        let Some(uri) = text_document_uri(params) else {
            return;
        };
        let Some(tracked) = self.protocol.documents.get(uri) else {
            self.error(
                "sync/not-open",
                format!("{uri} is saved without being open"),
            );
            return;
        };
        if let Some(text) = params["text"].as_str()
            && !tracked.lost
            && text != tracked.document.text
        {
            self.error(
                "sync/save-text-mismatch",
                "the saved text differs from the text the changes so far produce".to_string(),
            );
        }
    }

    fn publish_diagnostics(&mut self, params: &Value) {
        let Some(uri) = params["uri"].as_str() else {
            return;
        };
        let Some(tracked) = self.protocol.documents.get(uri) else {
            return;
        };
        if tracked.lost {
            return;
        }
        let current = tracked.document.version;
        if let Some(version) = params["version"].as_i64() {
            if version > current {
                self.error(
                    "sync/diagnostics-for-future-version",
                    format!("the diagnostics are for version {version}, but the document is at {current}"),
                );
                return;
            }
            if version < current {
                self.warning(
                    "sync/diagnostics-for-old-version",
                    format!(
                        "the diagnostics are for version {version}; the document is at {current}"
                    ),
                );
                return;
            }
        }
        let uri = uri.to_string();
        self.check_ranges_in(
            &params["diagnostics"],
            Some(&uri),
            None,
            "/params/diagnostics",
        );
    }

    fn progress(&mut self, params: &Value) {
        let Some(token) = token_key(&params["token"]) else {
            return;
        };
        let Some(entry) = self.protocol.tokens.get(&token).cloned() else {
            self.error(
                "progress/unknown-token",
                format!("the progress token {token} was neither created nor given in a request"),
            );
            return;
        };
        if entry.origin == TokenOrigin::PartialResult {
            return;
        }
        if entry.origin == (TokenOrigin::Created { ready: false }) {
            self.warning(
                "progress/before-create-response",
                format!("progress on {token} is reported before the client answered window/workDoneProgress/create"),
            );
        }
        let Some(kind) = params["value"]["kind"].as_str() else {
            return;
        };
        let Some(progress_kind) = progress::kind_of(kind) else {
            self.error(
                "progress/unknown-kind",
                format!("{kind:?} is not begin, report or end"),
            );
            return;
        };
        match progress::step(entry.state, progress_kind) {
            Some(next) => {
                if let Some(t) = self.protocol.tokens.get_mut(&token) {
                    t.state = next;
                }
            }
            None => self.error(
                "progress/out-of-order",
                format!(
                    "{kind} is not allowed after {} on the token {token}",
                    match entry.state {
                        TokenState::Created => "its creation",
                        TokenState::Begun => "begin",
                        TokenState::Ended => "end",
                    }
                ),
            ),
        }
    }

    /// Locates a range in `text`; reports unusable positions and returns `None` for them.
    fn locate_range(
        &mut self,
        text: &str,
        encoding: Encoding,
        range: &Value,
        path: &str,
        area: &str,
    ) -> Option<(usize, usize)> {
        let mut bytes = [0usize; 2];
        for (i, end) in ["start", "end"].iter().enumerate() {
            let position = &range[end];
            let (Some(line), Some(character)) =
                (position["line"].as_u64(), position["character"].as_u64())
            else {
                return None;
            };
            let at = format!("{path}/{end}");
            bytes[i] = match document::locate(text, encoding, line, character) {
                Located::Exact(b) => b,
                Located::Clamped(b) => {
                    self.warning(
                        if area == "sync" {
                            "sync/character-past-line-end"
                        } else {
                            "positions/character-past-line-end"
                        },
                        format!("{at}: character {character} is past the end of line {line}; the specification clamps it to the line length"),
                    );
                    b
                }
                Located::SplitsChar => {
                    self.error(
                        if area == "sync" {
                            "sync/position-splits-character"
                        } else {
                            "positions/splits-character"
                        },
                        format!("{at}: character {character} on line {line} is inside a character in {encoding:?}"),
                    );
                    return None;
                }
                Located::LineOutOfRange => {
                    self.error(
                        if area == "sync" {
                            "sync/line-out-of-range"
                        } else {
                            "positions/line-out-of-range"
                        },
                        format!("{at}: line {line} does not exist"),
                    );
                    return None;
                }
            };
        }
        if bytes[0] > bytes[1] {
            self.error(
                if area == "sync" {
                    "sync/range-reversed"
                } else {
                    "positions/range-reversed"
                },
                format!("{path}: the start is after the end"),
            );
            return None;
        }
        Some((bytes[0], bytes[1]))
    }

    /// Checks every range in `value` against the open document it refers to: the `uri`,
    /// `targetUri` or `textDocument.uri` of an enclosing object, a key of `changes`, or `context`.
    fn check_ranges_in(
        &mut self,
        value: &Value,
        context: Option<&str>,
        origin: Option<&str>,
        path: &str,
    ) {
        let mut ranges = Vec::new();
        collect_ranges(value, context, origin, path, &mut ranges);
        let encoding = self.protocol.encoding.unwrap_or(Encoding::Utf16);
        for (uri, range, at) in ranges {
            let Some(tracked) = self.protocol.documents.get(&uri) else {
                continue;
            };
            if tracked.lost {
                continue;
            }
            let text = tracked.document.text.clone();
            self.locate_range(&text, encoding, &range, &at, "positions");
        }
    }
}

fn units(text: &str, encoding: Encoding) -> u64 {
    (match encoding {
        Encoding::Utf8 => text.len(),
        Encoding::Utf16 => text.encode_utf16().count(),
        Encoding::Utf32 => text.chars().count(),
    }) as u64
}

fn is_range(value: &Value) -> bool {
    ["start", "end"]
        .iter()
        .all(|k| value[k]["line"].is_u64() && value[k]["character"].is_u64())
}

fn collect_ranges(
    value: &Value,
    context: Option<&str>,
    origin: Option<&str>,
    path: &str,
    out: &mut Vec<(String, Value, String)>,
) {
    match value {
        Value::Array(items) => {
            for (i, item) in items.iter().enumerate() {
                collect_ranges(item, context, origin, &format!("{path}/{i}"), out);
            }
        }
        Value::Object(object) => {
            let own = object
                .get("uri")
                .or_else(|| object.get("targetUri"))
                .or_else(|| object.get("textDocument").and_then(|d| d.get("uri")))
                .and_then(Value::as_str);
            let context = own.or(context);
            for (key, item) in object {
                let at = format!("{path}/{key}");
                let scope = if key == "originSelectionRange" {
                    origin
                } else {
                    context
                };
                if is_range(item) {
                    if let Some(uri) = scope {
                        out.push((uri.to_string(), item.clone(), at));
                    }
                } else if key == "changes"
                    && let Some(changes) = item.as_object()
                {
                    for (uri, edits) in changes {
                        let pointer = format!("{at}/{}", model::escape(uri));
                        collect_ranges(edits, Some(uri), origin, &pointer, out);
                    }
                } else {
                    collect_ranges(item, scope, origin, &at, out);
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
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
        f.client(
            json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -32603, "message": "refused"}}),
        );
        assert_eq!(hover(&mut f), vec!["capability/server-did-not-declare"]);
        f.server(json!({"jsonrpc": "2.0", "id": 9, "method": "client/registerCapability", "params": {"registrations": [{"id": "r", "method": "textDocument/hover"}]}}));
        assert!(f.client(reply(9)).is_empty());
        assert!(hover(&mut f).is_empty());

        let unregister = |id| json!({"jsonrpc": "2.0", "id": id, "method": "client/unregisterCapability", "params": {"unregisterations": [{"id": "r", "method": "textDocument/hover"}]}});
        f.server(unregister(10));
        f.client(
            json!({"jsonrpc": "2.0", "id": 10, "error": {"code": -32603, "message": "refused"}}),
        );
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
    fn progress_follows_the_proved_state_machine() {
        let mut f = Fixture::new(json!({"window": {"workDoneProgress": true}}), json!({}));
        let progress = |token: &str, kind: &str| json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": {"kind": kind, "title": "t"}}});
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
        let unregistration =
            json!({"unregisterations": [{"id": "r", "method": "textDocument/hover"}]});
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

    #[test]
    fn a_response_ends_the_partial_result_tokens_of_its_request() {
        let mut f = Fixture::new(
            json!({"window": {"workDoneProgress": true}}),
            json!({"referencesProvider": {"workDoneProgress": true}}),
        );
        f.client_request(
            "textDocument/references",
            json!({"textDocument": {"uri": "file:///a"}, "position": {"line": 0, "character": 0}, "context": {"includeDeclaration": true}, "workDoneToken": "w", "partialResultToken": "p"}),
        );
        f.server(json!({"jsonrpc": "2.0", "id": f.next_id, "result": []}));
        let progress = |token: &str| json!({"jsonrpc": "2.0", "method": "$/progress", "params": {"token": token, "value": {"kind": "begin", "title": "t"}}});
        assert_eq!(f.server(progress("p")), vec!["progress/unknown-token"]);
        assert!(f.server(progress("w")).is_empty());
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
        let edit = json!({"edit": {"changes": {"file:///a": [{"range": range(5, 0, 5, 1), "newText": "x"}]}}});
        assert_eq!(f.client_request("workspace/applyEdit", edit.clone()), wrong);
        assert_eq!(
            f.server(
                json!({"jsonrpc": "2.0", "id": 30, "method": "workspace/applyEdit", "params": edit})
            ),
            vec!["positions/line-out-of-range"]
        );
        let diagnostics = json!({"uri": "file:///a", "diagnostics": [{"range": range(5, 0, 5, 1), "message": "m"}]});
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
}
