//! The checking proxy: an editor starts it as its language server, and it starts the real server,
//! forwards every frame in both directions and checks every message on the way.
//!
//! Frames are forwarded with their content unchanged and a fresh `Content-Length` header, so a
//! malformed header from one side reaches the other side well formed (and is reported).

use std::fs::File;
use std::io::{self, BufReader};
use std::process::{Child, ExitStatus};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::json;
use tokio::sync::broadcast;

use crate::finding::Finding;
use crate::framing::{FrameReader, FramingError, Limits};
use crate::monitor::{Direction, EndedBy, Monitor, Retention};
use crate::session::{
    StderrEnd, read_stderr, reap_process_group, spawn, terminate_child, write_frame,
};
use crate::web::{self, AppState, UiMode};

pub struct ProxyOptions {
    pub command: Vec<String>,
    pub record: Option<File>,
    pub web_ui_port: Option<u16>,
    /// How long the rest of the transport may take after a stream closed or the server exited.
    pub shutdown_grace: Duration,
    /// The limits on the frames of both sides.
    pub limits: Limits,
}

const EXIT_VIOLATION: i32 = 254;
const POLL_INTERVAL: Duration = Duration::from_millis(25);
/// What the web UI can show after a reload. An editor may keep the proxy running for days, and the
/// record file has every message.
const UI_RETENTION: Retention = Retention {
    max_messages: Some(20_000),
    max_bytes: Some(64 * 1024 * 1024),
};

enum ForwardEnd {
    Eof,
    InvalidFraming(Finding),
    Read(io::Error),
    Write(io::Error),
}

/// Runs until the child and its output finish, or until the transport fails.
pub fn run(options: ProxyOptions) -> io::Result<i32> {
    let (events, _) = broadcast::channel(4096);
    let record = options.record.map(|f| Arc::new(Mutex::new(f)));
    let retention = if options.web_ui_port.is_some() {
        UI_RETENTION
    } else {
        Retention::NONE
    };
    let monitor = Monitor::new(1, options.command.clone(), false, events.clone(), record);
    let monitor = Arc::new(monitor.with_retention(retention));
    let limits = options.limits;

    // A bind or setup failure must not leave a language server behind.
    let url = options
        .web_ui_port
        .map(|port| {
            let state = AppState::observing(UiMode::Proxy, Arc::clone(&monitor), events)?;
            web::serve_in_background(state, port)
        })
        .transpose()?;

    let mut child = spawn(&options.command)?;
    let mut server_stdin = child.stdin.take().expect("stdin is piped");
    let server_stdout = child.stdout.take().expect("stdout is piped");
    let server_stderr = child.stderr.take().expect("stderr is piped");
    if let Some(url) = url {
        eprintln!("{}", json!({"Url": url}));
    }

    let (done, completions) = mpsc::channel();
    {
        let monitor = Arc::clone(&monitor);
        let done = done.clone();
        thread::spawn(move || {
            let direction = Direction::ServerToClient;
            let end = forward(
                &monitor,
                server_stdout,
                &mut io::stdout(),
                direction,
                limits,
            );
            let _ = done.send((direction, end));
        });
    }
    let stderr_end = Arc::new(StderrEnd::default());
    {
        let monitor = Arc::clone(&monitor);
        let stderr_end = Arc::clone(&stderr_end);
        thread::spawn(move || {
            read_stderr(&monitor, server_stderr, true);
            stderr_end.reach();
        });
    }
    {
        let monitor = Arc::clone(&monitor);
        thread::spawn(move || {
            let direction = Direction::ClientToServer;
            let end = forward(&monitor, io::stdin(), &mut server_stdin, direction, limits);
            // Report who closed the stream before dropping stdin and waking the child.
            let _ = done.send((direction, end));
            drop(server_stdin);
        });
    }

    let mut ended_by = None;
    let result = supervise(
        &mut child,
        &completions,
        &mut ended_by,
        options.shutdown_grace,
    );
    let status = match &result {
        Ok(Some(status)) => {
            reap_process_group(&child);
            Some(*status)
        }
        _ => {
            // Reap the child process group on every failure, without waiting for editor stdin.
            terminate_child(&mut child).ok()
        }
    };
    stderr_end.wait();
    monitor.mark_exited(
        status.and_then(|s| s.code()),
        ended_by.unwrap_or(EndedBy::Server),
    );
    monitor.check_record_ok()?;
    Ok(match result? {
        Some(status) => exit_code(status),
        None => EXIT_VIOLATION,
    })
}

/// The server's exit code, or 128 plus the signal that ended it.
fn exit_code(status: ExitStatus) -> i32 {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128 + signal;
    }
    status.code().unwrap_or(1)
}

