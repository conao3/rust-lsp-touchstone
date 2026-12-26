//! Scoring: a client run against the strict server, a server driven by the strict client, or any
//! record, reported by rule.
//!
//! A record is replayed through a fresh monitor and ended, so a session whose server was killed
//! still gets the findings that only the end of a session decides (requests never answered, no
//! `shutdown`, no `exit`).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::codes;
use crate::finding::{Finding, Severity};
use crate::framing::INVALID_UTF8;
use crate::framing::Limits;
use crate::jsonrpc::Kind;
use crate::monitor::semantic::{DELTA, FULL};
use crate::monitor::{Direction, EndedBy, LoggedMessage, Monitor, SessionState};
use crate::session::{
    Session, SessionOptions, configure_child, reap_process_group, terminate_child,
};

/// The environment variable through which `server run-server` finds the record file when the
/// client under test starts it without `--record-file`.
pub const RECORD_FILE_ENV: &str = "LSP_TOUCHSTONE_RECORD_FILE";

/// The environment variable that makes `server run-server` send the server-to-client requests
/// the client did not declare (`--probe-undeclared-requests`).
pub const PROBE_ENV: &str = "LSP_TOUCHSTONE_PROBE_UNDECLARED_REQUESTS";

/// The environment variable that carries `--max-content-bytes` to `server run-server`.
pub const MAX_CONTENT_BYTES_ENV: &str = "LSP_TOUCHSTONE_MAX_CONTENT_BYTES";

/// How long a server that closed its streams may take to exit before it is killed.
const EXIT_GRACE: Duration = Duration::from_secs(1);

/// The side a report scores, or the side a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Party {
    Client,
    Server,
    /// Both sides: a record scored without knowing which side was under test.
    Both,
}

/// The side whose behavior a finding is about: the sender of the message, except that the side
/// that never answered a request is its receiver, and the end of a session is the client's unless
/// the server exited on its own.
fn party_of(code: &str, direction: &str) -> Party {
    let from_client = direction == "client-to-server";
    match code {
        codes::LIFECYCLE_SHUTDOWN_NOT_SENT | codes::LIFECYCLE_EXIT_NOT_SENT => Party::Client,
        codes::LIFECYCLE_SERVER_EXITED_WITHOUT_EXIT => Party::Server,
        codes::JSONRPC_REQUEST_NEVER_ANSWERED if from_client => Party::Server,
        codes::JSONRPC_REQUEST_NEVER_ANSWERED => Party::Client,
        _ if from_client => Party::Client,
        _ => Party::Server,
    }
}

const RULES: &str = include_str!("../docs/rules.md");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// At least one error.
    Violated,
    /// At least one warning.
    Warned,
    /// No finding. The rule may also not have been exercised.
    NoFinding,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct RuleResult {
    pub code: String,
    pub severity: String,
    pub count: usize,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct ReportedFinding {
    pub session_id: u64,
    pub seq: u64,
    pub direction: String,
    pub method: Option<String>,
    pub severity: String,
    pub code: String,
    pub message: String,
    /// The side whose behavior the finding is about.
    pub party: Party,
    /// `record` when the record has it, `replay` when only the end of the replayed session found
    /// it.
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct SessionSummary {
    pub session_id: u64,
    /// Who ended the session, from its `SessionEnd` line; none when the recording process was
    /// killed, which the replay counts as ended by the client.
    pub ended_by: Option<EndedBy>,
    pub messages: usize,
    pub errors: usize,
    pub warnings: usize,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "PascalCase")]
pub struct Report {
    pub record_file: String,
    /// The client or server command that was run, if any.
    pub command: Vec<String>,
    pub command_exit_code: Option<i32>,
    /// Whether the client under test was stopped at its timeout; the report then scores what the
    /// strict server recorded until then.
    pub timed_out: bool,
    /// The side under test. `Errors`, `Warnings`, the sessions' counts and the rules count its
    /// findings only; the strict counterpart's go to `CounterpartFindings`.
    pub target: Party,
    pub errors: usize,
    pub warnings: usize,
    pub counterpart_findings: usize,
    pub sessions: Vec<SessionSummary>,
    pub rules: Vec<RuleResult>,
    pub findings: Vec<ReportedFinding>,
}

/// Every rule in `docs/rules.md`: its code and severity as the document states it, in the order
/// of the document.
pub fn rules() -> Vec<(String, String)> {
    RULES
        .lines()
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            let code = cells.get(1)?.strip_prefix('`')?.strip_suffix('`')?;
            let severity = *cells.get(2)?;
            code.contains('/')
                .then(|| (code.to_string(), severity.to_string()))
        })
        .collect()
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[derive(Default)]
struct RecordedSession {
    /// The final line of every message (1-based line number and JSON value), by seq.
    messages: BTreeMap<u64, (usize, Value)>,
    ended_by: Option<EndedBy>,
}

