//! Trackers that speak HTTP (BEP 3, BEP 7, BEP 23, BEP 48).

use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::pin;

use tr_base::net::{AddressFamily, SocketAddress, parse_address};
use tr_base::strings::to_utf8;
use tr_metainfo::url::{http_status_text, percent_encode};
use tr_net::web;
use tr_variant::benc::{Error, Parser, Token};

use crate::{
    ANNOUNCE_TIMEOUT, AnnounceRequest, AnnounceResponse, Attempts, Event, SCRAPE_TIMEOUT,
    ScrapeRequest, ScrapeResponse,
};

const HTTP_OK: u16 = 200;
const MAX_DEPTH: usize = 8;

/// Settings that are the same for all announcements.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Asks for peers that accept encrypted connections.
    pub requires_encryption: bool,
    /// Our known addresses. Some trackers list both even if only one contacts them.
    pub global_v4: Option<Ipv4Addr>,
    pub global_v6: Option<Ipv6Addr>,
    /// An address that the user wants the tracker to list.
    pub announce_ip: Option<String>,
}

fn separator(url: &str) -> char {
    if url.contains('?') { '&' } else { '?' }
}

fn announce_url(request: &AnnounceRequest, options: &Options) -> String {
    let AnnounceRequest { announce_url, port, uploaded, downloaded, left, key, .. } = request;
    let mut url = format!(
        "{announce_url}{}info_hash={}&peer_id={}&port={port}&uploaded={uploaded}\
         &downloaded={downloaded}&left={left}&numwant={}&key={key:08X}&compact=1&supportcrypto=1",
        separator(announce_url),
        percent_encode(&request.info_hash),
        percent_encode(&request.peer_id),
        request.wanted_peers,
    );
    if options.requires_encryption {
        url += "&requirecrypto=1";
    }
    // Writing to a string cannot fail.
    if request.corrupt != 0 {
        let _ = write!(url, "&corrupt={}", request.corrupt);
    }
    let event = if request.is_partial_seed && request.event != Event::Stopped {
        "paused"
    } else {
        request.event.name()
    };
    if !event.is_empty() {
        let _ = write!(url, "&event={event}");
    }
    if !request.tracker_id.is_empty() {
        let _ = write!(url, "&trackerid={}", request.tracker_id);
    }
    if let Some(ip) = options.global_v4 {
        let _ = write!(url, "&ipv4={}", percent_encode(ip.to_string().as_bytes()));
    }
    if let Some(ip) = options.global_v6 {
        let _ = write!(url, "&ipv6={}", percent_encode(ip.to_string().as_bytes()));
    }
    if let Some(ip) = &options.announce_ip {
        let _ = write!(url, "&ip={ip}");
    }
    url
}

/// The address that returns the statistics.
#[must_use]
pub fn scrape_url(request: &ScrapeRequest) -> String {
    let mut url = request.scrape_url.clone();
    for info_hash in &request.info_hashes {
        url.push(separator(&url));
        url += "info_hash=";
        url += &percent_encode(info_hash);
    }
    url
}

/// Announces a torrent, over IPv4 and IPv6 at the same time.
///
/// `deliver` gets every success. If there is none, it gets one failure.
pub async fn announce(
    client: &web::Client,
    request: &AnnounceRequest,
    options: &Options,
    mut deliver: impl FnMut(AnnounceResponse),
) {
    let url = announce_url(request, options);
    let fetch = async |family| {
        let request =
            web::Request { family, timeout: ANNOUNCE_TIMEOUT, ..web::Request::new(url.as_str()) };
        announce_response(&client.fetch(request).await)
    };
    if options.announce_ip.is_some() {
        // The tracker lists this address, whichever way it is contacted.
        deliver(fetch(None).await);
        return;
    }
    let mut attempts = Attempts::new(2);
    let mut v4 = pin!(fetch(Some(AddressFamily::V4)));
    let mut v6 = pin!(fetch(Some(AddressFamily::V6)));
    let (first, second) = tokio::select! {
        response = &mut v4 => (response, v6),
        response = &mut v6 => (response, v4),
    };
    if let Some(response) = attempts.finish(first) {
        deliver(response);
    }
    if let Some(response) = attempts.finish(second.await) {
        deliver(response);
    }
}

