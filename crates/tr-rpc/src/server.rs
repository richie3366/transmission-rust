//! The HTTP server for remote control, which also serves the web interface.

use std::convert::Infallible;
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use flate2::Compression;
use flate2::write::GzEncoder;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    ACCEPT_ENCODING, ALLOW, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, HOST, HeaderName,
    HeaderValue, LOCATION, SERVER, WWW_AUTHENTICATE,
};
use hyper::http::request::Parts;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpListener;
use tokio::sync::{oneshot, watch};
use tr_base::net::{AddressExt, SocketAddress, parse_address};
use tr_base::strings::strip;
use tr_base::types::defaults::{
    RPC_RELATIVE_PATH, RPC_SESSION_ID_HEADER, RPC_VERSION_HEADER, WEB_RELATIVE_PATH,
};
use tr_base::wildmat::wildmat;
use tr_core::handle::SessionHandle;
use tr_core::settings::{RpcSettings, UNIX_SOCKET_PREFIX};
use tr_crypto::encoding::from_base64;
use tr_crypto::password;
use tr_fs::platform::Platform;
use tr_variant::{Variant, json};

use crate::{Hook, VERSION, execute_text, session_id};

const NAME: &str = "Transmission";
const MAX_BODY_LEN: usize = 256 * 1024 * 1024;
/// How much of a request that is refused is still read, and for how long.
const MAX_UNUSED_LEN: usize = 1024 * 1024;
const UNUSED_TIMEOUT: Duration = Duration::from_secs(2);
const LISTEN_BACKLOG: i32 = 128;
/// A client that connects must send its request in this time.
const HEADER_TIMEOUT: Duration = Duration::from_secs(50);

/// The port may be in use for a while after a restart.
const MAX_ATTEMPTS: u32 = 10;
const RETRY_STEP: Duration = Duration::from_secs(5);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(60);

type Body = Full<Bytes>;

struct Shared {
    session: SessionHandle,
    hook: Hook,
    web_folder: Option<PathBuf>,
    /// Logins in a row that have failed.
    failed_logins: AtomicUsize,
}

/// Serves requests until it is dropped.
pub struct RpcServer {
    shared: Arc<Shared>,
    /// The task ends when this is dropped.
    running: Option<watch::Sender<()>>,
}

impl RpcServer {
    /// Starts the server as the settings of the session say.
    #[must_use]
    pub fn start(session: &SessionHandle, hook: Hook) -> Self {
        let web_folder = Platform::default().web_dir(None);
        if let Some(folder) = &web_folder {
            log::info!("Serving RPC and Web requests from '{}'", folder.display());
        }
        let failed_logins = AtomicUsize::new(0);
        let shared = Shared { session: session.clone(), hook, web_folder, failed_logins };
        let mut server = Self { shared: Arc::new(shared), running: None };
        server.restart();
        server
    }

    /// Applies changed settings.
    pub fn restart(&mut self) {
        self.running = None;
        let (sender, receiver) = watch::channel(());
        let shared = Arc::clone(&self.shared);
        self.shared.session.run(move |session| {
            let settings = session.settings().rpc;
            if settings.is_enabled {
                tokio::spawn(serve(shared, settings, receiver));
            }
        });
        self.running = Some(sender);
    }
}

impl Drop for RpcServer {
    fn drop(&mut self) {
        session_id::forget();
    }
}

enum Listener {
    Tcp(TcpListener),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, PathBuf),
}

