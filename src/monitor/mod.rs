//! The message log of one LSP session and every check on it. A monitor sees the messages of both
//! sides, whoever sends them: the strict client, the proxy or the strict server.

mod capability;
mod lifecycle;
mod progress;
mod record;
pub(crate) mod semantic;
mod sync;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde_json::Value;
use tokio::sync::broadcast;

use crate::codes;
use crate::document::Document;
use crate::finding::{Finding, Severity};
use crate::framing::INVALID_UTF8;
use crate::jsonrpc::{self, Kind};
use crate::model;
use crate::position::Encoding;

use self::progress::Token;
use self::record::{SessionEnd, SessionEndLine};
use self::sync::TrackedDocument;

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

const REQUEST_CANCELLED: i64 = -32800;

#[derive(Debug, Clone)]
struct Pending {
    seq: u64,
    method: String,
    params: Value,
    /// The version of the request's `textDocument` when the request was sent.
    document_version: Option<i64>,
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

impl Protocol {
    /// Whether the end of the session can still add a finding to the message `seq`.
    fn awaits(&self, seq: u64) -> bool {
        self.initialize_seq == Some(seq)
            || self.shutdown_seq == Some(seq)
            || self
                .pending_client
                .values()
                .chain(self.pending_server.values())
                .any(|pending| pending.seq == seq)
    }
}

/// How much of the message log a monitor keeps in memory. The record file and the subscribers
/// get every message whatever the limits are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// The most messages to keep; the oldest go first.
    pub max_messages: Option<usize>,
    /// The most bytes of message content to keep; the oldest go first.
    pub max_bytes: Option<usize>,
}

impl Retention {
    /// Keeps every message, for sessions a person drives or a check scores.
    pub const UNLIMITED: Retention = Retention {
        max_messages: None,
        max_bytes: None,
    };
    /// Keeps only the messages a later finding can still be attached to.
    pub const NONE: Retention = Retention {
        max_messages: Some(0),
        max_bytes: None,
    };
}

/// The retained messages. Sequence numbers count every message of the session, also those no
/// longer kept.
#[derive(Default)]
struct Log {
    /// The newest messages, with consecutive sequence numbers.
    messages: VecDeque<LoggedMessage>,
    /// Older messages kept because the end of the session can still add a finding to them.
    parked: BTreeMap<u64, LoggedMessage>,
    count: u64,
    bytes: usize,
    last_message: Option<u64>,
    last_stderr: Option<u64>,
}

impl Log {
    /// The message a server that ended the session is judged by: its last one, or its last stderr
    /// line when it sent none.
    fn last_from_server(&self) -> Option<u64> {
        self.last_message.or(self.last_stderr)
    }

    fn next_seq(&self) -> u64 {
        self.count + 1
    }

    fn iter(&self) -> impl Iterator<Item = &LoggedMessage> {
        self.parked.values().chain(self.messages.iter())
    }

    fn get_mut(&mut self, seq: u64) -> Option<&mut LoggedMessage> {
        if let Some(message) = self.parked.get_mut(&seq) {
            return Some(message);
        }
        let first = self.messages.front()?.seq;
        self.messages
            .get_mut(usize::try_from(seq.checked_sub(first)?).ok()?)
    }

    fn push(&mut self, message: LoggedMessage) {
        self.count = message.seq;
        self.bytes += message.body.len();
        match message.direction {
            Direction::ServerToClient => self.last_message = Some(message.seq),
            Direction::ServerStderr => self.last_stderr = Some(message.seq),
            Direction::ClientToServer => {}
        }
        self.messages.push_back(message);
    }

    /// Drops the oldest messages beyond `retention`, parking those `pinned` says are still needed
    /// and releasing parked ones that no longer are.
    fn trim(&mut self, retention: Retention, pinned: impl Fn(u64) -> bool) {
        while retention
            .max_messages
            .is_some_and(|max| self.messages.len() > max)
            || retention.max_bytes.is_some_and(|max| self.bytes > max)
        {
            let Some(message) = self.messages.pop_front() else {
                break;
            };
            self.bytes -= message.body.len();
            if pinned(message.seq) {
                self.parked.insert(message.seq, message);
            }
        }
        if !self.parked.is_empty() {
            self.parked.retain(|seq, _| pinned(*seq));
        }
    }
}

