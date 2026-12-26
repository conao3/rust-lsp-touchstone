//! A strict client session: one language server process driven over stdio. Every message in
//! both directions goes through a [`Monitor`].

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::framing::{FrameReader, FramingError, Limits};
use crate::jsonrpc::Kind;
pub use crate::monitor::{Direction, Event, LoggedMessage, SessionInfo, SessionState};
use crate::monitor::{EndedBy, Monitor};

const KILL_GRACE: Duration = Duration::from_millis(200);
/// A longer stderr line is logged in parts of this many bytes.
const STDERR_LINE_BYTES: usize = 64 * 1024;
const KILL_POLL: Duration = Duration::from_millis(10);
/// How long the rest of a server's stderr may take after the server exited. A process the server
/// left behind can hold the pipe open for longer.
const STDERR_GRACE: Duration = Duration::from_secs(1);

pub struct SessionOptions {
    pub command: Vec<String>,
    pub auto_respond: bool,
    /// The limits on the frames the server sends.
    pub limits: Limits,
}

struct WriteJob {
    body: String,
    auto: bool,
    reply: Option<mpsc::Sender<io::Result<LoggedMessage>>>,
}

/// Tells whoever ends a session that the server's stderr was read to its end.
#[derive(Default)]
pub(crate) struct StderrEnd {
    reached: Mutex<bool>,
    changed: Condvar,
}

impl StderrEnd {
    pub(crate) fn reach(&self) {
        *self.reached.lock().unwrap() = true;
        self.changed.notify_all();
    }

    /// Waits until the end is reached, for [`STDERR_GRACE`] at most; later calls do not wait again.
    /// Call it after the server exited and before [`Monitor::mark_exited`], which drops later
    /// lines.
    pub(crate) fn wait(&self) {
        let reached = self.reached.lock().unwrap();
        let (mut reached, _) = self
            .changed
            .wait_timeout_while(reached, STDERR_GRACE, |reached| !*reached)
            .unwrap();
        *reached = true;
    }
}

enum ChildState {
    Running(Child),
    Reaped(ExitStatus),
}

struct SessionInner {
    monitor: Arc<Monitor>,
    auto_respond: bool,
    limits: Limits,
    child: Mutex<ChildState>,
    tx: Mutex<Option<mpsc::Sender<WriteJob>>>,
    next_request_id: AtomicI64,
    /// Set when this client kills the server, so the session counts as ended by the client.
    killed: AtomicBool,
    closed: AtomicBool,
    /// Set when no further message of the server can be read.
    output_ended: AtomicBool,
    stderr_end: StderrEnd,
}

/// The server's output streams before anything reads them.
struct ServerOutput {
    stdout: ChildStdout,
    stderr: ChildStderr,
}

/// Control handle for a running client session. Dropping the last handle terminates the server.
pub struct Session {
    inner: Arc<SessionInner>,
}

/// Configures `cmd` to run in its own process group on Unix and, on Linux, to receive `SIGKILL`
/// if this parent process dies unexpectedly.
pub fn configure_child(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        #[cfg(target_os = "linux")]
        {
            let parent_pid = unsafe { libc::getpid() };
            unsafe {
                cmd.pre_exec(move || {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if libc::getppid() != parent_pid {
                        libc::_exit(1);
                    }
                    Ok(())
                });
            }
        }
    }
    #[cfg(not(unix))]
    let _ = cmd;
}

/// Sends `SIGKILL` to any remaining members of `child`'s Unix process group.
/// Call only before or immediately as `child` is reaped so its PID cannot be reused.
pub fn reap_process_group(child: &Child) {
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = child;
}

/// Terminates `child` and its Unix process group (`SIGTERM`, then `SIGKILL` after a short grace
/// period) and waits until `child` is reaped.
pub fn terminate_child(child: &mut Child) -> io::Result<ExitStatus> {
    if let Some(status) = child.try_wait()? {
        reap_process_group(child);
        return Ok(status);
    }
    #[cfg(unix)]
    {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
        }
        let deadline = Instant::now() + KILL_GRACE;
        loop {
            if let Some(status) = child.try_wait()? {
                reap_process_group(child);
                return Ok(status);
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(KILL_POLL);
        }
        reap_process_group(child);
    }
    let _ = child.kill();
    let status = child.wait()?;
    reap_process_group(child);
    Ok(status)
}

