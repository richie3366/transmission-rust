//! A client for sessions in other programs.

use std::path::PathBuf;
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderMap};
use reqwest::redirect;
use tr_base::types::defaults::{RPC_SESSION_ID_HEADER, RPC_VERSION_HEADER};
use tr_variant::api_compat::{self, Style};
use tr_variant::{Variant, json};

const CONFLICT: u16 = 409;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    pub password: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// Such as `http://localhost:9091/transmission/rpc`.
    pub url: String,
    /// These win over a user name in the address.
    pub credentials: Option<Credentials>,
    pub user_agent: String,
    /// Connects to this file. The address is still sent to the server.
    pub unix_socket: Option<PathBuf>,
    /// Refuses certificates that this system does not trust. Most daemons have made theirs
    /// themselves, so this fails unless the user has prepared for it.
    pub checks_certificate: bool,
}

/// Why there is no answer.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("Couldn't resolve host name")]
    UnknownHost,
    #[error("Couldn't connect to server")]
    NoConnection,
    #[error("Timeout was reached")]
    TimedOut,
    #[error("{0}")]
    Other(String),
}

impl From<reqwest::Error> for Error {
    fn from(error: reqwest::Error) -> Self {
        // The actual reason is the source of the source.
        let mut reasons = Vec::new();
        let mut source = std::error::Error::source(&error);
        while let Some(error) = source {
            reasons.push(error.to_string());
            source = error.source();
        }
        let has = |text: &str| reasons.iter().any(|reason| reason.contains(text));
        if error.is_timeout() {
            Self::TimedOut
        } else if has("dns error") {
            Self::UnknownHost
        } else if error.is_connect() && !has("certificate") && !has("tls") {
            Self::NoConnection
        } else {
            Self::Other(reasons.pop().unwrap_or_else(|| error.to_string()))
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answer {
    /// The HTTP status.
    pub status: u16,
    pub body: Vec<u8>,
}

impl Answer {
    /// The content in the current dialect, or `None` if it is not JSON.
    #[must_use]
    pub fn parse(&self) -> Option<Variant> {
        let mut value = json::parse(&self.body).ok()?;
        api_compat::convert_incoming(&mut value);
        Some(value)
    }
}

/// Remembers what it has learned about the server.
pub struct Client {
    http: reqwest::Client,
    options: Options,
    session_id: Option<String>,
    /// Servers before version 4.1 only know the old dialect. We start with that, as everybody
    /// understands it.
    style: Style,
    server_version: Option<String>,
}

fn build(options: &Options) -> Result<reqwest::Client, Error> {
    tr_net::web::install_tls_provider();
    let mut builder = reqwest::Client::builder()
        .user_agent(&options.user_agent)
        .redirect(redirect::Policy::none())
        .tls_danger_accept_invalid_certs(!options.checks_certificate)
        .tls_danger_accept_invalid_hostnames(!options.checks_certificate);
    if let Some(path) = &options.unix_socket {
        #[cfg(unix)]
        {
            builder = builder.unix_socket(path.clone());
        }
        #[cfg(not(unix))]
        {
            let _ = (&mut builder, path);
            return Err(Error::Other("Unix sockets are not supported here".to_owned()));
        }
    }
    Ok(builder.build()?)
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(name)?.to_str().ok().map(str::to_owned)
}

impl Client {
    pub fn new(options: Options) -> Result<Self, Error> {
        Ok(Self {
            http: build(&options)?,
            options,
            session_id: None,
            style: Style::Tr4,
            server_version: None,
        })
    }

    /// Changes how the server is contacted.
    pub fn set_options(&mut self, options: Options) -> Result<(), Error> {
        if self.options != options {
            self.http = build(&options)?;
            self.options = options;
        }
        Ok(())
    }

    /// The version of the interface, if the server knows the current dialect.
    #[must_use]
    pub fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    /// Sends a request in the current dialect. It is converted if the server is older.
    pub async fn send(&mut self, request: &Variant, timeout: Duration) -> Result<Answer, Error> {
        let answer = self.try_send(request, timeout).await?;
        if answer.status != CONFLICT {
            return Ok(answer);
        }
        // Servers ask for a value that only they can tell, which keeps websites from sending
        // requests in our name. The answer had that value, so now it works.
        self.try_send(request, timeout).await
    }

    async fn try_send(&mut self, request: &Variant, timeout: Duration) -> Result<Answer, Error> {
        let mut request = request.clone();
        api_compat::convert(&mut request, self.style);
        let body = json::to_compact(&request);
        let url = &self.options.url;
        log::debug!("POST {url}\n{}", String::from_utf8_lossy(&body));

        let mut builder = self.http.post(url).timeout(timeout);
        builder = builder.header(CONTENT_TYPE, "application/json");
        if let Some(Credentials { username, password }) = &self.options.credentials {
            builder = builder.basic_auth(username, Some(password));
        }
        if let Some(id) = &self.session_id {
            builder = builder.header(RPC_SESSION_ID_HEADER, id);
        }
        let answer = builder.body(body).send().await?;
        let status = answer.status().as_u16();
        if let Some(id) = header(answer.headers(), RPC_SESSION_ID_HEADER) {
            self.session_id = Some(id);
        }
        if let Some(version) = header(answer.headers(), RPC_VERSION_HEADER) {
            self.style = Style::Tr5;
            self.server_version = Some(version);
        }
        let body = answer.bytes().await?.to_vec();
        log::debug!("HTTP status {status}\n{}", String::from_utf8_lossy(&body));
        Ok(Answer { status, body })
    }
}
