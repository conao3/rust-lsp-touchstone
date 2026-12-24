//! Progress tokens: where each came from and where it is in `begin`, `report`*, `end`.

use serde_json::{Value, json};

use crate::codes;
use crate::model;
use crate::progress::{self, ProgressKind, TokenState};

use super::{Check, token_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TokenOrigin {
    /// Created by `window/workDoneProgress/create`; `ready` once the client answered.
    Created { ready: bool },
    /// A `workDoneToken` of a request.
    WorkDone,
    /// A `partialResultToken` of a request.
    PartialResult,
    /// Both tokens of one request; the value tells which progress it is.
    Shared,
}

#[derive(Debug, Clone)]
pub(super) struct Token {
    state: TokenState,
    origin: TokenOrigin,
    /// The key of the request that carried the token.
    request: Option<String>,
}

fn is_work_done(value: &Value) -> bool {
    value["kind"]
        .as_str()
        .is_some_and(|kind| progress::kind_of(kind).is_some())
}

impl Check<'_> {
    /// Tracks a token from now on. A token still in use is an error: the client could not tell
    /// which operation its progress is about.
    fn add_token(&mut self, token: String, origin: TokenOrigin, request: Option<String>) {
        if self
            .protocol
            .tokens
            .get(&token)
            .is_some_and(|t| t.state != TokenState::Ended)
        {
            self.error(
                codes::PROGRESS_TOKEN_ALREADY_EXISTS,
                format!("the progress token {token} is already in use"),
            );
        }
        self.protocol.tokens.insert(
            token,
            Token {
                state: TokenState::Created,
                origin,
                request,
            },
        );
    }

    /// `window/workDoneProgress/create`, whose request has the key `request`.
    pub(super) fn create_token(&mut self, params: &Value, request: String) {
        if let Some(token) = token_key(&params["token"]) {
            self.add_token(token.clone(), TokenOrigin::Created { ready: false }, None);
            self.protocol.creating.insert(request, token);
        }
    }

    /// The client's answer to `window/workDoneProgress/create`.
    pub(super) fn token_created(&mut self, request: &str, succeeded: bool) {
        let Some(token) = self.protocol.creating.remove(request) else {
            return;
        };
        if !succeeded {
            self.protocol.tokens.remove(&token);
        } else if let Some(t) = self.protocol.tokens.get_mut(&token) {
            t.origin = TokenOrigin::Created { ready: true };
        }
    }

    /// The `workDoneToken` and `partialResultToken` of a client request.
    pub(super) fn request_tokens(&mut self, params: &Value, request: Option<&String>) {
        let work_done = token_key(&params["workDoneToken"]);
        let partial = token_key(&params["partialResultToken"]);
        if work_done.is_some() && work_done == partial {
            if let Some(token) = work_done {
                self.add_token(token, TokenOrigin::Shared, request.cloned());
            }
            return;
        }
        for (token, origin) in [
            (work_done, TokenOrigin::WorkDone),
            (partial, TokenOrigin::PartialResult),
        ] {
            if let Some(token) = token {
                self.add_token(token, origin, request.cloned());
            }
        }
    }

    /// The tokens of a request are valid until its response.
    pub(super) fn end_request_tokens(&mut self, request: &str) {
        self.protocol
            .tokens
            .retain(|_, t| t.request.as_deref() != Some(request));
    }

    pub(super) fn progress(&mut self, params: &Value) {
        let Some(token) = token_key(&params["token"]) else {
            return;
        };
        let Some(value) = params.get("value") else {
            return;
        };
        let Some(entry) = self.protocol.tokens.get(&token).cloned() else {
            self.error(
                codes::PROGRESS_UNKNOWN_TOKEN,
                format!("the progress token {token} was neither created nor given in a request still waiting for its response"),
            );
            return;
        };
        if entry.origin == TokenOrigin::PartialResult
            || entry.origin == TokenOrigin::Shared && !is_work_done(value)
        {
            self.partial_result(&entry, value);
            return;
        }
        if entry.origin == (TokenOrigin::Created { ready: false }) {
            self.warning(
                codes::PROGRESS_BEFORE_CREATE_RESPONSE,
                format!("progress on {token} is reported before the client answered window/workDoneProgress/create"),
            );
        }
        let kind = &value["kind"];
        let Some(progress_kind) = kind.as_str().and_then(progress::kind_of) else {
            self.error(
                codes::PROGRESS_UNKNOWN_KIND,
                format!("the kind {kind} is not begin, report or end"),
            );
            return;
        };
        let structure = match progress_kind {
            ProgressKind::Begin => "WorkDoneProgressBegin",
            ProgressKind::Report => "WorkDoneProgressReport",
            ProgressKind::Finish => "WorkDoneProgressEnd",
        };
        let ty = json!({"kind": "reference", "name": structure});
        self.issues(model::model().validate(&ty, value, "/params/value"));
        match progress::step(entry.state, progress_kind) {
            Some(next) => {
                if let Some(t) = self.protocol.tokens.get_mut(&token) {
                    t.state = next;
                }
            }
            None => self.error(
                codes::PROGRESS_OUT_OF_ORDER,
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

    /// Checks a partial result against the `partialResult` type of the request it belongs to.
    fn partial_result(&mut self, token: &Token, value: &Value) {
        let ty = token
            .request
            .as_ref()
            .and_then(|key| self.protocol.pending_client.get(key))
            .and_then(|pending| model::model().message(&pending.method))
            .and_then(|def| def.partial_result.as_ref());
        if let Some(ty) = ty {
            self.issues(model::model().validate(ty, value, "/params/value"));
        }
    }
}