impl Drop for Listener {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Self::Unix(_, path) = self {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn bind_address(settings: &RpcSettings) -> SocketAddress {
    let address = parse_address(&settings.bind_address).unwrap_or_else(|| {
        log::warn!(
            "The 'rpc_bind_address' setting is '{}' but must be an IPv4 or IPv6 address or a Unix \
             socket path. Using default value '0.0.0.0'",
            settings.bind_address
        );
        std::net::Ipv4Addr::UNSPECIFIED.into()
    });
    SocketAddress::new(address, settings.port)
}

fn listen(settings: &RpcSettings) -> io::Result<Listener> {
    if let Some(path) = settings.bind_address.strip_prefix(UNIX_SOCKET_PREFIX) {
        return listen_on_path(Path::new(path), settings.socket_mode.0);
    }
    let address = std::net::SocketAddr::from(bind_address(settings));
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        // `::` stands for all addresses, including those of IPv4.
        socket.set_only_v6(false)?;
    }
    socket.set_keepalive(true)?;
    socket.bind(&address.into())?;
    socket.listen(LISTEN_BACKLOG)?;
    TcpListener::from_std(socket.into()).map(Listener::Tcp)
}

#[cfg(unix)]
fn listen_on_path(path: &Path, mode: u32) -> io::Result<Listener> {
    use std::os::unix::fs::PermissionsExt;
    // A program that has crashed leaves its socket behind.
    let _ = std::fs::remove_file(path);
    let listener = tokio::net::UnixListener::bind(path)?;
    let permissions = std::fs::Permissions::from_mode(mode);
    if let Err(error) = std::fs::set_permissions(path, permissions) {
        log::warn!("Couldn't set RPC socket mode to {mode:#o}: {error}");
    }
    Ok(Listener::Unix(listener, path.to_owned()))
}

#[cfg(not(unix))]
fn listen_on_path(_path: &Path, _mode: u32) -> io::Result<Listener> {
    log::error!(
        "Unix sockets are unsupported on Windows. Please change 'rpc_bind_address' in your \
         settings."
    );
    Err(io::ErrorKind::Unsupported.into())
}

async fn serve(shared: Arc<Shared>, settings: RpcSettings, mut running: watch::Receiver<()>) {
    let name = if settings.bind_address.starts_with(UNIX_SOCKET_PREFIX) {
        settings.bind_address.clone()
    } else {
        bind_address(&settings).to_string()
    };
    if settings.whitelist_enabled {
        log::info!("Whitelist enabled");
    }
    if settings.authentication_required {
        log::info!("Password required");
    } else if !settings.whitelist_enabled {
        log::warn!(
            "The RPC server has no password and its IP whitelist is disabled. Anyone who can reach \
             it has full control. Consider enabling 'rpc_whitelist_enabled' or setting \
             'rpc_authentication_required' and 'rpc_password'."
        );
    }

    // This fails as soon as the sender is dropped.
    let stopped = async { while running.changed().await.is_ok() {} };
    let work = async {
        let mut attempt = 0;
        let listener = loop {
            match listen(&settings) {
                Ok(listener) => break listener,
                Err(error) if attempt < MAX_ATTEMPTS => {
                    attempt += 1;
                    let delay = (RETRY_STEP * attempt).min(MAX_RETRY_DELAY);
                    log::debug!("Couldn't bind to {name}: {error}. Trying again in {delay:?}");
                    tokio::time::sleep(delay).await;
                }
                Err(error) => {
                    log::error!("Couldn't bind to {name}, giving up: {error}");
                    return;
                }
            }
        };
        log::info!("Listening for RPC and Web requests on '{name}'");
        accept(&listener, &shared).await;
    };
    tokio::select! {
        () = stopped => log::info!("Stopped listening for RPC and Web requests on '{name}'"),
        () = work => {}
    }
}

async fn accept(listener: &Listener, shared: &Arc<Shared>) {
    loop {
        let result = match listener {
            Listener::Tcp(listener) => listener.accept().await.map(|(stream, from)| {
                serve_connection(stream, Some(from.ip()), Arc::clone(shared));
            }),
            #[cfg(unix)]
            Listener::Unix(listener, _) => listener.accept().await.map(|(stream, _)| {
                serve_connection(stream, None, Arc::clone(shared));
            }),
        };
        if let Err(error) = result {
            log::debug!("Couldn't accept an RPC connection: {error}");
            // There may be too many open files. Trying again at once would keep us busy.
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

fn serve_connection(
    stream: impl AsyncRead + AsyncWrite + Send + Unpin + 'static,
    from: Option<IpAddr>,
    shared: Arc<Shared>,
) {
    let service = service_fn(move |request| {
        let shared = Arc::clone(&shared);
        async move { Ok::<_, Infallible>(respond(&shared, from, request).await) }
    });
    tokio::spawn(async move {
        let connection = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(TokioIo::new(stream), service);
        if let Err(error) = connection.await {
            log::trace!("An RPC connection failed: {error}");
        }
    });
}

// --- Responses

/// A page that states the HTTP status, followed by `text`.
fn page(status: StatusCode, text: &str) -> Response<Body> {
    let reason = status.canonical_reason().unwrap_or("Unknown Error");
    let mut response =
        Response::new(Body::from(format!("<h1>{}: {reason}</h1>{text}", status.as_u16())));
    *response.status_mut() = status;
    let kind = HeaderValue::from_static("text/html; charset=UTF-8");
    response.headers_mut().insert(CONTENT_TYPE, kind);
    response
}

fn is_gzip_accepted(headers: &HeaderMap) -> bool {
    let encodings = headers.get(ACCEPT_ENCODING).and_then(|value| value.to_str().ok());
    encodings.is_some_and(|encodings| encodings.contains("gzip"))
}

fn compress(content: &[u8]) -> io::Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(content)?;
    encoder.finish()
}

/// A successful response, which is compressed if that helps.
fn content(request: &HeaderMap, kind: &'static str, content: Vec<u8>) -> Response<Body> {
    let compressed = is_gzip_accepted(request).then(|| compress(&content).ok()).flatten();
    let compressed = compressed.filter(|compressed| compressed.len() < content.len());
    let is_compressed = compressed.is_some();
    let mut response = Response::new(Body::from(compressed.unwrap_or(content)));
    response.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(kind));
    if is_compressed {
        response.headers_mut().insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    response
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

// --- Access

fn is_in_list(text: &str, list: &str) -> bool {
    let mut patterns = list.split([',', ';']).map(strip).filter(|pattern| !pattern.is_empty());
    patterns.any(|pattern| wildmat(text, pattern))
}

fn is_address_allowed(settings: &RpcSettings, from: Option<IpAddr>) -> bool {
    // Those who use a Unix socket have no address.
    let Some(from) = from.filter(|_| settings.whitelist_enabled) else {
        return true;
    };
    let from = from.to_ipv4_mapped_or_self();
    is_in_list(&from.to_string(), &settings.whitelist)
}

/// Protects from web pages whose host name leads to us (DNS rebinding).
fn is_host_allowed(settings: &RpcSettings, headers: &HeaderMap) -> bool {
    if settings.authentication_required || !settings.host_whitelist_enabled {
        return true;
    }
    let Some(host) = headers.get(HOST).and_then(|host| host.to_str().ok()) else {
        return false;
    };
    let name = host.split(':').next().unwrap_or_default();
    SocketAddress::parse(host).is_some()
        || matches!(name, "localhost" | "localhost.")
        || is_in_list(name, &settings.host_whitelist)
}

fn is_authorized(settings: &RpcSettings, headers: &HeaderMap) -> bool {
    if !settings.authentication_required {
        return true;
    }
    let header = headers.get(AUTHORIZATION).and_then(|header| header.to_str().ok());
    let Some(encoded) = header.and_then(|header| header.strip_prefix("Basic ")) else {
        return false;
    };
    let decoded = String::from_utf8(from_base64(encoded.as_bytes())).unwrap_or_default();
    let (username, password) = decoded.split_once(':').unwrap_or((&decoded, ""));
    username == settings.username && password::matches(&settings.password, password)
}

/// Decides about a request in the same order as the C++ version, because clients depend on it.
async fn respond(
    shared: &Shared,
    from: Option<IpAddr>,
    request: Request<Incoming>,
) -> Response<Body> {
    let settings = shared.session.request(|session| session.settings().rpc).await;
    let (head, body) = request.into_parts();
    let mut body = Some(body);
    let mut response = match settings {
        Ok(settings) => route(shared, &settings, from, &head, &mut body).await,
        Err(_) => page(StatusCode::SERVICE_UNAVAILABLE, ""),
    };
    if let Some(body) = body {
        // Closing a connection with unread data can destroy the response before it is seen.
        let rest = Limited::new(body, MAX_UNUSED_LEN).collect();
        let _ = tokio::time::timeout(UNUSED_TIMEOUT, rest).await;
    }
    let headers = response.headers_mut();
    headers.insert(SERVER, HeaderValue::from_static(NAME));
    // Other web pages must not show ours in a frame and catch clicks (clickjacking).
    headers
        .insert(HeaderName::from_static("x-frame-options"), HeaderValue::from_static("SAMEORIGIN"));
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static("frame-ancestors 'self'"),
    );
    response
}

async fn route(
    shared: &Shared,
    settings: &RpcSettings,
    from: Option<IpAddr>,
    request: &Parts,
    body: &mut Option<Incoming>,
) -> Response<Body> {
    let sender = from.map_or_else(|| "a local program".to_owned(), |from| from.to_string());
    if !matches!(request.method, Method::GET | Method::POST | Method::OPTIONS) {
        return page(StatusCode::NOT_IMPLEMENTED, "");
    }
    let is_guarded = settings.anti_brute_force_enabled;
    if is_guarded
        && shared.failed_logins.load(Ordering::Relaxed) >= settings.anti_brute_force_threshold
    {
        log::warn!("Rejected request from {sender} (brute force protection active)");
        return page(StatusCode::FORBIDDEN, "");
    }
    if !is_address_allowed(settings, from) {
        log::warn!("Rejected request from {sender} (IP not whitelisted)");
        return page(StatusCode::FORBIDDEN, "");
    }
    if request.method == Method::OPTIONS {
        return page(StatusCode::OK, "");
    }
    if !is_authorized(settings, &request.headers) {
        log::warn!("Rejected request from {sender} (failed authentication)");
        if is_guarded {
            shared.failed_logins.fetch_add(1, Ordering::Relaxed);
        }
        let mut response = page(StatusCode::UNAUTHORIZED, "");
        let realm = HeaderValue::from_static("Basic realm=\"Transmission\"");
        response.headers_mut().insert(WWW_AUTHENTICATE, realm);
        return response;
    }
    shared.failed_logins.store(0, Ordering::Relaxed);

    let path = request.uri.path_and_query().map_or("/", |path| path.as_str()).to_owned();
    let below = path.strip_prefix(settings.url.as_str());
    match below {
        None | Some("web") => {
            let mut response = page(StatusCode::MOVED_PERMANENTLY, "");
            let target = format!("{}{WEB_RELATIVE_PATH}", settings.url);
            if let Ok(target) = HeaderValue::from_str(&target) {
                response.headers_mut().insert(LOCATION, target);
            }
            response
        }
        Some(below) if below.starts_with(WEB_RELATIVE_PATH) => {
            serve_file(shared, request, &below[WEB_RELATIVE_PATH.len()..], &sender)
        }
        Some(_) if !is_host_allowed(settings, &request.headers) => {
            log::warn!("Rejected request from {sender} (Host not whitelisted)");
            page(StatusCode::MISDIRECTED_REQUEST, HOST_HELP)
        }
        Some(below) if below.trim_end_matches('/') == RPC_RELATIVE_PATH => {
            serve_rpc(shared, request, body).await
        }
        Some(_) => {
            log::warn!("Unknown URI from {sender}: '{path}'");
            page(StatusCode::NOT_FOUND, &escape(&path))
        }
    }
}

const HOST_HELP: &str = "<p>Transmission received your request, but the hostname was \
    unrecognized.</p><p>To fix this, choose one of the following options:<ul><li>Enable password \
    authentication, then any hostname is allowed.</li><li>Add the hostname you want to use to the \
    whitelist in settings.</li></ul></p><p>If you're editing settings.json, see the \
    'rpc_host_whitelist' and 'rpc_host_whitelist_enabled' entries.</p><p>This requirement has been \
    added to help prevent <a href=\"https://en.wikipedia.org/wiki/DNS_rebinding\">DNS \
    Rebinding</a> attacks.</p>";

const NO_WEB_FOLDER: &str = "<p>Couldn't find Transmission's web interface files!</p><p>Users: to \
    tell Transmission where to look, set the TRANSMISSION_WEB_HOME environment variable to the \
    folder where the web interface's index.html is located.</p>";

// --- Web interface

fn mime_type(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, extension)| extension) {
        Some("css") => "text/css",
        Some("gif") => "image/gif",
        Some("html") => "text/html",
        Some("ico") => "image/vnd.microsoft.icon",
        Some("js") => "application/javascript",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        _ => "application/octet-stream",
    }
}

fn serve_file(shared: &Shared, request: &Parts, path: &str, sender: &str) -> Response<Body> {
    let Some(folder) = &shared.web_folder else {
        return page(StatusCode::NOT_FOUND, NO_WEB_FOLDER);
    };
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let path = if path.is_empty() { "index.html" } else { path };
    // On Windows, a drive letter or a backslash would lead to other places as well.
    if path.contains("..") || path.contains(['\\', ':']) || path.starts_with('/') {
        log::warn!("Rejected request from {sender} (possible directory traversal attack)");
        return page(StatusCode::NOT_FOUND, "");
    }
    if request.method != Method::GET {
        let mut response = page(StatusCode::METHOD_NOT_ALLOWED, "");
        response.headers_mut().insert(ALLOW, HeaderValue::from_static("GET"));
        return response;
    }
    match std::fs::read(folder.join(path)) {
        Ok(data) => content(&request.headers, mime_type(path), data),
        Err(error) => page(StatusCode::NOT_FOUND, &escape(&format!("{path} ({error})"))),
    }
}

// --- RPC

async fn serve_rpc(
    shared: &Shared,
    request: &Parts,
    body: &mut Option<Incoming>,
) -> Response<Body> {
    let id = session_id::current();
    let sent = request.headers.get(RPC_SESSION_ID_HEADER);
    if sent.is_none_or(|sent| sent.as_bytes() != id.as_bytes()) {
        let text = format!(
            "<p>Your request had an invalid session_id header.</p><p>To fix this, follow these \
             steps:<ol><li> When reading a response, get its {RPC_SESSION_ID_HEADER} header and \
             remember it<li> Add the updated header to your outgoing requests<li> When you get \
             this 409 error message, resend your request with the updated header</ol></p><p>This \
             requirement has been added to help prevent <a \
             href=\"https://en.wikipedia.org/wiki/Cross-site_request_forgery\">CSRF</a> \
             attacks.</p><p><code>{RPC_SESSION_ID_HEADER}: {id}</code></p>"
        );
        let mut response = page(StatusCode::CONFLICT, &text);
        for (name, value) in [(RPC_SESSION_ID_HEADER, id.as_str()), (RPC_VERSION_HEADER, VERSION)] {
            if let (Ok(name), Ok(value)) =
                (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(value))
            {
                response.headers_mut().insert(name, value);
            }
        }
        return response;
    }
    if request.method != Method::POST {
        return page(StatusCode::METHOD_NOT_ALLOWED, "");
    }
    let Some(body) = body.take() else {
        return page(StatusCode::BAD_REQUEST, "");
    };
    let Ok(body) = Limited::new(body, MAX_BODY_LEN).collect().await else {
        return page(StatusCode::PAYLOAD_TOO_LARGE, "");
    };
    let body = body.to_bytes();
    let (sender, receiver) = oneshot::channel::<Option<Variant>>();
    let hook = shared.hook.clone();
    shared.session.run(move |session| {
        let respond = Box::new(|response| {
            // The client may be gone already.
            let _ = sender.send(response);
        });
        execute_text(session, &hook, &body, respond);
    });
    match receiver.await {
        Ok(Some(response)) => {
            let text = json::to_compact(&response);
            content(&request.headers, "application/json; charset=UTF-8", text)
        }
        Ok(None) => {
            let mut response = Response::new(Body::default());
            *response.status_mut() = StatusCode::NO_CONTENT;
            response
        }
        Err(_) => page(StatusCode::SERVICE_UNAVAILABLE, ""),
    }
}

trait MappedAddress {
    fn to_ipv4_mapped_or_self(self) -> IpAddr;
}

impl MappedAddress for IpAddr {
    /// IPv4 clients of an IPv6 socket look like `::ffff:1.2.3.4`.
    fn to_ipv4_mapped_or_self(self) -> IpAddr {
        if self.is_ipv6_ipv4_mapped() { self.to_canonical() } else { self }
    }
}
