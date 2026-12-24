//! The web UI of the strict client: a GraphQL API at `/api/graphql` (queries and mutations over
//! HTTP, subscriptions over WebSocket) and a single page at `/`.

use std::fs::File;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_graphql::{
    Context, Enum, Error, ID, InputObject, Object, Result, Schema, SimpleObject, Subscription,
};
use async_graphql_axum::{GraphQL, GraphQLProtocol, GraphQLWebSocket};
use axum::Router;
use axum::body::Body;
use axum::extract::{Request, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post_service};
use futures_util::{Stream, StreamExt};
use serde_json::Value;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;

use crate::finding;
use crate::framing::Limits;
use crate::jsonrpc;
use crate::monitor::{self as session, Event, Monitor};
use crate::session::{Session, SessionOptions};

const INDEX_HTML: &str = include_str!("../ui/index.html");

fn index_html() -> String {
    INDEX_HTML.replace("__LSP_TOUCHSTONE_VERSION__", env!("CARGO_PKG_VERSION"))
}

pub type ApiSchema = Schema<QueryRoot, MutationRoot, SubscriptionRoot>;

#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub enum UiMode {
    /// The strict client: the page starts servers and sends messages.
    Client,
    /// The checking proxy between an editor and a server; the page only watches.
    Proxy,
    /// The strict server driven by an editor; the page only watches.
    Server,
}

pub struct AppState {
    mode: UiMode,
    observed: Option<Arc<Monitor>>,
    lifecycle: tokio::sync::Mutex<()>,
    session: Mutex<Option<Arc<Session>>>,
    next_session_id: Mutex<u64>,
    events: broadcast::Sender<Event>,
    record: Option<Arc<Mutex<File>>>,
    working_directory: PathBuf,
    limits: Limits,
}

impl AppState {
    pub fn new(record: Option<File>) -> std::io::Result<Self> {
        let (events, _) = broadcast::channel(4096);
        Ok(AppState {
            mode: UiMode::Client,
            observed: None,
            lifecycle: tokio::sync::Mutex::new(()),
            session: Mutex::new(None),
            next_session_id: Mutex::new(1),
            events,
            record: record.map(|file| Arc::new(Mutex::new(file))),
            working_directory: std::env::current_dir()?,
            limits: Limits::default(),
        })
    }

    /// Limits the frames the servers started from the page may send.
    pub fn limited(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// The file `path` names in the working directory. The page may be reachable for others than
    /// the person who started it, so it opens nothing outside.
    fn file_in_working_directory(&self, path: &str) -> std::io::Result<PathBuf> {
        let root = self.working_directory.canonicalize()?;
        let file = root.join(path).canonicalize()?;
        if file.starts_with(&root) {
            Ok(file)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("{path} is outside the working directory"),
            ))
        }
    }

    /// A page that watches `monitor`, whose events go to `events`.
    pub fn observing(
        mode: UiMode,
        monitor: Arc<Monitor>,
        events: broadcast::Sender<Event>,
    ) -> std::io::Result<Self> {
        Ok(AppState {
            mode,
            observed: Some(monitor),
            lifecycle: tokio::sync::Mutex::new(()),
            session: Mutex::new(None),
            next_session_id: Mutex::new(1),
            events,
            record: None,
            working_directory: std::env::current_dir()?,
            limits: Limits::default(),
        })
    }

    /// Stops any running server session and records its exit.
    pub fn shutdown(&self) {
        let old = self.session.lock().unwrap().take();
        if let Some(session) = old {
            let _ = session.kill();
        }
    }

    fn current(&self) -> Option<Arc<Session>> {
        self.session.lock().unwrap().clone()
    }

    fn monitor(&self) -> Option<Arc<Monitor>> {
        match &self.observed {
            Some(monitor) => Some(Arc::clone(monitor)),
            None => self.current().map(|s| Arc::clone(s.monitor())),
        }
    }

    fn client_mode(&self) -> Result<()> {
        if self.mode == UiMode::Client {
            Ok(())
        } else {
            Err(Error::new(
                "this page watches a proxy or the strict server; it cannot start servers or send messages",
            ))
        }
    }

    fn running(&self) -> Result<Arc<Session>> {
        self.client_mode()?;
        self.current()
            .ok_or_else(|| Error::new("no language server has been started"))
    }
}

pub fn schema(state: Arc<AppState>) -> ApiSchema {
    Schema::build(QueryRoot, MutationRoot, SubscriptionRoot)
        .data(state)
        .finish()
}