/// Spawns `command` with piped stdio in an isolated process group.
pub fn spawn(command: &[String]) -> io::Result<Child> {
    let (program, args) = command
        .split_first()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the command is empty"))?;
    let mut cmd = Command::new(program);
    configure_child(&mut cmd);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

/// Logs each line of a server's stderr, a line over [`STDERR_LINE_BYTES`] in parts; `echo` also
/// copies it to this process's stderr.
pub fn read_stderr(monitor: &Monitor, stderr: impl Read, echo: bool) {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    let mut continued = false;
    loop {
        let carried = line.len();
        let read = (&mut reader)
            .take((STDERR_LINE_BYTES - carried) as u64)
            .read_until(b'\n', &mut line);
        let ended = !matches!(read, Ok(n) if n > 0);
        if ended && line.is_empty() {
            return;
        }
        if echo {
            let _ = io::stderr().write_all(&line[carried..]);
        }
        let complete = ended || line.ends_with(b"\n");
        // Do not split a character between two parts.
        let rest = match std::str::from_utf8(&line) {
            Err(err) if !complete && err.error_len().is_none() => line.split_off(err.valid_up_to()),
            _ => Vec::new(),
        };
        let text = String::from_utf8_lossy(&line);
        let text = if complete {
            text.trim_end_matches(['\r', '\n'])
        } else {
            &text
        };
        if !(continued && text.is_empty()) {
            monitor.observe_stderr(text.to_string());
        }
        if ended {
            return;
        }
        continued = !complete;
        line = rest;
    }
}

pub fn write_frame(out: &mut impl Write, body: &[u8]) -> io::Result<u64> {
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    out.write_all(header.as_bytes())?;
    out.write_all(body)?;
    out.flush()?;
    Ok((header.len() + body.len()) as u64)
}

fn broken_pipe() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "the server's stdin is closed")
}

impl SessionInner {
    fn close_writer(&self) {
        *self.tx.lock().unwrap() = None;
    }

    fn kill(&self) -> io::Result<()> {
        let status = {
            let mut guard = self.child.lock().unwrap();
            match &mut *guard {
                ChildState::Reaped(status) => *status,
                ChildState::Running(child) => {
                    let status = match child.try_wait()? {
                        Some(status) => {
                            self.close_writer();
                            reap_process_group(child);
                            status
                        }
                        None => {
                            self.killed.store(true, Ordering::SeqCst);
                            self.closed.store(true, Ordering::SeqCst);
                            self.close_writer();
                            terminate_child(child)?
                        }
                    };
                    *guard = ChildState::Reaped(status);
                    status
                }
            }
        };
        self.exited(status);
        Ok(())
    }