struct State {
    log: Log,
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
    retention: Retention,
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
                log: Log::default(),
                protocol: Protocol::default(),
                state: SessionState::Running,
                exit_code: None,
            }),
            events,
            record,
            record_error: Mutex::new(None),
            retention: Retention::UNLIMITED,
        };
        let _ = monitor.events.send(Event::Session(monitor.info()));
        monitor
    }

    /// Limits the messages kept in memory; call before the monitor observes anything.
    pub fn with_retention(mut self, retention: Retention) -> Monitor {
        self.retention = retention;
        self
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

    /// The retained messages in order, after `after_seq` when it is given.
    pub fn messages(&self, after_seq: Option<u64>) -> Vec<LoggedMessage> {
        self.messages_page(after_seq, None)
    }

    /// Like [`Monitor::messages`], but at most `limit` messages.
    pub fn messages_page(
        &self,
        after_seq: Option<u64>,
        limit: Option<usize>,
    ) -> Vec<LoggedMessage> {
        let state = self.state.lock().unwrap();
        state
            .log
            .iter()
            .filter(|m| after_seq.is_none_or(|after| m.seq > after))
            .take(limit.unwrap_or(usize::MAX))
            .cloned()
            .collect()
    }

    /// Adds a finding to a logged message, for checks that need later messages to decide; the
    /// finding gets the message's offset, and the message is sent to subscribers again. A message
    /// the retention limits dropped gets nothing.
    pub fn add_finding(&self, seq: u64, mut finding: Finding) {
        let mut state = self.state.lock().unwrap();
        if state.state == SessionState::Exited {
            return;
        }
        let Some(message) = state.log.get_mut(seq) else {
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
        let mut additions = lifecycle::end_findings(&state, ended_by);
        additions.sort_by_key(|(seq, _)| *seq);
        let mut changed = Vec::new();
        for (seq, mut finding) in additions {
            if let Some(message) = state.log.get_mut(seq) {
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
        let seq = state.log.next_seq();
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
                    codes::JSONRPC_NOT_JSON,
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
            seq: state.log.next_seq(),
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
            let State { log, protocol, .. } = &mut *state;
            let last = log.last_from_server();
            log.trim(self.retention, |seq| {
                last == Some(seq) || protocol.awaits(seq)
            });
        }
        message
    }

    /// Writes a message to the record and to subscribers. A message whose findings grow later is
    /// written again with the same seq; the last line of a seq is the final one.
    fn emit(&self, message: &LoggedMessage) {
        self.write_record(message);
        let _ = self.events.send(Event::Message(Box::new(message.clone())));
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
                    self.on_response(pending, value, message.id.as_ref(), seq);
                }
            }
            Kind::Invalid => {}
        }
        paired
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
                            codes::JSONRPC_DUPLICATE_REQUEST_ID,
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
                            codes::JSONRPC_RESPONSE_TO_UNKNOWN_REQUEST,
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
                if let Some(key) = key.clone() {
                    self.create_token(params, key);
                }
            }
            "workspace/semanticTokens/refresh" if !self.from_client => {
                for doc in self.protocol.documents.values_mut() {
                    doc.tokens.changed();
                }
            }
            "workspace/applyEdit" if !self.from_client => {
                self.check_ranges_in(&params["edit"], None, None, "/params/edit");
            }
            _ => {}
        }
        if self.from_client {
            self.request_tokens(params, key.as_ref());
        }
    }

    fn on_response(&mut self, pending: &Pending, value: &Value, id: Option<&Value>, seq: u64) {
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
                codes::CANCEL_CANCELLED_WITHOUT_REQUEST,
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
                self.token_created(&key, succeeded);
            }
            _ => {}
        }
        if !self.from_client
            && succeeded
            && let Some(uri) = text_document_uri(&pending.params)
            && let Some(doc) = self.protocol.documents.get_mut(uri)
            && Some(doc.document.version) == pending.document_version
        {
            let observed = doc.tokens.observe(
                &pending.method,
                &pending.params,
                &value["result"],
                pending.seq,
                seq,
            );
            match observed {
                Err(message) => {
                    self.error(codes::SEMANTIC_TOKENS_INVALID, format!("{uri}: {message}"));
                }
                Ok(()) if matches!(pending.method.as_str(), semantic::FULL | semantic::DELTA) => {
                    self.check_token_positions(uri);
                }
                Ok(()) => {}
            }
            let uri = uri.to_string();
            self.check_ranges_in(&value["result"], Some(&uri), Some(&uri), "/result");
        }
        if !self.from_client {
            self.end_request_tokens(&key);
        }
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
                        codes::SYNC_NOT_OPEN,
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
                            codes::CANCEL_UNKNOWN_REQUEST,
                            format!("no request with the id {key} is waiting; it may have been answered already"),
                        );
                    }
                }
            }
            "$/progress" if !self.from_client => self.progress(params),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