fn read_record(path: &Path) -> io::Result<BTreeMap<u64, RecordedSession>> {
    let mut sessions: BTreeMap<u64, RecordedSession> = BTreeMap::new();
    let reader = BufReader::new(File::open(path)?);
    for (number, line) in reader.lines().enumerate() {
        let line_no = number + 1;
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let value: Value = serde_json::from_str(&line)
            .map_err(|err| invalid(format!("{}:{line_no}: {err}", path.display())))?;
        if let Some(end) = value.get("SessionEnd") {
            let (Some(session), Some(by)) = (end["SessionId"].as_u64(), end["EndedBy"].as_str())
            else {
                return Err(invalid(format!(
                    "{}:{line_no}: a SessionEnd without SessionId and EndedBy",
                    path.display()
                )));
            };
            let ended_by = match by {
                "client" => EndedBy::Client,
                "server" => EndedBy::Server,
                other => {
                    return Err(invalid(format!(
                        "{}:{line_no}: unknown EndedBy {other:?}",
                        path.display()
                    )));
                }
            };
            sessions.entry(session).or_default().ended_by = Some(ended_by);
            continue;
        }
        let (Some(session), Some(seq)) = (value["SessionId"].as_u64(), value["Seq"].as_u64())
        else {
            return Err(invalid(format!(
                "{}:{line_no}: a line without SessionId and Seq",
                path.display()
            )));
        };
        sessions
            .entry(session)
            .or_default()
            .messages
            .insert(seq, (line_no, value));
    }
    Ok(sessions)
}

/// The messages of one session replayed through a fresh monitor that is then ended by the side
/// that ended it, or by the client when the record does not say.
fn replay(path: &Path, id: u64, session: &RecordedSession) -> io::Result<Vec<LoggedMessage>> {
    let messages = &session.messages;
    let (events, _) = broadcast::channel(16);
    let monitor = Monitor::new(id, Vec::new(), false, events, None);
    for (expected, (seq, (line_no, message))) in (1..).zip(messages) {
        if *seq != expected {
            return Err(invalid(format!(
                "the record of session {id} has no message {expected}"
            )));
        }
        let body = message["Body"].as_str().unwrap_or_default().to_string();
        let auto = message["Auto"].as_bool().unwrap_or(false);
        let offset = message["Offset"].as_u64().unwrap_or(0);
        let mut frame_findings = Vec::new();
        if message["Findings"]
            .as_array()
            .is_some_and(|items| items.iter().any(|f| f["Code"] == INVALID_UTF8))
        {
            frame_findings.push(Finding::new(
                Severity::Error,
                INVALID_UTF8,
                "the content is not valid UTF-8",
                offset,
            ));
        }
        match message["Direction"].as_str() {
            Some("client-to-server") => {
                monitor.observe(
                    Direction::ClientToServer,
                    body,
                    offset,
                    frame_findings,
                    auto,
                );
            }
            Some("server-to-client") => {
                monitor.observe(
                    Direction::ServerToClient,
                    body,
                    offset,
                    frame_findings,
                    auto,
                );
            }
            Some("server-stderr") => {
                monitor.observe_stderr(body);
            }
            other => {
                return Err(invalid(format!(
                    "{}:{line_no}: unknown Direction {other:?} in session {id}",
                    path.display()
                )));
            }
        }
    }
    monitor.mark_exited(None, session.ended_by.unwrap_or(EndedBy::Client));
    Ok(monitor.messages(None))
}

