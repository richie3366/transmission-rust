//! HTTP client for trackers, web seeds, blocklists and torrent files.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::cookie::Jar;
use reqwest::header::{ACCEPT_ENCODING, COOKIE, HeaderValue, RANGE};
use reqwest::{Certificate, Proxy, StatusCode, Url, redirect};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::{Instant, sleep, timeout_at};
use tr_base::net::AddressFamily;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

const MAX_REDIRECTS: usize = 10;
const MAX_CONNECTIONS: usize = 96;
const MAX_CONNECTIONS_PER_HOST: usize = 16;
/// How long a download waits when it has used up its share of the bandwidth.
const THROTTLE_INTERVAL: Duration = Duration::from_millis(500);

/// Limits the speed of a download.
pub trait Throttle: Send + Sync {
    /// Returns how many of `bytes` may be received now.
    fn allowed(&self, bytes: usize) -> usize;
    /// Reports received data.
    fn received(&self, bytes: usize);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    pub user_agent: String,
    /// `None` uses the proxy from the environment. An empty text means no proxy at all.
    pub proxy: Option<String>,
    /// The local addresses to use, if the user has chosen some.
    pub bind_v4: Option<Ipv4Addr>,
    pub bind_v6: Option<Ipv6Addr>,
    /// Cookies in the format of Netscape, which many tools use. Read once.
    pub cookie_file: Option<PathBuf>,
}

pub struct Request {
    pub url: String,
    /// Sent as they are, such as `name1=content1; name2=content2`.
    pub cookies: Option<String>,
    /// The part of the file to fetch. Servers that ignore this cause an error.
    pub range: Option<RangeInclusive<u64>>,
    pub timeout: Duration,
    /// Limits the request to one address family.
    pub family: Option<AddressFamily>,
    pub throttle: Option<Arc<dyn Throttle>>,
}

impl Request {
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            cookies: None,
            range: None,
            timeout: DEFAULT_TIMEOUT,
            family: None,
            throttle: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    /// The HTTP status, or zero if there was no answer.
    pub status: u16,
    /// May be incomplete if there was an error.
    pub body: Vec<u8>,
    /// The address of the server.
    pub server: Option<IpAddr>,
    pub did_connect: bool,
    pub did_time_out: bool,
}

/// `reqwest` only allows these settings for a whole client, so each combination has its own.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct Variant {
    family: Option<AddressFamily>,
    is_range: bool,
    timeout: Duration,
}

struct State {
    options: Options,
    clients: HashMap<Variant, reqwest::Client>,
    hosts: HashMap<String, Arc<Semaphore>>,
}

/// Can be cloned cheaply. All clones share their connections and cookies.
#[derive(Clone)]
pub struct Client {
    state: Arc<Mutex<State>>,
    cookies: Option<Arc<Jar>>,
    connections: Arc<Semaphore>,
}

/// Must be called before the first connection with TLS. It can be called again.
pub fn install_tls_provider() {
    // Fails if a provider was installed already, which is fine.
    #[expect(deprecated, reason = "the replacement needs a C compiler and more licences")]
    let _ = rustls::crypto::ring::default_provider().install_default();
}

impl Client {
    #[must_use]
    pub fn new(options: Options) -> Self {
        install_tls_provider();
        let cookies = options.cookie_file.as_deref().and_then(read_cookies).map(Arc::new);
        Self {
            state: Arc::new(Mutex::new(State {
                options,
                clients: HashMap::new(),
                hosts: HashMap::new(),
            })),
            cookies,
            connections: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
        }
    }