pub fn schema_sdl() -> String {
    Schema::build(QueryRoot, MutationRoot, SubscriptionRoot)
        .finish()
        .sdl()
}

#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub enum Direction {
    ClientToServer,
    ServerToClient,
    ServerStderr,
}

impl From<session::Direction> for Direction {
    fn from(direction: session::Direction) -> Self {
        match direction {
            session::Direction::ClientToServer => Direction::ClientToServer,
            session::Direction::ServerToClient => Direction::ServerToClient,
            session::Direction::ServerStderr => Direction::ServerStderr,
        }
    }
}

#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub enum MessageKind {
    Request,
    Response,
    Notification,
    Invalid,
}

impl From<jsonrpc::Kind> for MessageKind {
    fn from(kind: jsonrpc::Kind) -> Self {
        match kind {
            jsonrpc::Kind::Request => MessageKind::Request,
            jsonrpc::Kind::Response => MessageKind::Response,
            jsonrpc::Kind::Notification => MessageKind::Notification,
            jsonrpc::Kind::Invalid => MessageKind::Invalid,
        }
    }
}

#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Enum, Copy, Clone, Eq, PartialEq)]
pub enum SessionState {
    Running,
    Exited,
}

#[derive(SimpleObject)]
pub struct Finding {
    severity: Severity,
    code: String,
    message: String,
    offset: u64,
}

impl From<&finding::Finding> for Finding {
    fn from(f: &finding::Finding) -> Self {
        Finding {
            severity: match f.severity {
                finding::Severity::Error => Severity::Error,
                finding::Severity::Warning => Severity::Warning,
            },
            code: f.code.to_string(),
            message: f.message.clone(),
            offset: f.offset,
        }
    }
}

#[derive(SimpleObject)]
pub struct Message {
    session_id: ID,
    seq: u64,
    direction: Direction,
    /// The byte offset of the frame in its direction's stream; none for stderr lines.
    offset: Option<u64>,
    time_ms: f64,
    kind: Option<MessageKind>,
    method: Option<String>,
    /// The JSON-RPC id as JSON text (`1`, `"a"`).
    id: Option<String>,
    /// The content of the frame as received or sent.
    body: String,
    findings: Vec<Finding>,
    /// The request this message answers.
    paired_seq: Option<u64>,
    /// Whether lsp-touchstone sent this message on its own (an answer to a server request).
    auto: bool,
}

impl From<&session::LoggedMessage> for Message {
    fn from(m: &session::LoggedMessage) -> Self {
        Message {
            session_id: ID(m.session_id.to_string()),
            seq: m.seq,
            direction: m.direction.into(),
            offset: m.offset,
            time_ms: m.time_ms,
            kind: m.kind.map(Into::into),
            method: m.method.clone(),
            id: m.id.clone(),
            body: m.body.clone(),
            findings: m.findings.iter().map(Into::into).collect(),
            paired_seq: m.paired_seq,
            auto: m.auto,
        }
    }
}

#[derive(SimpleObject)]
pub struct SessionInfo {
    id: ID,
    command: Vec<String>,
    state: SessionState,
    exit_code: Option<i32>,
    auto_respond: bool,
}

impl From<session::SessionInfo> for SessionInfo {
    fn from(info: session::SessionInfo) -> Self {
        SessionInfo {
            id: ID(info.id.to_string()),
            command: info.command,
            state: match info.state {
                session::SessionState::Running => SessionState::Running,
                session::SessionState::Exited => SessionState::Exited,
            },
            exit_code: info.exit_code,
            auto_respond: info.auto_respond,
        }
    }
}

#[derive(SimpleObject)]
pub struct Environment {
    /// What this page drives or watches.
    mode: UiMode,
    /// The version of lsp-touchstone.
    version: String,
    /// The directory lsp-touchstone runs in, as an absolute path.
    working_directory: String,
    /// The same directory as a `file://` URI.
    working_directory_uri: String,
}

#[derive(InputObject)]
pub struct StartServerInput {
    /// The program and its arguments.
    command: Vec<String>,
    /// Answer requests from the server (`workspace/configuration` and others) automatically.
    #[graphql(default = true)]
    auto_respond: bool,
}

pub struct QueryRoot;