    fn exited(&self, status: ExitStatus) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_writer();
        let ended_by = if self.killed.load(Ordering::SeqCst) {
            EndedBy::Client
        } else {
            EndedBy::Server
        };
        self.stderr_end.wait();
        self.monitor.mark_exited(status.code(), ended_by);
    }

    fn send(&self, body: String, auto: bool) -> io::Result<LoggedMessage> {
        let sender = self.tx.lock().unwrap().clone().ok_or_else(broken_pipe)?;
        let (reply_tx, reply_rx) = mpsc::channel();
        sender
            .send(WriteJob {
                body,
                auto,
                reply: Some(reply_tx),
            })
            .map_err(|_| broken_pipe())?;
        reply_rx.recv().map_err(|_| broken_pipe())?
    }

    fn enqueue_auto(&self, body: String) {
        let Some(sender) = self.tx.lock().unwrap().clone() else {
            return;
        };
        let _ = sender.send(WriteJob {
            body,
            auto: true,
            reply: None,
        });
    }

    fn writer_loop(&self, mut stdin: Option<ChildStdin>, rx: mpsc::Receiver<WriteJob>) {
        let mut offset = 0u64;
        while let Ok(job) = rx.recv() {
            let result = if self.closed.load(Ordering::SeqCst) {
                stdin = None;
                Err(broken_pipe())
            } else if let Some(out) = stdin.as_mut() {
                let bytes = job.body.clone().into_bytes();
                let logged = self.monitor.observe(
                    Direction::ClientToServer,
                    job.body,
                    offset,
                    Vec::new(),
                    job.auto,
                );
                match write_frame(out, &bytes) {
                    Ok(written) => {
                        offset += written;
                        Ok(logged)
                    }
                    Err(err) => {
                        stdin = None;
                        Err(err)
                    }
                }
            } else {
                Err(broken_pipe())
            };
            if let Some(reply) = job.reply {
                let _ = reply.send(result);
            }
        }
    }

    fn read_server(&self, stdout: impl Read) {
        let mut reader = FrameReader::with_limits(BufReader::new(stdout), self.limits);
        loop {
            match reader.read_frame() {
                Ok(Some(frame)) => {
                    let body = String::from_utf8_lossy(&frame.body).into_owned();
                    let logged = self.monitor.observe(
                        Direction::ServerToClient,
                        body,
                        frame.offset,
                        frame.findings,
                        false,
                    );
                    if self.auto_respond && logged.kind == Some(Kind::Request) {
                        self.auto_respond(&logged);
                    }
                }
                Ok(None) | Err(FramingError::Io(_)) => return,
                Err(FramingError::Fatal(finding)) => {
                    let offset = finding.offset;
                    let mut findings = reader.take_findings();
                    findings.push(finding);
                    self.monitor.observe(
                        Direction::ServerToClient,
                        String::new(),
                        offset,
                        findings,
                        false,
                    );
                    return;
                }
            }
        }
    }

    fn wait_for_exit(&self) {
        loop {
            let outcome = {
                let mut guard = self.child.lock().unwrap();
                match &mut *guard {
                    ChildState::Reaped(status) => Ok(Some(*status)),
                    ChildState::Running(child) => match child.try_wait() {
                        Ok(Some(status)) => {
                            reap_process_group(child);
                            *guard = ChildState::Reaped(status);
                            Ok(Some(status))
                        }
                        Ok(None) => Ok(None),
                        Err(err) => Err(err),
                    },
                }
            };
            match outcome {
                Ok(Some(status)) => {
                    self.exited(status);
                    return;
                }
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => return,
            }
        }
    }

    fn auto_respond(&self, request: &LoggedMessage) {
        let Ok(value) = serde_json::from_str::<Value>(&request.body) else {
            return;
        };
        let Some(id) = value.get("id").cloned() else {
            return;
        };
        let method = request.method.as_deref().unwrap_or_default();
        let outcome = match method {
            "workspace/configuration" => {
                let items = value["params"]["items"]
                    .as_array()
                    .map_or(0, |items| items.len());
                Ok(Value::Array(vec![Value::Null; items]))
            }
            "workspace/applyEdit" => Ok(json!({
                "applied": false,
                "failureReason": "lsp-touchstone does not apply workspace edits",
            })),
            "window/showDocument" => Ok(json!({"success": false})),
            "window/workDoneProgress/create"
            | "client/registerCapability"
            | "client/unregisterCapability"
            | "window/showMessageRequest"
            | "workspace/workspaceFolders" => Ok(Value::Null),
            m if m.starts_with("workspace/") && m.ends_with("/refresh") => Ok(Value::Null),
            _ => Err(
                json!({"code": -32601, "message": format!("lsp-touchstone does not handle {method}")}),
            ),
        };
        let response = match outcome {
            Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
            Err(error) => json!({"jsonrpc": "2.0", "id": id, "error": error}),
        };
        self.enqueue_auto(response.to_string());
    }
}

impl Session {
    pub fn start(
        id: u64,
        options: SessionOptions,
        events: broadcast::Sender<Event>,
        record: Option<Arc<Mutex<File>>>,
    ) -> io::Result<Arc<Session>> {
        let (session, output) = Self::launch(id, options, events, record)?;
        session.read(output);
        Ok(session)
    }

