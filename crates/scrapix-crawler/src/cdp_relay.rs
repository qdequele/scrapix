//! The CDP renderer's connection to its browser goes through this relay,
//! which holds back messages that are too large.
//!
//! A page decides how large some of them are: what a script returns, throws
//! or logs, the body of a request, a WebSocket message. chromiumoxide reads
//! each message whole, without a limit, in the process every project shares,
//! and what it makes of one can take a hundred times its size: an object of
//! one small field costs a kilobyte. So a message is measured here, for its
//! size and for what parsing it would take, before any of it is passed on.
//!
//! An answer that is held back is replaced by an error, so the command that
//! asked for it fails; an event is dropped. Either way only the render it
//! belongs to is concerned. Events nobody acts on are dropped whatever their
//! size, and the long ones lose what is not needed of them: chromiumoxide
//! keeps some for as long as the page or its frames live.

use std::io;
use std::net::Ipv4Addr;

use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, warn};

use crate::renderer_cdp::AbortOnDrop;

/// Largest answer that is a screenshot, in base64.
const MAX_SCREENSHOT_MESSAGE: u64 = 96 * 1024 * 1024;

/// Most memory parsing one message may take, as [`Cost`] estimates it.
const MAX_PARSED: u64 = 128 * 1024 * 1024;

/// Deepest nesting serde_json reads.
const MAX_DEPTH: u32 = 127;

/// An event longer than this is trimmed (see [`trim`]).
const LONG_EVENT: usize = 64 * 1024;

/// Longest a string of a trimmed event is.
const MAX_EVENT_STRING: usize = 8 * 1024;

/// Longest a trimmed event may still be.
const MAX_TRIMMED_EVENT: usize = 1024 * 1024;

/// The events that this crate listens to, or that chromiumoxide needs to
/// follow a page. `Network.requestWillBeSent` is not one: chromiumoxide would
/// only keep the last response of every frame for it.
const EVENTS: &[&str] = &[
    "Fetch.requestPaused",
    "Network.responseReceived",
    "Page.frameAttached",
    "Page.frameDetached",
    "Page.frameNavigated",
    "Page.frameStartedLoading",
    "Page.lifecycleEvent",
    "Page.navigatedWithinDocument",
    "Runtime.executionContextCreated",
    "Runtime.executionContextDestroyed",
    "Runtime.executionContextsCleared",
    "Target.attachedToTarget",
    "Target.detachedFromTarget",
    "Target.targetCreated",
    "Target.targetDestroyed",
];

/// How much of a message is read to tell what it is.
const START: u64 = 64;

/// What a command gets instead of an answer that is too large.
pub(crate) const ANSWER_TOO_LARGE: &str = "the browser's answer is too large";

/// A relay to one browser, for one connection. It ends when either side does,
/// or when dropped.
pub(crate) struct Relay {
    url: String,
    _task: AbortOnDrop,
}

impl Relay {
    /// Connect to the browser at `browser` (`ws://host:port/path`). Messages
    /// from it of more than `max_message` bytes are held back.
    pub(crate) async fn start(browser: &str, max_message: u64) -> io::Result<Self> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "not a ws:// URL");
        let mut url = url::Url::parse(browser).map_err(|_| invalid())?;
        let (host, port) = match (url.scheme(), url.host_str(), url.port()) {
            ("ws", Some(host), Some(port)) => (host.to_string(), port),
            _ => return Err(invalid()),
        };
        let upstream = TcpStream::connect((host, port)).await?;
        upstream.set_nodelay(true)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let port = listener.local_addr()?.port();
        url.set_ip_host(Ipv4Addr::LOCALHOST.into())
            .and_then(|()| url.set_port(Some(port)))
            .map_err(|()| invalid())?;
        let task = tokio::spawn(async move {
            if let Err(e) = relay(listener, upstream, max_message).await {
                debug!(error = %e, "Browser relay ended");
            }
        });
        Ok(Self {
            url: url.into(),
            _task: task.into(),
        })
    }

    /// Where to connect instead of the browser's own address.
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
}