#[Object]
impl QueryRoot {
    async fn environment(&self, ctx: &Context<'_>) -> Result<Environment> {
        let state = ctx.data::<Arc<AppState>>()?;
        let dir = &state.working_directory;
        let uri = url::Url::from_directory_path(dir)
            .map_err(|()| Error::new("the working directory is not an absolute path"))?;
        Ok(Environment {
            mode: state.mode,
            version: env!("CARGO_PKG_VERSION").to_string(),
            working_directory: dir.display().to_string(),
            working_directory_uri: uri.as_str().trim_end_matches('/').to_string(),
        })
    }

    /// The current session, if a language server has been started.
    async fn session(&self, ctx: &Context<'_>) -> Result<Option<SessionInfo>> {
        let state = ctx.data::<Arc<AppState>>()?;
        Ok(state.monitor().map(|m| m.info().into()))
    }

    /// The messages of the current session in order, after `afterSeq` and at most `limit` of them
    /// when they are given. A proxy keeps the newest messages only.
    async fn messages(
        &self,
        ctx: &Context<'_>,
        after_seq: Option<u64>,
        limit: Option<u32>,
    ) -> Result<Vec<Message>> {
        let state = ctx.data::<Arc<AppState>>()?;
        Ok(state
            .monitor()
            .map(|s| {
                s.messages_page(after_seq, limit.map(|n| n as usize))
                    .iter()
                    .map(Into::into)
                    .collect()
            })
            .unwrap_or_default())
    }
}

fn parse_params(params: Option<String>) -> Result<Option<Value>> {
    match params {
        None => Ok(None),
        Some(text) if text.trim().is_empty() => Ok(None),
        Some(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| Error::new(format!("params is not JSON: {err}"))),
    }
}

async fn run_blocking<T, F>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|err| Error::new(format!("blocking task failed: {err}")))?
}

pub struct MutationRoot;

#[Object]
impl MutationRoot {
    /// Starts a language server, stopping the current one.
    async fn start_server(
        &self,
        ctx: &Context<'_>,
        input: StartServerInput,
    ) -> Result<SessionInfo> {
        let state = ctx.data::<Arc<AppState>>()?;
        state.client_mode()?;
        let _guard = state.lifecycle.lock().await;
        let worker_state = Arc::clone(state);
        run_blocking(move || {
            let old = worker_state.session.lock().unwrap().take();
            if let Some(old) = old {
                old.kill()?;
            }
            let id = {
                let mut next = worker_state.next_session_id.lock().unwrap();
                let id = *next;
                *next += 1;
                id
            };
            let session = Session::start(
                id,
                SessionOptions {
                    command: input.command,
                    auto_respond: input.auto_respond,
                    limits: worker_state.limits,
                },
                worker_state.events.clone(),
                worker_state.record.clone(),
            )?;
            let info = session.info();
            *worker_state.session.lock().unwrap() = Some(session);
            Ok(info.into())
        })
        .await
    }

    /// Kills the language server process.
    async fn stop_server(&self, ctx: &Context<'_>) -> Result<SessionInfo> {
        let state = Arc::clone(ctx.data::<Arc<AppState>>()?);
        state.client_mode()?;
        let _guard = state.lifecycle.lock().await;
        let session = state.running()?;
        run_blocking(move || {
            session.kill()?;
            Ok(session.info().into())
        })
        .await
    }

    /// Sends a request with the next id. `params` is JSON text.
    async fn send_request(
        &self,
        ctx: &Context<'_>,
        method: String,
        params: Option<String>,
    ) -> Result<Message> {
        let session = ctx.data::<Arc<AppState>>()?.running()?;
        let params = parse_params(params)?;
        run_blocking(move || Ok((&session.send_request(&method, params)?).into())).await
    }

    /// Sends a notification. `params` is JSON text.
    async fn send_notification(
        &self,
        ctx: &Context<'_>,
        method: String,
        params: Option<String>,
    ) -> Result<Message> {
        let session = ctx.data::<Arc<AppState>>()?.running()?;
        let params = parse_params(params)?;
        run_blocking(move || Ok((&session.send_notification(&method, params)?).into())).await
    }

    /// Sends `body` as the content of one frame without changing or validating it.
    async fn send_raw(&self, ctx: &Context<'_>, body: String) -> Result<Message> {
        let session = ctx.data::<Arc<AppState>>()?.running()?;
        run_blocking(move || Ok((&session.send_raw(body)?).into())).await
    }