    /// Starts a session with a first request, which is logged even when the server exits at once:
    /// reading the server, and with it noticing its exit, starts after the request was sent. The
    /// second value is the outcome of sending it. The request must fit in a pipe, because a server
    /// may write before it reads.
    pub(crate) fn start_with_request(
        id: u64,
        options: SessionOptions,
        events: broadcast::Sender<Event>,
        record: Option<Arc<Mutex<File>>>,
        method: &str,
        params: Value,
    ) -> io::Result<(Arc<Session>, io::Result<LoggedMessage>)> {
        let (session, output) = Self::launch(id, options, events, record)?;
        let sent = session.send_request(method, Some(params));
        session.read(output);
        Ok((session, sent))
    }

    /// Spawns the server and the thread that writes to it.
    fn launch(
        id: u64,
        options: SessionOptions,
        events: broadcast::Sender<Event>,
        record: Option<Arc<Mutex<File>>>,
    ) -> io::Result<(Arc<Session>, ServerOutput)> {
        let mut child = spawn(&options.command)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let monitor = Arc::new(Monitor::new(
            id,
            options.command,
            options.auto_respond,
            events,
            record,
        ));
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(SessionInner {
            monitor,
            auto_respond: options.auto_respond,
            limits: options.limits,
            child: Mutex::new(ChildState::Running(child)),
            tx: Mutex::new(Some(tx)),
            next_request_id: AtomicI64::new(1),
            killed: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            output_ended: AtomicBool::new(false),
            stderr_end: StderrEnd::default(),
        });

        let writer = Arc::clone(&inner);
        thread::spawn(move || writer.writer_loop(stdin, rx));

        let output = ServerOutput { stdout, stderr };
        Ok((Arc::new(Session { inner }), output))
    }

    /// Starts the threads that read the server's output and notice its exit.
    fn read(&self, output: ServerOutput) {
        let ServerOutput { stdout, stderr } = output;
        let reader = Arc::clone(&self.inner);
        thread::spawn(move || {
            reader.read_server(stdout);
            reader.output_ended.store(true, Ordering::SeqCst);
            reader.wait_for_exit();
        });

        let reader = Arc::clone(&self.inner);
        thread::spawn(move || {
            read_stderr(&reader.monitor, stderr, false);
            reader.stderr_end.reach();
        });
    }

    /// Whether no further message of the server can be read: its stdout ended, or its framing is
    /// broken. Every message before that is logged.
    pub(crate) fn output_ended(&self) -> bool {
        self.inner.output_ended.load(Ordering::SeqCst)
    }

    pub fn monitor(&self) -> &Arc<Monitor> {
        &self.inner.monitor
    }

    pub fn info(&self) -> SessionInfo {
        self.inner.monitor.info()
    }

    pub fn messages(&self, after_seq: Option<u64>) -> Vec<LoggedMessage> {
        self.inner.monitor.messages(after_seq)
    }

    /// Kills the server and waits for it, so that the session is exited when this returns.
    pub fn kill(&self) -> io::Result<()> {
        self.inner.kill()
    }

    pub fn send_request(&self, method: &str, params: Option<Value>) -> io::Result<LoggedMessage> {
        let id = self.inner.next_request_id.fetch_add(1, Ordering::SeqCst);
        let mut message = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        self.inner.send(message.to_string(), false)
    }