/// Scores every session in a record file.
pub fn score_record(path: &Path, target: Party) -> io::Result<Report> {
    let sessions = read_record(path)?;
    if sessions.is_empty() {
        return Err(invalid(format!("{} records no session", path.display())));
    }
    let mut findings = Vec::new();
    let mut summaries = Vec::new();
    let counted = |f: &ReportedFinding| target == Party::Both || f.party == target;
    for (id, session) in &sessions {
        let replayed = replay(path, *id, session)?;
        let start = findings.len();
        for ((_, message), again) in session.messages.values().zip(&replayed) {
            let recorded: Vec<(String, String, String)> = message["Findings"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|f| {
                    let text = |key: &str| f[key].as_str().unwrap_or_default().to_string();
                    (text("Code"), text("Severity"), text("Message"))
                })
                .collect();
            let mut remaining_codes: BTreeMap<&str, usize> = BTreeMap::new();
            for (code, _, _) in &recorded {
                *remaining_codes.entry(code.as_str()).or_insert(0) += 1;
            }
            let replay_only: Vec<(String, String, String)> = again
                .findings
                .iter()
                .filter(|f| {
                    if let Some(count) = remaining_codes.get_mut(f.code)
                        && *count > 0
                    {
                        *count -= 1;
                        false
                    } else {
                        true
                    }
                })
                .map(|f| {
                    (
                        f.code.to_string(),
                        f.severity.as_str().to_string(),
                        f.message.clone(),
                    )
                })
                .collect();
            let tagged = recorded
                .into_iter()
                .map(|f| (f, "record"))
                .chain(replay_only.into_iter().map(|f| (f, "replay")));
            let direction = message["Direction"]
                .as_str()
                .unwrap_or_default()
                .to_string();
            for ((code, severity, text), source) in tagged {
                findings.push(ReportedFinding {
                    session_id: *id,
                    seq: again.seq,
                    direction: direction.clone(),
                    method: message["Method"]
                        .as_str()
                        .map(str::to_string)
                        .or_else(|| again.method.clone()),
                    severity,
                    party: party_of(&code, &direction),
                    code,
                    message: text,
                    source,
                });
            }
        }
        let of_session: Vec<_> = findings[start..].iter().filter(|f| counted(f)).collect();
        summaries.push(SessionSummary {
            session_id: *id,
            ended_by: session.ended_by,
            messages: session.messages.len(),
            errors: of_session.iter().filter(|f| f.severity == "error").count(),
            warnings: of_session
                .iter()
                .filter(|f| f.severity == "warning")
                .count(),
        });
    }
    let rules = rules()
        .into_iter()
        .map(|(code, severity)| {
            let of_rule: Vec<_> = findings
                .iter()
                .filter(|f| f.code == code && counted(f))
                .collect();
            let count = of_rule.len();
            let outcome = if of_rule.iter().any(|f| f.severity == "error") {
                Outcome::Violated
            } else if count > 0 {
                Outcome::Warned
            } else {
                Outcome::NoFinding
            };
            RuleResult {
                code,
                severity,
                count,
                outcome,
            }
        })
        .collect();
    Ok(Report {
        record_file: path.display().to_string(),
        command: Vec::new(),
        command_exit_code: None,
        timed_out: false,
        target,
        errors: findings
            .iter()
            .filter(|f| counted(f) && f.severity == "error")
            .count(),
        warnings: findings
            .iter()
            .filter(|f| counted(f) && f.severity == "warning")
            .count(),
        counterpart_findings: findings.iter().filter(|f| !counted(f)).count(),
        sessions: summaries,
        rules,
        findings,
    })
}

