//! An RPC server that only knows prepared answers.

use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tr_crypto::encoding::from_base64;
use tr_variant::api_compat::{self, Style};
use tr_variant::{Map, Variant, json};

use crate::root;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Knows the current dialect.
    Current,
    /// Only knows the dialect of version 4.0.
    Old,
    /// Like `Current`, but wants a password. Any will do.
    Locked,
}

/// Runs until the program ends.
pub struct Server {
    pub port: u16,
    log: Arc<Mutex<String>>,
}

/// Reads the answers. Texts such as `NOW-60` become a time.
fn load_answers() -> Map {
    let text = std::fs::read(root().join("tests/assets/remote/answers.json")).expect("answers");
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |time| time.as_secs());
    let now = i64::try_from(now).expect("a time");
    fn replace(value: &mut Variant, now: i64) {
        if let Some(offset) = value.as_str().and_then(|text| text.strip_prefix("NOW")) {
            *value = (now + offset.parse::<i64>().expect("an offset")).into();
        } else if let Some(list) = value.as_list_mut() {
            list.iter_mut().for_each(|item| replace(item, now));
        } else if let Some(map) = value.as_map_mut() {
            let keys: Vec<String> = map.iter().map(|(key, _)| key.to_string()).collect();
            for key in keys {
                replace(map.get_mut(&key).expect("found"), now);
            }
        }
    }
    let mut answers = json::parse(&text).expect("JSON");
    replace(&mut answers, now);
    answers.as_map().expect("a map").clone()
}

fn answer(kind: Kind, body: &[u8]) -> (&'static str, Vec<u8>) {
    let mut request = json::parse(body).expect("JSON");
    api_compat::convert_incoming(&mut request);
    let request = request.as_map().expect("a map");
    let method = request.str("method").expect("a method");
    if kind != Kind::Old && !request.contains("id") {
        return ("204 No Content", Vec::new());
    }
    let mut answer = Map::new();
    answer.insert("jsonrpc", "2.0");
    if let Some(id) = request.get("id") {
        answer.insert("id", id.clone());
    }
    if method == "torrent_rename_path" {
        let mut data = Map::new();
        data.insert("error_string", "No such file");
        let mut error = Map::new();
        error.insert("code", 4);
        error.insert("message", "it has failed");
        error.insert("data", data);
        answer.insert("error", error);
    } else {
        answer.insert("result", load_answers().map(method).cloned().unwrap_or_default());
    }
    let mut answer = Variant::Map(answer);
    if kind == Kind::Old {
        api_compat::convert(&mut answer, Style::Tr4);
    }
    ("200 OK", json::to_compact(&answer))
}

fn serve(mut stream: TcpStream, kind: Kind, log: &Mutex<String>) -> std::io::Result<()> {
    const SESSION: &str = "X-Transmission-Session-Id";
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut first = String::new();
    reader.read_line(&mut first)?;
    let (mut length, mut login, mut session) = (0, None, None);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        let (name, value) = line.trim_end().split_once(": ").unwrap_or_default();
        match name.to_lowercase().as_str() {
            "content-length" => length = value.parse().unwrap_or(0),
            "authorization" => {
                let value = value.strip_prefix("Basic ").unwrap_or_default().as_bytes();
                login = Some(String::from_utf8_lossy(&from_base64(value)).into_owned());
            }
            "x-transmission-session-id" => session = Some(value.to_owned()),
            _ => {}
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    let mut headers = "Connection: close\r\n".to_owned();
    if kind != Kind::Old {
        headers += "X-Transmission-Rpc-Version: 6.1.0\r\n";
    }
    let (status, content) = if kind == Kind::Locked && login.is_none() {
        // Some clients only send their password after this, so it is not worth a line in the log.
        headers += "WWW-Authenticate: Basic realm=\"x\"\r\n";
        ("401 Unauthorized", b"No entry".to_vec())
    } else {
        let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = write!(log, "{} session={}", first.trim_end(), session.as_deref().unwrap_or("-"));
        if let Some(login) = login.filter(|_| kind == Kind::Locked) {
            let _ = write!(log, " login={login}");
        }
        let _ = writeln!(log, "\n{}", String::from_utf8_lossy(&body));
        if session.is_some() {
            answer(kind, &body)
        } else {
            let _ = write!(headers, "{SESSION}: abc\r\n");
            ("409 Conflict", Vec::new())
        }
    };
    if status != "204 No Content" {
        let _ = write!(headers, "Content-Length: {}\r\n", content.len());
    }
    write!(stream, "HTTP/1.1 {status}\r\n{headers}\r\n")?;
    stream.write_all(&content)
}

impl Server {
    /// # Panics
    ///
    /// If there is no free port.
    #[must_use]
    pub fn start(kind: Kind) -> Self {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("a free port");
        let port = listener.local_addr().expect("bound").port();
        let log = Arc::new(Mutex::new(String::new()));
        let shared = Arc::clone(&log);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Err(error) = serve(stream, kind, &shared) {
                    let _ = writeln!(lock(&shared), "failed: {error}");
                }
            }
        });
        Self { port, log }
    }

    /// All requests so far.
    #[must_use]
    pub fn log(&self) -> String {
        lock(&self.log).clone()
    }
}

fn lock(log: &Mutex<String>) -> MutexGuard<'_, String> {
    log.lock().unwrap_or_else(PoisonError::into_inner)
}