    pub fn send_notification(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> io::Result<LoggedMessage> {
        let mut message = json!({"jsonrpc": "2.0", "method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        self.inner.send(message.to_string(), false)
    }

    /// Sends `body` as the content of one frame, unchanged, even when it is not valid JSON-RPC.
    pub fn send_raw(&self, body: String) -> io::Result<LoggedMessage> {
        self.inner.send(body, false)
    }

    pub fn open_file(&self, path: &Path, language_id: &str) -> io::Result<LoggedMessage> {
        let path = std::fs::canonicalize(path)?;
        let text = std::fs::read_to_string(&path)?;
        let uri = url::Url::from_file_path(&path)
            .map_err(|()| io::Error::new(io::ErrorKind::InvalidInput, "not an absolute path"))?;
        self.send_notification(
            "textDocument/didOpen",
            Some(json!({
                "textDocument": {
                    "uri": uri.as_str(),
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            })),
        )
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.inner.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static NEXT_TEST_ID: AtomicU64 = AtomicU64::new(1);

    fn frame(body: &str) -> String {
        format!("Content-Length: {}\r\n\r\n{body}", body.len())
    }

    /// Starts `sh` as a server that writes `output` and then reads its stdin until it closes.
    fn scripted_server(output: &str) -> (Arc<Session>, broadcast::Receiver<Event>) {
        start_script(format!("printf '%s' '{output}'; cat > /dev/null"))
    }

    /// Like [`scripted_server`], but writes `output` only after the first line of a client message
    /// arrives. The client logs a message before writing it, so `output` is always logged after it.
    fn replying_server(output: &str) -> (Arc<Session>, broadcast::Receiver<Event>) {
        start_script(format!(
            "read -r _ && printf '%s' '{output}'; cat > /dev/null"
        ))
    }

    fn start_script(script: String) -> (Arc<Session>, broadcast::Receiver<Event>) {
        let (events, receiver) = broadcast::channel(64);
        let session = Session::start(
            1,
            SessionOptions {
                command: vec!["sh".to_string(), "-c".to_string(), script],
                auto_respond: true,
                limits: Limits::default(),
            },
            events,
            None,
        )
        .unwrap();
        (session, receiver)
    }

    fn wait_for(session: &Session, count: usize) -> Vec<LoggedMessage> {
        for _ in 0..200 {
            let messages = session.messages(None);
            if messages.len() >= count {
                return messages;
            }
            thread::sleep(Duration::from_millis(10));
        }
        panic!(
            "expected {count} messages, got {:?}",
            session.messages(None)
        );
    }

    fn codes(message: &LoggedMessage) -> Vec<&'static str> {
        message.findings.iter().map(|f| f.code).collect()
    }

    #[test]
    fn answers_a_server_request_and_reports_it_before_initialize() {
        let request = r#"{"jsonrpc":"2.0","id":"s1","method":"workspace/configuration","params":{"items":[{},{}]}}"#;
        let (session, _events) = scripted_server(&frame(request));
        let messages = wait_for(&session, 2);

        assert_eq!(messages[0].direction, Direction::ServerToClient);
        assert_eq!(
            codes(&messages[0]),
            vec!["lifecycle/server-message-before-initialize-result"]
        );

        let answer = &messages[1];
        assert!(answer.auto);
        assert_eq!(answer.paired_seq, Some(1));
        assert_eq!(answer.method.as_deref(), Some("workspace/configuration"));
        let body: Value = serde_json::from_str(&answer.body).unwrap();
        assert_eq!(body["result"], json!([null, null]));
        session.kill().unwrap();
    }

    #[test]
    fn pairs_responses_and_checks_the_lifecycle_of_the_client() {
        let response = r#"{"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}"#;
        let (session, _events) = scripted_server("");
        let early = session
            .send_notification("initialized", Some(json!({})))
            .unwrap();
        assert_eq!(
            codes(&early),
            vec!["lifecycle/client-message-before-initialize-result"]
        );
        drop(session);

        let (session, _events) = replying_server(&frame(response));
        let request = session
            .send_request(
                "initialize",
                Some(json!({"processId": null, "rootUri": null, "capabilities": {}})),
            )
            .unwrap();
        assert!(request.findings.is_empty());
        let messages = wait_for(&session, 2);
        assert_eq!(messages[1].paired_seq, Some(request.seq));
        assert!(messages[1].findings.is_empty());

        session.send_request("shutdown", None).unwrap();
        let late = session
            .send_notification("initialized", Some(json!({})))
            .unwrap();
        assert_eq!(
            codes(&late),
            vec!["lifecycle/client-message-after-shutdown"]
        );
        let exit = session.send_notification("exit", None).unwrap();
        assert!(exit.findings.is_empty());
        session.kill().unwrap();
        assert_eq!(session.info().state, SessionState::Exited);
    }

    #[test]
    fn a_long_stderr_line_is_logged_in_parts() {
        let (events, _) = broadcast::channel(16);
        let monitor = Monitor::new(1, vec![], false, events, None);
        let long = format!("x{}", "é".repeat(STDERR_LINE_BYTES / 2));
        let exact = "y".repeat(STDERR_LINE_BYTES);
        let input = format!("short\r\n\n{long}\n{exact}\nlast");
        read_stderr(&monitor, input.as_bytes(), false);
        let lines: Vec<String> = monitor.messages(None).into_iter().map(|m| m.body).collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[..2], ["short", ""]);
        assert_eq!(lines[2].len(), STDERR_LINE_BYTES - 1);
        assert_eq!(format!("{}{}", lines[2], lines[3]), long);
        assert_eq!(lines[4..], [exact.as_str(), "last"]);
    }

    #[test]
    fn a_stderr_that_stays_open_does_not_hold_the_end_of_a_session() {
        let end = StderrEnd::default();
        let started = Instant::now();
        end.wait();
        assert!(started.elapsed() >= STDERR_GRACE);
        let started = Instant::now();
        end.wait();
        assert!(started.elapsed() < STDERR_GRACE);
    }

    #[cfg(unix)]
    #[test]
    fn kill_reaps_child_and_grandchild_processes() {
        let pid_file = std::env::temp_dir().join(format!(
            "lsp-touchstone-session-pgid-{}-{}",
            std::process::id(),
            NEXT_TEST_ID.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_file(&pid_file);
        let script = format!(
            "sleep 1000 & printf '%s\\n' \"$!\" > '{}'; wait",
            pid_file.display()
        );
        let (events, _rx) = broadcast::channel(16);
        let session = Session::start(
            1,
            SessionOptions {
                command: vec!["sh".to_string(), "-c".to_string(), script],
                auto_respond: false,
                limits: Limits::default(),
            },
            events,
            None,
        )
        .unwrap();

        let mut grandchild_pid: Option<libc::pid_t> = None;
        for _ in 0..200 {
            if let Ok(text) = std::fs::read_to_string(&pid_file)
                && let Ok(pid) = text.trim().parse::<libc::pid_t>()
            {
                grandchild_pid = Some(pid);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = std::fs::remove_file(&pid_file);
        let grandchild = grandchild_pid.expect("grandchild pid was recorded");
        assert_eq!(unsafe { libc::kill(grandchild, 0) }, 0);

        session.kill().unwrap();
        assert_eq!(session.info().state, SessionState::Exited);

        // A killed process is there until its new parent, PID 1, reaps it; some reap in intervals.
        let mut gone = false;
        for _ in 0..500 {
            if unsafe { libc::kill(grandchild, 0) } != 0 {
                gone = true;
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(gone, "grandchild process {grandchild} survived kill()");
    }

    #[test]
    fn large_send_does_not_deadlock_with_server_requests_or_kill() {
        let script = r#"
            i=0
            while [ "$i" -lt 250 ]; do
                body=$(printf '{"jsonrpc":"2.0","id":%d,"method":"workspace/configuration","params":{"items":[{},{}]}}' "$i")
                printf 'Content-Length: %d\r\n\r\n%s' "${#body}" "$body"
                i=$((i + 1))
            done
            sleep 60
        "#;
        let (events, _rx) = broadcast::channel(1024);
        let session = Session::start(
            1,
            SessionOptions {
                command: vec!["sh".to_string(), "-c".to_string(), script.to_string()],
                auto_respond: true,
                limits: Limits::default(),
            },
            events,
            None,
        )
        .unwrap();

        let sender_session = Arc::clone(&session);
        let sender = thread::spawn(move || sender_session.send_raw("x".repeat(1024 * 1024)));

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let received = session
                .messages(None)
                .iter()
                .filter(|m| m.direction == Direction::ServerToClient)
                .count();
            if received >= 250 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for server requests while writer was blocked (got {received})"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let kill_started = Instant::now();
        session.kill().unwrap();
        assert!(
            kill_started.elapsed() < Duration::from_secs(3),
            "kill() took too long while send_raw was blocked"
        );
        let _ = sender.join().expect("send_raw thread finished");
    }
}