    /// Changes the settings for later requests. The cookie file is not read again.
    pub fn set_options(&self, options: Options) {
        let mut state = self.lock();
        if state.options != options {
            state.options = options;
            state.clients.clear();
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn client(&self, variant: Variant) -> reqwest::Result<reqwest::Client> {
        let mut state = self.lock();
        if let Some(client) = state.clients.get(&variant) {
            return Ok(client.clone());
        }
        let client = build(&state.options, self.cookies.clone(), variant)?;
        state.clients.insert(variant, client.clone());
        Ok(client)
    }

    /// Waits until another connection is allowed.
    async fn permits(&self, host: &str) -> Option<[OwnedSemaphorePermit; 2]> {
        let per_host = {
            let mut state = self.lock();
            // Forget hosts without a running request.
            state.hosts.retain(|_, permits| Arc::strong_count(permits) > 1);
            state
                .hosts
                .entry(host.to_owned())
                .or_insert_with(|| Arc::new(Semaphore::new(MAX_CONNECTIONS_PER_HOST)))
                .clone()
        };
        let per_host = per_host.acquire_owned().await.ok()?;
        let total = self.connections.clone().acquire_owned().await.ok()?;
        Some([per_host, total])
    }

    /// Fetches a page. Problems are logged and show in the response.
    pub async fn fetch(&self, request: Request) -> Response {
        let mut response = Response::default();
        let deadline = Instant::now() + request.timeout;
        match timeout_at(deadline, self.try_fetch(&request, &mut response)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                if let Error::Request(error) = &error {
                    response.did_connect |= !error.is_connect() && !error.is_builder();
                    response.did_time_out = error.is_timeout();
                }
                log::debug!("Couldn't fetch '{}': {}", request.url, describe(&error));
            }
            Err(_) => {
                // Connecting has its own, shorter limit.
                response.did_connect = true;
                response.did_time_out = true;
                log::debug!("Couldn't fetch '{}': timed out", request.url);
            }
        }
        response
    }

    async fn try_fetch(&self, request: &Request, response: &mut Response) -> Result<(), Error> {
        let url = Url::parse(&request.url).map_err(|_| Error::Url)?;
        let host = url.host_str().ok_or(Error::Url)?.to_owned();
        let client = self.client(Variant {
            family: request.family,
            is_range: request.range.is_some(),
            timeout: request.timeout,
        })?;
        let _permits = self.permits(&host).await;

        let mut builder = client.get(url);
        if let Some(cookies) = &request.cookies {
            builder = builder.header(COOKIE, cookies);
        }
        if let Some(range) = &request.range {
            // Compressing parts of a file would only waste time.
            builder = builder
                .header(ACCEPT_ENCODING, HeaderValue::from_static("identity"))
                .header(RANGE, format!("bytes={}-{}", range.start(), range.end()));
        }
        let mut answer = builder.send().await?;
        response.status = answer.status().as_u16();
        response.did_connect = true;
        response.server = answer.remote_addr().map(|address| address.ip());

        if request.range.is_some() && answer.status() != StatusCode::PARTIAL_CONTENT {
            log::warn!(
                "Couldn't fetch '{}': expected HTTP response code 206, got {}",
                request.url,
                response.status
            );
            return Err(Error::NoRanges);
        }
        while let Some(chunk) = answer.chunk().await? {
            if let Some(throttle) = &request.throttle {
                while throttle.allowed(chunk.len()) < chunk.len() {
                    sleep(THROTTLE_INTERVAL).await;
                }
                throttle.received(chunk.len());
            }
            response.body.extend_from_slice(&chunk);
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("invalid address")]
    Url,
    #[error("the server does not support partial downloads")]
    NoRanges,
    #[error(transparent)]
    Request(#[from] reqwest::Error),
}

/// `reqwest` leaves the actual reason to the source of the error.
fn describe(error: &Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        text = format!("{text}: {error}");
        source = error.source();
    }
    text
}

fn is_set(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

fn build(
    options: &Options,
    cookies: Option<Arc<Jar>>,
    variant: Variant,
) -> reqwest::Result<reqwest::Client> {
    // Binding to an address also limits connections to its family.
    let v4 = options.bind_v4.map(IpAddr::V4);
    let v6 = options.bind_v6.map(IpAddr::V6);
    let bind_to = match variant.family {
        Some(family @ AddressFamily::V4) => Some(v4.unwrap_or_else(|| family.any())),
        Some(family @ AddressFamily::V6) => Some(v6.unwrap_or_else(|| family.any())),
        None => v4.or(v6),
    };
    // A second is left to tell a server that is slow from one that cannot be reached.
    let second = Duration::from_secs(1);
    let connect_timeout = variant.timeout.saturating_sub(second).max(variant.timeout / 2);

    let mut builder = reqwest::Client::builder()
        .user_agent(&options.user_agent)
        .local_address(bind_to)
        .connect_timeout(connect_timeout)
        .redirect(redirect::Policy::limited(MAX_REDIRECTS))
        // Some web seeds send the whole file if the referring page is on another host.
        .referer(!variant.is_range)
        .connection_verbose(is_set("TR_CURL_VERBOSE"));
    if variant.is_range {
        builder = builder.no_gzip().no_brotli().no_deflate();
    }
    if let Some(cookies) = cookies {
        builder = builder.cookie_provider(cookies);
    }
    match options.proxy.as_deref() {
        None => {}
        Some("") => builder = builder.no_proxy(),
        Some(url) => builder = builder.proxy(Proxy::all(url)?),
    }
    if is_set("TR_CURL_SSL_NO_VERIFY") {
        builder = builder.tls_danger_accept_invalid_certs(true);
    } else if let Some(bundle) = std::env::var_os("CURL_CA_BUNDLE").filter(|path| !path.is_empty())
    {
        builder = builder.tls_certs_only(read_certificates(Path::new(&bundle))?);
    }
    builder.build()
}

fn read_certificates(path: &Path) -> reqwest::Result<Vec<Certificate>> {
    log::info!("Will verify tracker certs using envvar CURL_CA_BUNDLE: {}", path.display());
    match std::fs::read(path) {
        Ok(contents) => Certificate::from_pem_bundle(&contents),
        Err(error) => {
            log::warn!("Couldn't read '{}': {error}", path.display());
            Ok(Vec::new())
        }
    }
}

/// Reads cookies. Each line has these fields, separated by tabs: domain, whether subdomains are
/// included, path, whether HTTPS is needed, expiry, name and value.
fn read_cookies(path: &Path) -> Option<Jar> {
    let contents = std::fs::read(path).ok()?;
    let jar = Jar::default();
    for line in String::from_utf8_lossy(&contents).lines() {
        // This prefix marks cookies that scripts must not see. Other lines like it are comments.
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let fields: Vec<_> = line.split('\t').collect();
        let [domain, subdomains, path, secure, _expiry, name, value] = fields[..] else {
            continue;
        };
        if line.starts_with('#') {
            continue;
        }
        let host = domain.trim_start_matches('.');
        let is_secure = secure.eq_ignore_ascii_case("true");
        let mut cookie = format!("{name}={value}; Path={path}");
        if subdomains.eq_ignore_ascii_case("true") {
            cookie += &format!("; Domain={host}");
        }
        if is_secure {
            cookie += "; Secure";
        }
        let scheme = if is_secure { "https" } else { "http" };
        if let Ok(url) = Url::parse(&format!("{scheme}://{host}/")) {
            jar.add_cookie_str(&cookie, &url);
        }
    }
    Some(jar)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// "hello" compressed with gzip.
    const GZIP_HELLO: &[u8] = &[
        0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 7, 0, 0x86, 0xa6, 0x10,
        0x36, 5, 0, 0, 0,
    ];

    /// Serves pages for the tests and returns the address, such as `http://127.0.0.1:1234`.
    async fn server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bound");
        let address = listener.local_addr().expect("bound");
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accepted");
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    while !request.ends_with(b"\r\n\r\n") {
                        let mut buffer = [0; 1024];
                        match stream.read(&mut buffer).await {
                            Ok(len @ 1..) => request.extend(&buffer[..len]),
                            _ => return,
                        }
                    }
                    let request = String::from_utf8(request).expect("text");
                    let path = request.split(' ').nth(1).expect("a path");
                    let (status, headers, body) = answer(path, &request);
                    if path == "/slow" {
                        sleep(Duration::from_secs(60)).await;
                    }
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\
                         {headers}\r\n",
                        body.len()
                    );
                    // The client may have given up.
                    let _ = stream.write_all(head.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                });
            }
        });
        format!("http://{address}")
    }

    fn answer(path: &str, request: &str) -> (&'static str, String, Vec<u8>) {
        const OK: &str = "200 OK";
        match path {
            "/echo" => (OK, String::new(), request.to_ascii_lowercase().into_bytes()),
            "/gzip" => (OK, "Content-Encoding: gzip\r\n".to_owned(), GZIP_HELLO.to_vec()),
            "/redirect" => ("302 Found", "Location: /echo\r\n".to_owned(), Vec::new()),
            "/loop" => ("302 Found", "Location: /loop\r\n".to_owned(), Vec::new()),
            "/part" if request.to_ascii_lowercase().contains("range: bytes=2-4\r\n") => {
                ("206 Partial Content", String::new(), b"llo".to_vec())
            }
            "/large" => (OK, String::new(), vec![7; 300_000]),
            _ => ("404 Not Found", String::new(), b"nothing".to_vec()),
        }
    }

    fn client() -> Client {
        let user_agent = "Transmission/test".to_owned();
        Client::new(Options { user_agent, proxy: Some(String::new()), ..Options::default() })
    }

    fn text(response: &Response) -> String {
        String::from_utf8(response.body.clone()).expect("text")
    }

    #[tokio::test]
    async fn pages_are_fetched() {
        let server = server().await;
        let client = client();
        let response = client.fetch(Request::new(format!("{server}/echo"))).await;
        assert_eq!(response.status, 200);
        assert!(response.did_connect && !response.did_time_out);
        assert_eq!(response.server, Some(Ipv4Addr::LOCALHOST.into()));
        assert!(text(&response).contains("user-agent: transmission/test\r\n"));
        assert!(text(&response).contains("gzip"));

        let response = client.fetch(Request::new(format!("{server}/missing"))).await;
        assert_eq!((response.status, text(&response).as_str()), (404, "nothing"));
        let response = client.fetch(Request::new(format!("{server}/gzip"))).await;
        assert_eq!(text(&response), "hello");
    }

    #[tokio::test]
    async fn redirects_are_followed_up_to_a_limit() {
        let server = server().await;
        let response = client().fetch(Request::new(format!("{server}/redirect"))).await;
        assert_eq!(response.status, 200);
        assert!(text(&response).contains("referer: "));
        let response = client().fetch(Request::new(format!("{server}/loop"))).await;
        assert_eq!(response.status, 0);
        assert!(response.did_connect);
    }

    #[tokio::test]
    async fn ranges_need_support_from_the_server() {
        let server = server().await;
        let part =
            |path: &str| Request { range: Some(2..=4), ..Request::new(format!("{server}{path}")) };
        let response = client().fetch(part("/part")).await;
        assert_eq!((response.status, text(&response).as_str()), (206, "llo"));
        let response = client().fetch(part("/large")).await;
        assert_eq!((response.status, response.body.len()), (200, 0));
    }

    #[tokio::test]
    async fn failures_are_told_apart() {
        let server = server().await;
        let client = client();
        let slow = Request {
            timeout: Duration::from_millis(300),
            ..Request::new(format!("{server}/slow"))
        };
        let response = client.fetch(slow).await;
        assert!(response.did_connect && response.did_time_out);
        assert_eq!(response.status, 0);

        let unused = TcpListener::bind("127.0.0.1:0").await.expect("bound");
        let address = unused.local_addr().expect("bound");
        drop(unused);
        for url in [format!("http://{address}/"), "nonsense".to_owned(), String::new()] {
            let response = client.fetch(Request::new(url)).await;
            assert_eq!(response, Response::default());
        }
    }

    #[tokio::test]
    async fn requests_can_be_limited_to_a_family() {
        let server = server().await;
        let request = |family| Request {
            family: Some(family),
            timeout: Duration::from_secs(5),
            ..Request::new(format!("{server}/echo"))
        };
        assert_eq!(client().fetch(request(AddressFamily::V4)).await.status, 200);
        assert_eq!(client().fetch(request(AddressFamily::V6)).await.status, 0);
    }

    #[tokio::test]
    async fn cookies_come_from_the_file_or_the_request() {
        let server = server().await;
        let folder = tempfile::tempdir().expect("a folder");
        let file = folder.path().join("cookies.txt");
        let lines = "# Netscape HTTP Cookie File\n\
            127.0.0.1\tFALSE\t/\tFALSE\t0\tsession\tabc\n\
            #HttpOnly_127.0.0.1\tFALSE\t/\tFALSE\t0\thidden\tdef\n\
            other.example\tTRUE\t/\tFALSE\t0\tnot\tsent\n";
        std::fs::write(&file, lines).expect("written");
        let client = Client::new(Options { cookie_file: Some(file), ..Options::default() });
        let url = format!("{server}/echo");
        let sent = text(&client.fetch(Request::new(url.clone())).await);
        assert!(sent.contains("session=abc") && sent.contains("hidden=def"), "{sent}");
        assert!(!sent.contains("not=sent"));

        let request = Request { cookies: Some("own=1; more=2".to_owned()), ..Request::new(url) };
        assert!(text(&client.fetch(request).await).contains("cookie: own=1; more=2\r\n"));
    }

    #[tokio::test]
    async fn downloads_wait_for_bandwidth() {
        struct Budget {
            refusals: AtomicUsize,
            received: AtomicUsize,
        }
        impl Throttle for Budget {
            fn allowed(&self, bytes: usize) -> usize {
                let left = self.refusals.load(Ordering::Relaxed);
                self.refusals.store(left.saturating_sub(1), Ordering::Relaxed);
                if left == 0 { bytes } else { 0 }
            }
            fn received(&self, bytes: usize) {
                self.received.fetch_add(bytes, Ordering::Relaxed);
            }
        }
        let budget =
            Arc::new(Budget { refusals: AtomicUsize::new(1), received: AtomicUsize::new(0) });
        let server = server().await;
        let start = Instant::now();
        let request =
            Request { throttle: Some(budget.clone()), ..Request::new(format!("{server}/large")) };
        let response = client().fetch(request).await;
        assert_eq!(response.body.len(), 300_000);
        assert_eq!(budget.received.load(Ordering::Relaxed), 300_000);
        assert!(start.elapsed() >= THROTTLE_INTERVAL);
    }
}