pub async fn scrape(client: &web::Client, request: &ScrapeRequest) -> ScrapeResponse {
    let page = web::Request { timeout: SCRAPE_TIMEOUT, ..web::Request::new(scrape_url(request)) };
    let page = client.fetch(page).await;
    let mut response = ScrapeResponse::new(request);
    response.did_connect = page.did_connect;
    response.did_time_out = page.did_time_out;
    if page.status == HTTP_OK {
        parse_scrape(&page.body, &mut response);
    } else {
        response.error = status_error(page.status);
    }
    response
}

fn status_error(status: u16) -> String {
    format!("Tracker HTTP response {status} ({})", http_status_text(status))
}

fn announce_response(page: &web::Response) -> AnnounceResponse {
    let mut response = AnnounceResponse {
        did_connect: page.did_connect,
        did_time_out: page.did_time_out,
        ..AnnounceResponse::default()
    };
    if page.status == HTTP_OK {
        parse_announce(&page.body, &mut response);
    } else {
        response.error = status_error(page.status);
    }
    response
}

/// Where a value is. Lists count as an empty key.
type Path<'a> = Vec<&'a [u8]>;

enum Value<'a> {
    Int(i64),
    Bytes(&'a [u8]),
    /// A map ends, and all of its values were seen.
    MapEnd,
}

/// Calls `visit` for each value. What comes before an error is still used, since some trackers
/// send broken messages.
fn visit<'a>(data: &'a [u8], mut visit: impl FnMut(&[&'a [u8]], Value<'a>)) -> Result<(), Error> {
    let mut parser = Parser::new(data, MAX_DEPTH);
    let mut path: Path<'_> = Vec::new();
    while let Some((token, _)) = parser.next_token()? {
        match token {
            Token::MapStart | Token::ListStart => path.push(b""),
            Token::Key(key) => {
                if let Some(last) = path.last_mut() {
                    *last = key;
                }
            }
            Token::Int(value) => visit(&path, Value::Int(value)),
            Token::Bytes(value) => visit(&path, Value::Bytes(value)),
            Token::MapEnd => {
                path.pop();
                visit(&path, Value::MapEnd);
            }
            Token::ListEnd => {
                path.pop();
            }
        }
        if path.is_empty() {
            break;
        }
    }
    Ok(())
}

fn compact_peers(data: &[u8], family: AddressFamily) -> impl Iterator<Item = SocketAddress> {
    data.chunks_exact(family.compact_len()).filter_map(SocketAddress::from_compact)
}

fn parse_announce(data: &[u8], response: &mut AnnounceResponse) {
    // A peer that is described by a map.
    let mut ip: Option<IpAddr> = None;
    let mut port = 0;
    let result = visit(data, |path, value| match (path, value) {
        ([b"interval"], Value::Int(value)) => response.interval = value,
        ([b"min interval"], Value::Int(value)) => response.min_interval = value,
        ([b"complete"], Value::Int(value)) => response.seeders = Some(value),
        ([b"incomplete"], Value::Int(value)) => response.leechers = Some(value),
        ([b"downloaded"], Value::Int(value)) => response.downloads = Some(value),
        ([b"failure reason"], Value::Bytes(value)) => response.error = to_utf8(value),
        ([b"warning message"], Value::Bytes(value)) => response.warning = to_utf8(value),
        ([b"tracker id"], Value::Bytes(value)) => response.tracker_id = to_utf8(value),
        ([b"external ip"], Value::Bytes(value)) => {
            response.external_ip = match value.len() {
                4 => value.try_into().ok().map(|ip: [u8; 4]| ip.into()),
                16 => value.try_into().ok().map(|ip: [u8; 16]| ip.into()),
                _ => None,
            };
        }
        ([b"peers"], Value::Bytes(value)) => {
            response.peers.extend(compact_peers(value, AddressFamily::V4));
        }
        ([b"peers6"], Value::Bytes(value)) => {
            response.peers.extend(compact_peers(value, AddressFamily::V6));
        }
        ([b"peers", _, b"ip"], Value::Bytes(value)) => {
            ip = std::str::from_utf8(value).ok().and_then(parse_address);
        }
        ([b"peers", _, b"port"], Value::Int(value)) => port = u16::try_from(value).unwrap_or(0),
        ([b"peers", _], Value::MapEnd) => {
            let peer = ip.take().map(|ip| SocketAddress::new(ip, port));
            response.peers.extend(peer.filter(|peer| peer.port != 0));
            port = 0;
        }
        _ => {}
    });
    if let Err(error) = result {
        log::warn!("Couldn't parse announce response: {error}");
    }
}