    /// Sends `textDocument/didOpen` with the contents of a file. `path` is relative to the
    /// working directory unless it is absolute, and names a file inside it.
    async fn open_file(
        &self,
        ctx: &Context<'_>,
        path: String,
        language_id: String,
    ) -> Result<Message> {
        let state = Arc::clone(ctx.data::<Arc<AppState>>()?);
        let session = state.running()?;
        run_blocking(move || {
            let path = state.file_in_working_directory(&path)?;
            Ok((&session.open_file(&path, &language_id)?).into())
        })
        .await
    }
}

pub struct SubscriptionRoot;

#[Subscription]
impl SubscriptionRoot {
    /// Every message of every session as it is sent or received.
    async fn messages(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = Message>> {
        let state = ctx.data::<Arc<AppState>>()?;
        Ok(BroadcastStream::new(state.events.subscribe())
            .take_while(|event| std::future::ready(event.is_ok()))
            .filter_map(|event| async move {
                match event {
                    Ok(Event::Message(m)) => Some(Message::from(m.as_ref())),
                    _ => None,
                }
            }))
    }

    /// The session's state whenever a server starts or exits.
    async fn session_changed(&self, ctx: &Context<'_>) -> Result<impl Stream<Item = SessionInfo>> {
        let state = ctx.data::<Arc<AppState>>()?;
        Ok(BroadcastStream::new(state.events.subscribe())
            .take_while(|event| std::future::ready(event.is_ok()))
            .filter_map(|event| async move {
                match event {
                    Ok(Event::Session(info)) => Some(SessionInfo::from(info)),
                    _ => None,
                }
            }))
    }
}

/// The secret that lets a page use the API. It is in the URL lsp-touchstone prints, so that other
/// processes and users of the machine cannot start programs or read files through the port.
#[derive(Clone)]
pub struct Token(Arc<str>);

impl Token {
    pub fn random() -> std::io::Result<Token> {
        let mut bytes = [0u8; 32];
        getrandom::fill(&mut bytes)?;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        Ok(Token(hex.into()))
    }

