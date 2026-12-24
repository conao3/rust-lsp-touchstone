//! The lifecycle around `initialize`, `initialized`, `shutdown` and `exit`, and the findings that
//! only the end of a session decides.

use crate::codes;
use crate::finding::{Finding, Severity};
use crate::jsonrpc::Kind;

use super::{Check, EndedBy, State};

const NOTIFICATIONS_BEFORE_INITIALIZE_RESULT: &[&str] = &[
    "window/showMessage",
    "window/logMessage",
    "telemetry/event",
    "$/progress",
];

impl Check<'_> {
    pub(super) fn lifecycle(&mut self, kind: Kind, method: &str) {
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
                    codes::LIFECYCLE_INITIALIZE_REPEATED,
                    "the client must not repeat initialize unless the last response allowed a retry"
                        .to_string(),
                );
            } else if kind == Kind::Notification && method == "initialized" && p.initialized {
                self.error(
                    codes::LIFECYCLE_INITIALIZED_REPEATED,
                    "the client must send initialized only once".to_string(),
                );
            } else if kind == Kind::Notification
                && method == "initialized"
                && p.initialize_answered
                && !p.initialize_succeeded
            {
                self.error(
                    codes::LIFECYCLE_INITIALIZED_WITHOUT_SUCCESS,
                    "the client must not send initialized after an initialize error".to_string(),
                );
            } else if p.shutdown_sent && !(kind == Kind::Notification && method == "exit") {
                self.error(
                    codes::LIFECYCLE_CLIENT_MESSAGE_AFTER_SHUTDOWN,
                    "after a shutdown request the client may send no request or notification but exit"
                        .to_string(),
                );
            } else if !p.initialize_answered
                && !(kind == Kind::Request && method == "initialize")
                && !(kind == Kind::Notification && method == "exit")
            {
                self.error(
                    codes::LIFECYCLE_CLIENT_MESSAGE_BEFORE_INITIALIZE_RESULT,
                    "the client must not send requests or notifications before the server answers initialize".to_string(),
                );
            } else if p.initialize_answered
                && !p.initialized
                && !(kind == Kind::Notification && matches!(method, "initialized" | "exit"))
                && !(kind == Kind::Request && method == "initialize" && p.initialize_retry_allowed)
            {
                self.error(
                    codes::LIFECYCLE_CLIENT_MESSAGE_BEFORE_INITIALIZED,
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
                    codes::LIFECYCLE_SERVER_MESSAGE_BEFORE_INITIALIZE_RESULT,
                    format!("the server must not send {method} before it answers initialize"),
                );
            }
        }
    }
}

/// The findings the end of a session decides, with the seq of the message each belongs to: requests
/// still waiting never got a response, and the side that ended the session may have skipped
/// `shutdown` or `exit`.
pub(super) fn end_findings(state: &State, ended_by: EndedBy) -> Vec<(u64, Finding)> {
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
                codes::JSONRPC_REQUEST_NEVER_ANSWERED,
                format!(
                    "{} (id {key}) got no response before the session ended",
                    pending.method
                ),
                0,
            ),
        ));
    }
    if ended_by == EndedBy::Server
        && !protocol.exit_sent
        && let Some(seq) = state.log.last_from_server().or(protocol.initialize_seq)
    {
        additions.push((
            seq,
            Finding::new(
                Severity::Warning,
                codes::LIFECYCLE_SERVER_EXITED_WITHOUT_EXIT,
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
                codes::LIFECYCLE_SHUTDOWN_NOT_SENT,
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
                codes::LIFECYCLE_EXIT_NOT_SENT,
                "the client did not send exit after shutdown; the server was ended another way"
                    .to_string(),
                0,
            ),
        ));
    }
    additions
}