/// Reads the statistics from the body of an answer.
pub fn parse_scrape(data: &[u8], response: &mut ScrapeResponse) {
    if data.is_empty() {
        return;
    }
    let result = visit(data, |path, value| match (path, value) {
        ([b"files", info_hash, key], Value::Int(value)) => {
            let Some(row) = response.rows.iter_mut().find(|row| row.info_hash == **info_hash)
            else {
                return;
            };
            match *key {
                b"complete" => row.seeders = Some(value),
                b"incomplete" => row.leechers = Some(value),
                b"downloaded" => row.downloads = Some(value),
                b"downloaders" => row.downloaders = Some(value),
                _ => {}
            }
        }
        ([b"flags", b"min_request_interval"], Value::Int(value)) => {
            response.min_request_interval = value;
        }
        ([b"failure reason"], Value::Bytes(value)) => response.error = to_utf8(value),
        _ => {}
    });
    if let Err(error) = result {
        log::warn!("Couldn't parse scrape response: {error}");
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn request() -> AnnounceRequest {
        AnnounceRequest {
            announce_url: "http://example.org/announce".to_owned(),
            event: Event::Started,
            info_hash: *b"\x01\x02ab~-._ /\xff:01234567",
            peer_id: *b"-TR420Z-abcdefghijkl",
            key: 0xCAFE,
            port: 51413,
            uploaded: 1,
            downloaded: 2,
            corrupt: 0,
            left: 100,
            wanted_peers: 80,
            is_partial_seed: false,
            tracker_id: String::new(),
        }
    }

    #[test]
    fn announce_urls_have_all_parameters() {
        let prefix = "http://example.org/announce?info_hash=%01%02ab~-._%20%2F%FF%3A01234567\
            &peer_id=-TR420Z-abcdefghijkl&port=51413&uploaded=1&downloaded=2&left=100&numwant=80\
            &key=0000CAFE&compact=1&supportcrypto=1";
        assert_eq!(
            announce_url(&request(), &Options::default()),
            format!("{prefix}&event=started")
        );
        let options = Options {
            requires_encryption: true,
            global_v4: Some(Ipv4Addr::new(8, 8, 8, 8)),
            global_v6: Some("2001:db8::1".parse().expect("valid")),
            announce_ip: Some("1.2.3.4".to_owned()),
        };
        let request = AnnounceRequest {
            corrupt: 7,
            is_partial_seed: true,
            tracker_id: "abc".to_owned(),
            ..request()
        };
        assert_eq!(
            announce_url(&request, &options),
            format!(
                "{prefix}&requirecrypto=1&corrupt=7&event=paused&trackerid=abc&ipv4=8.8.8.8\
                 &ipv6=2001%3Adb8%3A%3A1&ip=1.2.3.4"
            )
        );
        let stopped = AnnounceRequest { event: Event::Stopped, ..request.clone() };
        assert!(announce_url(&stopped, &options).contains("&event=stopped&"));
        let own_query = AnnounceRequest { announce_url: "http://a/?key=1".to_owned(), ..request };
        assert!(announce_url(&own_query, &options).starts_with("http://a/?key=1&info_hash="));
    }

    #[test]
    fn scrape_urls_list_all_torrents() {
        let request = ScrapeRequest {
            scrape_url: "http://example.org/scrape".to_owned(),
            info_hashes: vec![[b'a'; 20], [b'b'; 20]],
        };
        assert_eq!(
            scrape_url(&request),
            "http://example.org/scrape?info_hash=aaaaaaaaaaaaaaaaaaaa&info_hash=bbbbbbbbbbbbbbbbbbbb"
        );
    }

    fn parsed_announce(data: &[u8]) -> AnnounceResponse {
        let mut response = AnnounceResponse::default();
        parse_announce(data, &mut response);
        response
    }

    fn expected() -> AnnounceResponse {
        AnnounceResponse {
            interval: 1803,
            min_interval: 1800,
            seeders: Some(3),
            leechers: Some(0),
            downloads: Some(2),
            ..AnnounceResponse::default()
        }
    }

    const COMMON: &[u8] =
        b"d8:completei3e10:downloadedi2e10:incompletei0e8:intervali1803e12:min intervali1800e";

    #[test]
    fn announce_without_peers() {
        let data = [COMMON, b"5:peers0:11:external ip4:\x01\x02\x03\x04e"].concat();
        let expected = AnnounceResponse { external_ip: Some([1, 2, 3, 4].into()), ..expected() };
        assert_eq!(parsed_announce(&data), expected);
    }

    #[test]
    fn announce_with_compact_peers() {
        let v6 =
            [&[0x20, 1, 0xd, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1][..], &[0x1a, 0xe1]].concat();
        let data = [COMMON, b"5:peers6:\x7f\x00\x00\x01\xfc\x276:peers618:", &v6, b"e"].concat();
        let peers = ["127.0.0.1:64551", "[2001:db8::1]:6881"];
        let peers = peers.map(|text| SocketAddress::parse(text).expect("valid")).to_vec();
        assert_eq!(parsed_announce(&data), AnnounceResponse { peers, ..expected() });
    }

    #[test]
    fn announce_with_a_list_of_peers() {
        let data = [
            COMMON,
            b"5:peersld7:peer id20:-TR300Z-0123456789AB2:ip7:8.8.4.44:porti53ee",
            b"d2:ip7:invalid4:porti53eed2:ip7:8.8.4.44:porti0eeee",
        ]
        .concat();
        let peers = vec![SocketAddress::parse("8.8.4.4:53").expect("valid")];
        assert_eq!(parsed_announce(&data), AnnounceResponse { peers, ..expected() });
    }

    #[test]
    fn announce_with_an_error() {
        let data = [COMMON, b"14:failure reason6:foobar15:warning message3:hme"].concat();
        let expected = AnnounceResponse {
            error: "foobar".to_owned(),
            warning: "hme".to_owned(),
            ..expected()
        };
        assert_eq!(parsed_announce(&data), expected);
    }

    #[test]
    fn the_valid_part_of_a_broken_response_is_used() {
        assert_eq!(parsed_announce(COMMON), expected());
        assert_eq!(parsed_announce(b"<html>"), AnnounceResponse::default());
    }

    #[test]
    fn scrapes_fill_the_rows_that_were_asked_for() {
        let request = ScrapeRequest {
            scrape_url: String::new(),
            info_hashes: vec![[b'a'; 20], [b'b'; 20], [b'c'; 20]],
        };
        let mut response = ScrapeResponse::new(&request);
        let file = |name: u8, numbers: &str| {
            format!("20:{}{numbers}", char::from(name).to_string().repeat(20))
        };
        let data = format!(
            "d5:filesd{}{}{}e5:flagsd20:min_request_intervali900eee",
            file(b'a', "d8:completei1e10:incompletei2e10:downloadedi3ee"),
            file(b'c', "d8:completei7e10:incompletei8e10:downloadedi9e11:downloadersi5ee"),
            file(b'd', "d8:completei4e10:incompletei4e10:downloadedi4ee"),
        );
        parse_scrape(data.as_bytes(), &mut response);
        let numbers: Vec<_> = response
            .rows
            .iter()
            .map(|row| (row.seeders, row.leechers, row.downloads, row.downloaders))
            .collect();
        assert_eq!(
            numbers,
            [
                (Some(1), Some(2), Some(3), None),
                (None, None, None, None),
                (Some(7), Some(8), Some(9), Some(5)),
            ]
        );
        assert_eq!(response.min_request_interval, 900);
    }

    /// Answers every request with `body` until the test ends.
    async fn tracker(status: &'static str, body: &'static [u8]) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bound");
        let address = listener.local_addr().expect("bound");
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.expect("accepted");
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut buffer = [0; 1024];
                    let len = stream.read(&mut buffer).await.expect("read");
                    assert_ne!(len, 0);
                    request.extend(&buffer[..len]);
                }
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(&[head.as_bytes(), body].concat()).await.expect("written");
            }
        });
        format!("http://{address}/announce")
    }

    async fn announce_to(url: String) -> Vec<AnnounceResponse> {
        let client = web::Client::new(web::Options {
            proxy: Some(String::new()),
            ..web::Options::default()
        });
        let request = AnnounceRequest { announce_url: url, ..request() };
        let mut responses = Vec::new();
        announce(&client, &request, &Options::default(), |response| responses.push(response)).await;
        responses
    }

    #[tokio::test]
    async fn announcing_works_with_one_family() {
        let url = tracker("200 OK", b"d8:intervali1803e5:peers0:e").await;
        let responses = announce_to(url).await;
        let expected =
            AnnounceResponse { did_connect: true, interval: 1803, ..AnnounceResponse::default() };
        assert_eq!(responses, [expected]);
    }

    #[tokio::test]
    async fn the_best_failure_is_reported() {
        let responses = announce_to(tracker("404 Not Found", b"").await).await;
        assert_eq!(responses.len(), 1);
        assert_eq!(responses[0].error, "Tracker HTTP response 404 (Not Found)");
    }
}