/// Creates or empties the record file and returns its absolute path.
fn fresh_record(path: &Path) -> io::Result<PathBuf> {
    File::create(path)?;
    std::fs::canonicalize(path)
}

struct ClientChildGuard(Option<Child>);

impl Drop for ClientChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = terminate_child(&mut child);
        }
    }
}

pub struct ClientCheck {
    pub command: Vec<String>,
    pub record_file: PathBuf,
    /// Make the strict server also send the server-to-client requests the client did not declare,
    /// to see whether the client answers every request.
    pub probe: bool,
    /// How long the client may run.
    pub timeout: Duration,
    /// The limits on the frames the client sends.
    pub limits: Limits,
}

/// Waits until `child` exits, or returns `None` after `timeout`.
fn wait_timeout(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Runs a client whose language server is `lsp-touchstone server run-server`, then scores the
/// sessions the strict server recorded. The client's standard output goes to standard error. A
/// client still running at the timeout is ended, and the sessions so far are scored.
pub fn check_client(options: &ClientCheck) -> io::Result<Report> {
    let command = &options.command;
    let record = fresh_record(&options.record_file)?;
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the command is empty"))?;
    let mut cmd = Command::new(program);
    configure_child(&mut cmd);
    let child = cmd
        .args(args)
        .env(RECORD_FILE_ENV, &record)
        .env(PROBE_ENV, if options.probe { "true" } else { "false" })
        .env(
            MAX_CONTENT_BYTES_ENV,
            options.limits.content_bytes.to_string(),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::from(io::stderr().as_fd().try_clone_to_owned()?))
        .spawn()?;
    let mut guard = ClientChildGuard(Some(child));
    let status = {
        let child = guard.0.as_mut().expect("child is present");
        let status = wait_timeout(child, options.timeout)?;
        if status.is_some() {
            reap_process_group(child);
        } else {
            terminate_child(child)?;
        }
        status
    };
    guard.0 = None;
    let mut report = score_record(&record, Party::Client).map_err(|err| {
        let reason = if status.is_none() {
            format!(
                "was stopped after {} seconds without a session",
                options.timeout.as_secs()
            )
        } else {
            format!("did not start lsp-touchstone server run-server, or started it without {RECORD_FILE_ENV}")
        };
        invalid(format!("{err}; the client ({}) {reason}", command.join(" ")))
    })?;
    report.command = command.to_vec();
    report.command_exit_code = status.and_then(|s| s.code());
    report.timed_out = status.is_none();
    Ok(report)
}

pub struct ServerCheck {
    pub command: Vec<String>,
    pub record_file: PathBuf,
    pub open_files: Vec<PathBuf>,
    pub language_id: String,
    /// The limits on the frames the server sends.
    pub limits: Limits,
    /// How long to wait for each round of responses.
    pub timeout: Duration,
    /// How long to keep the session open after the requests are answered, for the server's own
    /// requests and notifications.
    pub settle: Duration,
}

fn client_capabilities() -> Value {
    json!({
        "general": {"positionEncodings": ["utf-8", "utf-16"]},
        "window": {"workDoneProgress": true, "showMessage": {}},
        "workspace": {
            "configuration": true,
            "applyEdit": true,
            "workspaceEdit": {"documentChanges": true},
            "didChangeWatchedFiles": {"dynamicRegistration": true},
            "workspaceFolders": true,
        },
        "textDocument": {
            "semanticTokens": {
                "requests": {"full": {"delta": true}},
                "tokenTypes": ["namespace", "type", "class", "enum", "interface", "struct",
                    "typeParameter", "parameter", "variable", "property", "enumMember",
                    "event", "function", "method", "macro", "keyword", "modifier", "comment",
                    "string", "number", "regexp", "operator", "decorator"],
                "tokenModifiers": ["declaration", "definition", "readonly", "static", "deprecated",
                    "abstract", "async", "modification", "documentation", "defaultLibrary"],
                "formats": ["relative"]
            },
            "synchronization": {"didSave": true},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "completion": {"completionItem": {"snippetSupport": true, "insertReplaceSupport": true}},
            "definition": {"linkSupport": true},
            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
            "codeAction": {},
            "publishDiagnostics": {"versionSupport": true},
        },
    })
}

/// Waits for the responses to the requests sent since the last round, which `waited` keeps as the
/// seq of the last request waited for. Stops when no response can come anymore, or at `timeout`.
fn wait_round(session: &Session, waited: &mut u64, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    let round = *waited;
    loop {
        let ended = session.output_ended() || session.info().state == SessionState::Exited;
        let messages = session.messages(Some(round));
        let mut answered = true;
        for request in messages
            .iter()
            .filter(|m| m.direction == Direction::ClientToServer && m.kind == Some(Kind::Request))
        {
            *waited = request.seq;
            answered &= messages.iter().any(|m| m.paired_seq == Some(request.seq));
        }
        if answered || ended || Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

fn wait_exited(session: &Session, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while session.info().state != SessionState::Exited && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
}

fn response(session: &Session, seq: u64) -> Option<Value> {
    session
        .messages(Some(seq))
        .iter()
        .find(|m| m.paired_seq == Some(seq))
        .and_then(|m| serde_json::from_str(&m.body).ok())
}

fn probe_tokens(
    session: &Session,
    document: &Value,
    text: &str,
    sync: &Value,
    waited: &mut u64,
    timeout: Duration,
) -> io::Result<()> {
    let params = json!({"textDocument": document});
    let Some(full) = try_send(session, |s| s.send_request(FULL, Some(params.clone())))? else {
        return Ok(());
    };
    wait_round(session, waited, timeout);
    let Some(body) = response(session, full.seq) else {
        return Ok(());
    };
    let Some(id) = body["result"]["resultId"].as_str() else {
        return Ok(());
    };

    // Shift the first token by one line without changing the file on disk.
    let change = match sync.as_i64().or_else(|| sync["change"].as_i64()) {
        Some(1) => Some(json!({"text": format!("\n{text}")})),
        Some(2) => {
            let start = json!({"line":0,"character":0});
            Some(json!({"range":{"start":start,"end":start},"text":"\n"}))
        }
        _ => None,
    };
    if let Some(change) = change {
        let edit =
            json!({"textDocument":{"uri":document["uri"],"version":2},"contentChanges":[change]});
        if try_send(session, |s| {
            s.send_notification("textDocument/didChange", Some(edit))
        })?
        .is_none()
        {
            return Ok(());
        }
    }
    let delta = json!({"textDocument":document,"previousResultId":id});
    if let Some(request) = try_send(session, |s| s.send_request(DELTA, Some(delta)))? {
        wait_round(session, waited, timeout);
        if response(session, request.seq).is_some_and(|r| r["result"].is_object()) {
            try_send(session, |s| s.send_request(FULL, Some(params)))?;
        }
    }
    Ok(())
}

fn try_send<T>(
    session: &Session,
    send: impl FnOnce(&Session) -> io::Result<T>,
) -> io::Result<Option<T>> {
    if session.info().state == SessionState::Exited {
        return Ok(None);
    }
    match send(session) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(None),
        Err(err) => Err(err),
    }
}

fn drive_after_initialize(
    session: &Session,
    initialize_seq: u64,
    init: &Value,
    options: &ServerCheck,
) -> io::Result<()> {
    let mut waited = initialize_seq;
    if try_send(session, |s| {
        s.send_notification("initialized", Some(json!({})))
    })?
    .is_none()
    {
        return Ok(());
    }
    let caps = &init["result"]["capabilities"];
    let declares = |key: &str| !caps[key].is_null() && caps[key] != false;
    for path in &options.open_files {
        let Some(opened) = try_send(session, |s| s.open_file(path, &options.language_id))? else {
            return Ok(());
        };
        let body: Value = serde_json::from_str(&opened.body)?;
        let document = json!({"uri": body["params"]["textDocument"]["uri"]});
        if declares("documentSymbolProvider")
            && try_send(session, |s| {
                s.send_request(
                    "textDocument/documentSymbol",
                    Some(json!({"textDocument": document})),
                )
            })?
            .is_none()
        {
            return Ok(());
        }
        if declares("hoverProvider")
            && try_send(session, |s| {
                s.send_request(
                    "textDocument/hover",
                    Some(
                        json!({"textDocument": document, "position": {"line": 0, "character": 0}}),
                    ),
                )
            })?
            .is_none()
        {
            return Ok(());
        }
        if caps["semanticTokensProvider"]["full"]["delta"] == true {
            wait_round(session, &mut waited, options.timeout);
            probe_tokens(
                session,
                &document,
                body["params"]["textDocument"]["text"]
                    .as_str()
                    .unwrap_or_default(),
                &caps["textDocumentSync"],
                &mut waited,
                options.timeout,
            )?;
        }
    }
    wait_round(session, &mut waited, options.timeout);
    thread::sleep(options.settle);
    if try_send(session, |s| s.send_request("shutdown", None))?.is_none() {
        return Ok(());
    }
    wait_round(session, &mut waited, options.timeout);
    if try_send(session, |s| s.send_notification("exit", None))?.is_none() {
        return Ok(());
    }
    wait_exited(session, options.timeout);
    Ok(())
}

/// Drives a language server with the strict client: initialize, open each file and ask for its
/// symbols, hover and semantic token deltas when supported. Shut down, exit and score the record.
pub fn check_server(options: &ServerCheck) -> io::Result<Report> {
    let record = fresh_record(&options.record_file)?;
    let file = File::options().append(true).open(&record)?;
    let (events, _keep) = broadcast::channel(4096);
    let root = url::Url::from_directory_path(std::env::current_dir()?).map_err(|()| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "the working directory is not an absolute path",
        )
    })?;
    let root = root.as_str().trim_end_matches('/');
    let (session, initialize) = Session::start_with_request(
        1,
        SessionOptions {
            command: options.command.clone(),
            auto_respond: true,
            limits: options.limits,
        },
        events,
        Some(Arc::new(Mutex::new(file))),
        "initialize",
        json!({
            "processId": std::process::id(),
            "rootUri": root,
            "workspaceFolders": [{"uri": root, "name": "root"}],
            "capabilities": client_capabilities(),
        }),
    )?;
    let initialize_seq = match initialize {
        Ok(request) => Some(request.seq),
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => None,
        Err(err) => return Err(err),
    };
    if let Some(seq) = initialize_seq {
        wait_round(&session, &mut 0, options.timeout);
        if let Some(init) = response(&session, seq) {
            drive_after_initialize(&session, seq, &init, options)?;
        }
    }
    if initialize_seq.is_none() || session.output_ended() {
        // Let a server that closed its streams exit on its own, so the record says who ended it.
        wait_exited(&session, options.timeout.min(EXIT_GRACE));
    }
    session.kill()?;
    session.monitor().check_record_ok()?;
    let mut report = score_record(&record, Party::Server)?;
    report.command = options.command.clone();
    report.command_exit_code = session.info().exit_code;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(1);

    fn temp_record(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "lsp-touchstone-check-unit-{tag}-{}-{}.ndjson",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    #[test]
    fn every_rule_is_read_from_the_document() {
        let rules = rules();
        assert_eq!(
            rules.len(),
            RULES.lines().filter(|l| l.starts_with("| `")).count()
        );
        assert!(rules.contains(&("lifecycle/exit-not-sent".to_string(), "warning".to_string())));
        assert!(
            rules
                .iter()
                .any(|(code, _)| code == "capability/server-did-not-declare")
        );
    }

    #[test]
    fn concurrent_large_record_appends_stay_valid_ndjson() {
        let path = temp_record("concurrent-append");
        let payload = "x".repeat(12_000);
        let handles: Vec<_> = (1u64..=6)
            .map(|session_id| {
                let path = path.clone();
                let payload = payload.clone();
                thread::spawn(move || {
                    let file = File::options()
                        .create(true)
                        .append(true)
                        .open(&path)
                        .unwrap();
                    let (events, _) = broadcast::channel(64);
                    let monitor = Monitor::new(
                        session_id,
                        vec![],
                        false,
                        events,
                        Some(Arc::new(Mutex::new(file))),
                    );
                    for _ in 0..25 {
                        monitor.observe_stderr(payload.clone());
                    }
                    monitor.mark_exited(Some(0), EndedBy::Client);
                    monitor.check_record_ok().unwrap();
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }

        let content = std::fs::read_to_string(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 6 * 26);
        for line in lines {
            let _: Value = serde_json::from_str(line).expect("each line is intact JSON");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn record_write_failure_is_detected() {
        let full = File::options().write(true).open("/dev/full").unwrap();
        let (events, _) = broadcast::channel(16);
        let monitor = Monitor::new(1, vec![], false, events, Some(Arc::new(Mutex::new(full))));
        monitor.observe_stderr("boom".to_string());
        assert!(monitor.check_record_ok().is_err());
    }

    #[test]
    fn rejects_unknown_ended_by_and_direction_with_line_numbers() {
        let path = temp_record("invalid-fields");
        {
            let mut file = File::create(&path).unwrap();
            writeln!(
                file,
                "{}",
                json!({"SessionId": 1, "Seq": 1, "Direction": "client-to-server", "Body": "{}"})
            )
            .unwrap();
            writeln!(
                file,
                "{}",
                json!({"SessionEnd": {"SessionId": 1, "EndedBy": "mystery"}})
            )
            .unwrap();
        }
        let err = score_record(&path, Party::Both).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(":2:"), "{err}");

        {
            let mut file = File::create(&path).unwrap();
            writeln!(
                file,
                "{}",
                json!({"SessionId": 1, "Seq": 1, "Direction": "sideways", "Body": "{}"})
            )
            .unwrap();
        }
        let err = score_record(&path, Party::Both).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains(":1:"), "{err}");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn replay_preserves_multiple_findings_with_same_code_and_fills_method() {
        let path = temp_record("multiset");
        let lines = [
            json!({
                "SessionId": 1,
                "Seq": 1,
                "Direction": "client-to-server",
                "Body": json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"processId": null, "rootUri": null, "capabilities": {}}}).to_string(),
                "Findings": [],
            }),
            json!({
                "SessionId": 1,
                "Seq": 2,
                "Direction": "server-to-client",
                "Body": json!({"jsonrpc": "2.0", "id": 1, "result": {"capabilities": {"hoverProvider": true}}}).to_string(),
                "Findings": [],
            }),
            json!({
                "SessionId": 1,
                "Seq": 3,
                "Direction": "client-to-server",
                "Body": json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}).to_string(),
                "Findings": [],
            }),
            json!({
                "SessionId": 1,
                "Seq": 4,
                "Direction": "client-to-server",
                "Body": json!({"jsonrpc": "2.0", "id": 2, "method": "textDocument/hover", "params": {}}).to_string(),
                "Findings": [
                    {"Code": "types/missing-property", "Severity": "error", "Message": "first"}
                ],
            }),
        ];
        {
            let mut file = File::create(&path).unwrap();
            for line in lines {
                writeln!(file, "{line}").unwrap();
            }
        }
        let report = score_record(&path, Party::Client).unwrap();
        let _ = std::fs::remove_file(&path);

        let missing: Vec<&ReportedFinding> = report
            .findings
            .iter()
            .filter(|f| f.seq == 4 && f.code == "types/missing-property")
            .collect();
        assert_eq!(missing.len(), 2, "{:?}", report.findings);
        assert_eq!(missing[0].source, "record");
        assert_eq!(missing[1].source, "replay");
        assert_eq!(missing[0].method.as_deref(), Some("textDocument/hover"));
        assert_eq!(missing[1].method.as_deref(), Some("textDocument/hover"));
    }
}