fn supervise(
    child: &mut Child,
    completions: &mpsc::Receiver<(Direction, ForwardEnd)>,
    ended_by: &mut Option<EndedBy>,
    grace: Duration,
) -> io::Result<Option<ExitStatus>> {
    let mut status = None;
    let mut output_finished = false;
    let mut deadline = None;
    loop {
        match completions.recv_timeout(POLL_INTERVAL) {
            Ok((direction, end)) => {
                let source = if direction == Direction::ClientToServer {
                    EndedBy::Client
                } else {
                    EndedBy::Server
                };
                let destination = if source == EndedBy::Client {
                    EndedBy::Server
                } else {
                    EndedBy::Client
                };
                match end {
                    ForwardEnd::Eof => {
                        ended_by.get_or_insert(source);
                        output_finished |= source == EndedBy::Server;
                        deadline.get_or_insert_with(|| Instant::now() + grace);
                    }
                    ForwardEnd::InvalidFraming(finding) => {
                        // The server may exit with 254 itself; this line tells the two apart.
                        eprintln!(
                            "lsp-touchstone: the framing from {source:?} cannot be read further: {}: {}",
                            finding.code, finding.message
                        );
                        *ended_by = Some(source);
                        return Ok(None);
                    }
                    ForwardEnd::Read(err) => {
                        *ended_by = Some(source);
                        return Err(io::Error::new(
                            err.kind(),
                            format!("reading {source:?}: {err}"),
                        ));
                    }
                    ForwardEnd::Write(err) => {
                        *ended_by = Some(destination);
                        return Err(io::Error::new(
                            err.kind(),
                            format!("writing to {destination:?}: {err}"),
                        ));
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) if output_finished => {
                // Both forwarders finished; there is no channel left to wait on.
                thread::sleep(POLL_INTERVAL);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(io::Error::other("the proxy forwarding thread stopped"));
            }
        }

        if status.is_none() {
            status = child.try_wait()?;
            if status.is_some() {
                ended_by.get_or_insert(EndedBy::Server);
                deadline.get_or_insert_with(|| Instant::now() + grace);
            }
        }
        if output_finished && status.is_some() {
            while let Ok((direction, end)) = completions.try_recv() {
                let source = if direction == Direction::ClientToServer {
                    EndedBy::Client
                } else {
                    EndedBy::Server
                };
                let destination = if source == EndedBy::Client {
                    EndedBy::Server
                } else {
                    EndedBy::Client
                };
                match end {
                    ForwardEnd::Eof => {}
                    ForwardEnd::InvalidFraming(finding) => {
                        eprintln!(
                            "lsp-touchstone: the framing from {source:?} cannot be read further: {}: {}",
                            finding.code, finding.message
                        );
                        *ended_by = Some(source);
                        return Ok(None);
                    }
                    ForwardEnd::Read(err) => {
                        *ended_by = Some(source);
                        return Err(io::Error::new(
                            err.kind(),
                            format!("reading {source:?}: {err}"),
                        ));
                    }
                    ForwardEnd::Write(err) => {
                        *ended_by = Some(destination);
                        return Err(io::Error::new(
                            err.kind(),
                            format!("writing to {destination:?}: {err}"),
                        ));
                    }
                }
            }
            return Ok(status);
        }
        if deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the proxy transport did not finish after closing",
            ));
        }
    }
}

fn forward(
    monitor: &Monitor,
    from: impl io::Read,
    to: &mut impl io::Write,
    direction: Direction,
    limits: Limits,
) -> ForwardEnd {
    let mut reader = FrameReader::with_limits(BufReader::new(from), limits);
    loop {
        match reader.read_frame() {
            Ok(Some(frame)) => {
                let body = String::from_utf8_lossy(&frame.body).into_owned();
                monitor.observe(direction, body, frame.offset, frame.findings, false);
                if let Err(err) = write_frame(to, &frame.body) {
                    return ForwardEnd::Write(err);
                }
            }
            Ok(None) => return ForwardEnd::Eof,
            Err(FramingError::Io(err)) => return ForwardEnd::Read(err),
            Err(FramingError::Fatal(finding)) => {
                let offset = finding.offset;
                let mut findings = reader.take_findings();
                findings.push(finding.clone());
                monitor.observe(direction, String::new(), offset, findings, false);
                return ForwardEnd::InvalidFraming(finding);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_checked_and_forwarded_unchanged() {
        let first = r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#;
        let second = r#"{"jsonrpc":"2.0","method":"exit"}"#;
        let frame = |body: &str| format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let input = frame(first) + &frame(second);
        let (events, _) = broadcast::channel(64);
        let monitor = Monitor::new(1, vec![], false, events, None);
        let mut output = Vec::new();
        assert!(matches!(
            forward(
                &monitor,
                input.as_bytes(),
                &mut output,
                Direction::ClientToServer,
                Limits::default(),
            ),
            ForwardEnd::Eof
        ));
        assert_eq!(String::from_utf8(output).unwrap(), input);
        let messages = monitor.messages(None);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].method.as_deref(), Some("exit"));
        assert_eq!(messages[1].offset, Some(frame(first).len() as u64));
    }
}