async fn relay(listener: TcpListener, mut upstream: TcpStream, max: u64) -> io::Result<()> {
    let (mut client, _) = listener.accept().await?;
    drop(listener);
    client.set_nodelay(true)?;
    let (mut from_client, mut to_client) = client.split();
    let (from_browser, mut to_browser) = upstream.split();
    let from_browser = BufReader::with_capacity(64 * 1024, from_browser);
    tokio::select! {
        sent = tokio::io::copy(&mut from_client, &mut to_browser) => sent.map(|_| ()),
        read = forward(from_browser, &mut to_client, max) => read,
    }
}

/// Pass on what the browser says, less the messages over the limits: an HTTP
/// answer, then WebSocket frames. Chrome sends each message in one frame.
async fn forward(
    mut from: impl AsyncBufRead + Unpin,
    to: &mut (impl AsyncWrite + Unpin),
    max: u64,
) -> io::Result<()> {
    let mut line = Vec::new();
    while line != b"\r\n" {
        line.clear();
        if (&mut from).take(8192).read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        to.write_all(&line).await?;
    }
    loop {
        // The header of a frame and the start of its payload.
        let mut frame = Vec::with_capacity(10 + START as usize);
        read(&mut from, 2, &mut frame).await?;
        let length = match frame[1] {
            126 => {
                read(&mut from, 2, &mut frame).await?;
                u64::from(u16::from_be_bytes([frame[2], frame[3]]))
            }
            127 => {
                read(&mut from, 8, &mut frame).await?;
                frame[2..].iter().fold(0, |n, b| (n << 8) | u64::from(*b))
            }
            length if length < 126 => u64::from(length),
            // Only clients mask what they send.
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        let header = frame.len();
        let start = length.min(START);
        read(&mut from, start, &mut frame).await?;
        let mut rest = (&mut from).take(length - start);

        let kind = Kind::of(&frame[header..]);
        if matches!(kind, Kind::Unused) {
            tokio::io::copy_buf(&mut rest, &mut tokio::io::sink()).await?;
        } else if matches!(kind, Kind::Screenshot) && length <= max.max(MAX_SCREENSHOT_MESSAGE) {
            // One string, passed on as it comes.
            to.write_all(&frame).await?;
            tokio::io::copy_buf(&mut rest, to).await?;
        } else {
            let mut cost = Cost::default();
            let mut fits = length <= max;
            if fits {
                cost.add(&frame[header..]);
                frame.reserve_exact(rest.limit() as usize);
            }
            while fits && rest.limit() > 0 {
                let read = rest.fill_buf().await?;
                if read.is_empty() {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                cost.add(read);
                fits = cost.fits();
                frame.extend_from_slice(read);
                let count = read.len();
                rest.consume(count);
            }
            if fits && matches!(kind, Kind::Event) && frame.len() - header > LONG_EVENT {
                match trim(&frame[header..]) {
                    Some(event) => frame = text_frame(&event),
                    None => fits = false,
                }
            }
            if fits {
                to.write_all(&frame).await?;
            } else {
                drop(frame);
                tokio::io::copy_buf(&mut rest, &mut tokio::io::sink()).await?;
                warn!(bytes = length, max, "Browser message too large; held back");
                if let Kind::Answer(id) = kind {
                    let error = format!(
                        r#"{{"id":{id},"error":{{"code":-32000,"message":"{ANSWER_TOO_LARGE}"}}}}"#
                    );
                    to.write_all(&text_frame(error.as_bytes())).await?;
                }
            }
        }
        if rest.limit() > 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// Append exactly `count` bytes.
async fn read(
    from: &mut (impl AsyncBufRead + Unpin),
    count: u64,
    to: &mut Vec<u8>,
) -> io::Result<()> {
    if from.take(count).read_to_end(to).await? as u64 != count {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// What a message is, from how it starts: Chrome writes
/// `{"id":7,"result":{...}}` and `{"method":"Page.frameNavigated",...}`.
enum Kind {
    /// The answer to the command of this id.
    Answer(u64),
    /// Only a screenshot's result is `{"data":"..."}`. What a script returns
    /// is inside a `{"result":{...}}`, so a page cannot pass for one.
    Screenshot,
    Event,
    /// An event nobody acts on.
    Unused,
    Unknown,
}

impl Kind {
    fn of(start: &[u8]) -> Self {
        let start = String::from_utf8_lossy(start);
        if let Some(event) = start.strip_prefix(r#"{"method":""#) {
            let known = event
                .split_once('"')
                .is_some_and(|(name, _)| EVENTS.contains(&name));
            return if known { Self::Event } else { Self::Unused };
        }
        let answer = start.strip_prefix(r#"{"id":"#);
        let Some((id, rest)) = answer.and_then(|answer| answer.split_once(',')) else {
            return Self::Unknown;
        };
        match id.parse() {
            Ok(_) if rest.starts_with(r#""result":{"data":""#) => Self::Screenshot,
            Ok(id) => Self::Answer(id),
            Err(_) => Self::Unknown,
        }
    }
}

/// An estimate of the memory that parsing a JSON text takes on top of its
/// strings' own bytes, counted as the text goes by.
#[derive(Default)]
struct Cost {
    bytes: u64,
    depth: u32,
    deepest: u32,
    in_string: bool,
    escaped: bool,
}

impl Cost {
    fn add(&mut self, json: &[u8]) {
        for byte in json {
            if self.in_string {
                match byte {
                    _ if self.escaped => self.escaped = false,
                    b'\\' => self.escaped = true,
                    b'"' => self.in_string = false,
                    _ => {}
                }
                continue;
            }
            // chromiumoxide reads a message into serde's own tree, then into
            // a `Value`: the sizes are those of both.
            self.bytes += match byte {
                b'"' => {
                    self.in_string = true;
                    48
                }
                b'{' => 1000,
                b'[' => 300,
                b',' | b':' => 128,
                _ => 0,
            };
            match byte {
                b'{' | b'[' => {
                    self.depth += 1;
                    self.deepest = self.deepest.max(self.depth);
                }
                b'}' | b']' => self.depth = self.depth.saturating_sub(1),
                _ => {}
            }
        }
    }

    fn fits(&self) -> bool {
        self.bytes <= MAX_PARSED && self.deepest <= MAX_DEPTH
    }
}

/// A long event without the bodies of its request and with its long strings
/// (the name of a frame, a URL) cut (see [`cut_string`]). Headers are left alone, since they are sent or returned.
/// `None` if it stays too long.
fn trim(event: &[u8]) -> Option<Vec<u8>> {
    fn cut(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) if s.len() > MAX_EVENT_STRING => {
                *s = cut_string(s);
            }
            serde_json::Value::Array(values) => values.iter_mut().for_each(cut),
            serde_json::Value::Object(fields) => {
                fields.retain(|name, _| name != "postData" && name != "postDataEntries");
                fields
                    .iter_mut()
                    .filter(|(name, _)| *name != "headers")
                    .for_each(|(_, value)| cut(value));
            }
            _ => {}
        }
    }
    let mut event = serde_json::from_slice(event).ok()?;
    cut(&mut event);
    let event = serde_json::to_vec(&event).ok()?;
    (event.len() <= MAX_TRIMMED_EVENT).then_some(event)
}

/// The start of a long string. What a request may do is decided by the host
/// of its URL, which comes after a username and password of any length: those
/// are left out. A URL whose host cannot be told becomes an empty one, which
/// is refused.
fn cut_string(long: &str) -> String {
    let network = ["http:", "https:", "ws:", "wss:"]
        .iter()
        .any(|scheme| long.starts_with(scheme));
    let url = network.then(|| {
        let mut url = url::Url::parse(long).ok()?;
        url.set_username("").ok()?;
        url.set_password(None).ok()?;
        (url[..url::Position::BeforePath].len() < MAX_EVENT_STRING).then_some(url)
    });
    let text = match &url {
        Some(Some(url)) => url.as_str(),
        Some(None) => "",
        None => long,
    };
    text[..text.floor_char_boundary(MAX_EVENT_STRING)].to_string()
}

/// `payload` as one final text frame of a server.
fn text_frame(payload: &[u8]) -> Vec<u8> {
    let length = payload.len();
    let mut frame = Vec::with_capacity(10 + length);
    match length {
        0..=125 => frame.extend([0x81, length as u8]),
        126..=65_535 => {
            frame.extend([0x81, 126]);
            frame.extend((length as u16).to_be_bytes());
        }
        _ => {
            frame.extend([0x81, 127]);
            frame.extend((length as u64).to_be_bytes());
        }
    }
    frame.extend(payload);
    frame
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANDSHAKE: &str = "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";

    fn frame(payload: &str) -> Vec<u8> {
        text_frame(payload.as_bytes())
    }

    async fn forwarded(messages: &[String], max: u64) -> Vec<u8> {
        let mut sent = HANDSHAKE.as_bytes().to_vec();
        for message in messages {
            sent.extend(frame(message));
        }
        let mut got = Vec::new();
        // A small buffer: messages come in many pieces.
        let from = BufReader::with_capacity(7, sent.as_slice());
        let ended = forward(from, &mut got, max).await.unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::UnexpectedEof);
        got
    }

    #[tokio::test]
    async fn messages_within_the_limit_are_passed_on_as_they_are() {
        let messages: Vec<String> = [0, 1, 63, 64, 65, 125, 126, 65_535, 65_536, 200_000]
            .iter()
            .map(|n| "x".repeat(*n))
            .collect();
        let mut expected = HANDSHAKE.as_bytes().to_vec();
        for message in &messages {
            expected.extend(frame(message));
        }
        assert!(forwarded(&messages, 200_000).await == expected);
    }

    #[tokio::test]
    async fn a_large_answer_becomes_an_error_and_a_large_event_is_dropped() {
        let big = "x".repeat(70_000);
        let id = u64::MAX;
        let small = r#"{"id":8,"result":{}}"#.to_string();
        let messages = [
            format!(r#"{{"id":{id},"result":{{"result":{{"type":"string","value":"{big}"}}}}}}"#),
            format!(r#"{{"method":"Page.frameNavigated","params":"{big}"}}"#),
            // Longer than what others may be.
            format!(r#"{{"id":7,"result":{{"data":"{big}"}}}}"#),
            small.clone(),
        ];
        let error =
            format!(r#"{{"id":{id},"error":{{"code":-32000,"message":"{ANSWER_TOO_LARGE}"}}}}"#);
        assert!(error.len() < 126);
        let mut expected = HANDSHAKE.as_bytes().to_vec();
        for message in [&error, &messages[2], &small] {
            expected.extend(frame(message));
        }
        let got = forwarded(&messages, 1000).await;
        assert!(got == expected, "{}", String::from_utf8_lossy(&got));
    }

    /// Small in bytes, large once parsed: many small values, or deep ones.
    #[tokio::test]
    async fn an_answer_that_is_costly_to_parse_becomes_an_error() {
        let answer = |id, value: &str| {
            format!(r#"{{"id":{id},"result":{{"result":{{"type":"object","value":{value}}}}}}}"#)
        };
        let error = |id| {
            format!(r#"{{"id":{id},"error":{{"code":-32000,"message":"{ANSWER_TOO_LARGE}"}}}}"#)
        };
        let array = |item: &str, count| format!("[{}]", vec![item; count].join(","));
        let nested = |depth| "[".repeat(depth) + &"]".repeat(depth);
        // What strings hold does not count, escaped quotes or not.
        let text = format!(r#""{}""#, r#"\"{[,:\\"#.repeat(200_000));
        for (value, passes) in [
            (array(r#"{"a":0}"#, 1_200_000), false),
            (array("[]", 1_000_000), false),
            (array("{}", 1_000_000), false),
            (array("0", 4_000_000), false),
            (array(r#""""#, 3_000_000), false),
            (nested(200), false),
            (array(r#"{"a":0}"#, 80_000), true),
            (array("0", 900_000), true),
            (nested(100), true),
            (text, true),
        ] {
            let messages = [answer(1, &value), answer(2, "0")];
            let first = if passes {
                messages[0].clone()
            } else {
                error(1)
            };
            let mut expected = HANDSHAKE.as_bytes().to_vec();
            expected.extend(frame(&first));
            expected.extend(frame(&messages[1]));
            let got = forwarded(&messages, 64 << 20).await;
            assert!(got == expected, "{}", &value[..40]);
        }
    }

    #[tokio::test]
    async fn events_are_dropped_or_trimmed() {
        let long = "\u{65e5}".repeat(100_000);
        let small = r#"{"method":"Page.frameDetached","params":{}}"#.to_string();
        let request = serde_json::json!({
            "method": "Fetch.requestPaused",
            "params": { "requestId": "r", "request": {
                "url": format!("http://a.test/{long}"),
                "headers": { "X-Long": "h".repeat(20_000) },
                "postData": long, "postDataEntries": [{ "bytes": long }],
            }},
            "sessionId": "s",
        });
        let many: serde_json::Map<_, _> = (0..200_000)
            .map(|n| (format!("h{n}"), "v".into()))
            .collect();
        let headers = serde_json::json!({
            "method": "Fetch.requestPaused",
            "params": { "request": { "headers": many } },
        });
        let messages = [
            r#"{"method":"Runtime.consoleAPICalled","params":{}}"#.to_string(),
            r#"{"method":"Network.requestWillBeSent","params":{}}"#.to_string(),
            r#"{"method":"Network.responseReceivedExtraInfo","params":{}}"#.to_string(),
            headers.to_string(),
            small.clone(),
            request.to_string(),
        ];
        let got = forwarded(&messages, 64 << 20).await;
        let start = [HANDSHAKE.as_bytes(), &frame(&small)].concat();
        let trimmed = got.strip_prefix(start.as_slice()).unwrap();
        let mut trimmed: serde_json::Value = serde_json::from_slice(&trimmed[4..]).unwrap();
        let url = trimmed["params"]["request"]["url"].take();
        let url = url.as_str().unwrap();
        assert!(url.starts_with("http://a.test/%E6%97%A5") && url.len() <= MAX_EVENT_STRING);
        let expected = serde_json::json!({
            "method": "Fetch.requestPaused",
            "params": { "requestId": "r", "request": {
                "url": null, "headers": { "X-Long": "h".repeat(20_000) },
            }},
            "sessionId": "s",
        });
        assert!(trimmed == expected);
    }

    /// The host decides which headers a request gets and whether it is sent.
    #[test]
    fn a_long_url_keeps_its_host() {
        let long = "0".repeat(70_000);
        for (url, host) in [
            (
                format!("https://docs.test:{long}80@evil.test/a"),
                "evil.test",
            ),
            (format!("https://docs.test{long}@evil.test/a"), "evil.test"),
            (format!("https://{long}:{long}@evil.test/a"), "evil.test"),
            (format!("wss://docs.test:{long}@evil.test:81/"), "evil.test"),
            (format!("https://docs.test/{long}"), "docs.test"),
            (
                format!("https://docs.test/?a=@evil.test/{long}"),
                "docs.test",
            ),
        ] {
            let cut = cut_string(&url);
            assert!(cut.len() <= MAX_EVENT_STRING);
            assert_eq!(url::Url::parse(&cut).unwrap().host_str(), Some(host));
        }
        assert_eq!(
            cut_string(&format!("https://docs.test.a{long}.evil.test/")),
            ""
        );
        assert_eq!(cut_string(&format!("https://docs.test:{long}x/")), "");
        assert_eq!(cut_string(&long), long[..MAX_EVENT_STRING]);
    }

    #[tokio::test]
    async fn a_message_cut_short_ends_the_relay() {
        let mut sent = HANDSHAKE.as_bytes().to_vec();
        sent.extend(&frame(&"x".repeat(1000))[..500]);
        let ended = forward(sent.as_slice(), &mut Vec::new(), 2000).await;
        assert_eq!(ended.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }
}