    /// Compares in a time that does not depend on where the first difference is.
    fn matches(&self, given: &str) -> bool {
        given.len() == self.0.len()
            && given
                .bytes()
                .zip(self.0.bytes())
                .fold(0, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    fn authorizes(&self, headers: &HeaderMap) -> bool {
        headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .is_some_and(|given| self.matches(given))
    }

    /// The URL of the page served on `addr`.
    pub fn url(&self, addr: SocketAddr) -> String {
        format!("http://127.0.0.1:{}/?token={}", addr.port(), self.0)
    }
}

/// Serves the page for `state` on 127.0.0.1:`port` from a thread of its own and returns its URL.
pub fn serve_in_background(state: AppState, port: u16) -> std::io::Result<String> {
    let runtime = tokio::runtime::Runtime::new()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))?;
    let addr = listener.local_addr()?;
    let token = Token::random()?;
    let url = token.url(addr);
    let schema = schema(Arc::new(state));
    std::thread::spawn(move || {
        runtime.block_on(async move {
            let _ = axum::serve(listener, router(schema, addr, token)).await;
        });
    });
    Ok(url)
}

/// The page, which holds no secret, and the API. Queries and mutations need the token in
/// `Authorization: Bearer`, subscriptions in the `token` of the `connection_init` payload.
pub fn router(schema: ApiSchema, addr: SocketAddr, token: Token) -> Router {
    let allowed = Arc::new(allowed_hosts(addr));
    let post_token = token.clone();
    let api = post_service(GraphQL::new(schema.clone()))
        .layer(middleware::from_fn(move |request: Request, next: Next| {
            let authorized = post_token.authorizes(request.headers());
            async move {
                if !authorized {
                    return (StatusCode::UNAUTHORIZED, "missing or wrong token").into_response();
                }
                next.run(request).await
            }
        }))
        .get(
            move |protocol: GraphQLProtocol, upgrade: WebSocketUpgrade| async move {
                upgrade
                    .protocols(async_graphql::http::ALL_WEBSOCKET_PROTOCOLS)
                    .on_upgrade(move |socket| {
                        GraphQLWebSocket::new(socket, schema, protocol)
                            .on_connection_init(move |payload: Value| async move {
                                if payload["token"].as_str().is_some_and(|t| token.matches(t)) {
                                    Ok(async_graphql::Data::default())
                                } else {
                                    Err(Error::new("missing or wrong token"))
                                }
                            })
                            .serve()
                    })
            },
        );
    Router::new()
        .route(
            "/",
            get(|| async {
                (
                    [(header::REFERRER_POLICY, "no-referrer")],
                    Html(index_html()),
                )
            }),
        )
        .route("/api/graphql", api)
        .layer(middleware::from_fn(move |request, next| {
            let allowed = Arc::clone(&allowed);
            async move { check_origin(&allowed, request, next).await }
        }))
}

fn allowed_hosts(addr: SocketAddr) -> Vec<String> {
    let port = addr.port();
    vec![format!("127.0.0.1:{port}"), format!("localhost:{port}")]
}

/// Accepts only requests addressed to this server from its own page, so that other web pages
/// open in the browser cannot start processes through the API.
async fn check_origin(allowed: &[String], request: Request<Body>, next: Next) -> Response {
    if !host_allowed(allowed, request.headers()) {
        return (StatusCode::FORBIDDEN, "unexpected Host or Origin").into_response();
    }
    next.run(request).await
}

fn host_allowed(allowed: &[String], headers: &HeaderMap) -> bool {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    if !allowed.iter().any(|a| a == host) {
        return false;
    }
    match headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        None => true,
        Some(origin) => allowed.iter().any(|a| origin == format!("http://{a}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn schema_sdl_is_committed() {
        let committed = std::fs::read_to_string("schema.graphql").unwrap();
        assert_eq!(
            committed,
            schema_sdl(),
            "schema.graphql is stale; run `cargo run -- client print-graphql-schema > schema.graphql`"
        );
    }

    #[test]
    fn origin_and_host_are_checked() {
        let allowed = allowed_hosts("127.0.0.1:4000".parse().unwrap());
        let headers = |host: &str, origin: Option<&str>| {
            let mut map = HeaderMap::new();
            map.insert(header::HOST, HeaderValue::from_str(host).unwrap());
            if let Some(origin) = origin {
                map.insert(header::ORIGIN, HeaderValue::from_str(origin).unwrap());
            }
            map
        };
        assert!(host_allowed(&allowed, &headers("127.0.0.1:4000", None)));
        assert!(host_allowed(
            &allowed,
            &headers("localhost:4000", Some("http://localhost:4000"))
        ));
        assert!(!host_allowed(
            &allowed,
            &headers("127.0.0.1:4000", Some("https://example.com"))
        ));
        assert!(!host_allowed(&allowed, &headers("evil.example:4000", None)));
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_start_server_leaves_only_one_live_child() {
        let state = Arc::new(AppState::new(None).unwrap());
        let api = schema(Arc::clone(&state));
        let pid_files: Vec<PathBuf> = (0..6)
            .map(|i| {
                let p = std::env::temp_dir().join(format!(
                    "lsp-touchstone-web-start-{i}-{}",
                    std::process::id()
                ));
                let _ = std::fs::remove_file(&p);
                p
            })
            .collect();

        let futures: Vec<_> = pid_files
            .iter()
            .map(|pid_file| {
                let api = api.clone();
                let query = format!(
                    r#"mutation {{
                        startServer(input: {{
                            command: ["sh", "-c", "printf '%s\\n' \"$$\" > '{}'; exec sleep 1000"],
                            autoRespond: false
                        }}) {{ id state }}
                    }}"#,
                    pid_file.display()
                );
                async move { api.execute(query).await }
            })
            .collect();

        let responses = futures_util::future::join_all(futures).await;
        for response in &responses {
            assert!(response.errors.is_empty(), "{:?}", response.errors);
        }

        let mut recorded_pids = Vec::new();
        for _ in 0..200 {
            recorded_pids.clear();
            for path in &pid_files {
                if let Ok(text) = std::fs::read_to_string(path)
                    && let Ok(pid) = text.trim().parse::<libc::pid_t>()
                {
                    recorded_pids.push(pid);
                }
            }
            if recorded_pids
                .iter()
                .any(|&pid| unsafe { libc::kill(pid, 0) } == 0)
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        for path in &pid_files {
            let _ = std::fs::remove_file(path);
        }

        let live: Vec<libc::pid_t> = recorded_pids
            .iter()
            .copied()
            .filter(|&pid| unsafe { libc::kill(pid, 0) } == 0)
            .collect();
        assert_eq!(live.len(), 1, "expected 1 live child, got {live:?}");

        state.shutdown();
        for pid in recorded_pids {
            assert_ne!(
                unsafe { libc::kill(pid, 0) },
                0,
                "pid {pid} survived shutdown"
            );
        }
    }
}
