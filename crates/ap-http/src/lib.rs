//! A small HTTP/1.1 server and client, enough for the web console and the update server.
//!
//! The server reads one request per connection (`Connection: close`), with limits on header and
//! body size, and hands it to a handler. Responses can be a byte body (with optional range
//! support for resumable downloads) or a stream, which the console uses for server-sent events.
//! Only `http://` is supported; integrity of downloaded software comes from package signatures,
//! not from the transport.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Largest accepted header section.
pub const MAX_HEADER: usize = 16 * 1024;
/// Largest accepted request body.
pub const MAX_BODY: usize = 64 * 1024 * 1024;

/// Errors of this crate.
#[derive(Debug)]
pub enum HttpError {
    /// Socket error.
    Io(io::Error),
    /// The peer sent something that is not acceptable HTTP.
    Malformed(&'static str),
    /// The URL is not an `http://` URL.
    BadUrl(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Malformed(why) => write!(f, "malformed HTTP: {why}"),
            Self::BadUrl(u) => write!(f, "unsupported URL `{u}`"),
        }
    }
}

impl std::error::Error for HttpError {}

impl From<io::Error> for HttpError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Header map with case-insensitive (lowercased) names.
pub type Headers = BTreeMap<String, String>;

/// A parsed request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    /// Method, e.g. `GET`.
    pub method: String,
    /// Path without the query string, e.g. `/api/status`.
    pub path: String,
    /// Query string without `?`.
    pub query: String,
    /// Headers.
    pub headers: Headers,
    /// Body.
    pub body: Vec<u8>,
}

impl Request {
    /// A header value.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    /// A query parameter (no percent-decoding beyond `+` for space).
    #[must_use]
    pub fn query_param(&self, name: &str) -> Option<String> {
        self.query.split('&').find_map(|kv| {
            let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
            (k == name).then(|| v.replace('+', " "))
        })
    }
}

fn read_head<R: BufRead>(r: &mut R) -> Result<(String, Headers), HttpError> {
    let mut total = 0;
    let mut first = String::new();
    let mut headers = Headers::new();
    loop {
        let mut line = String::new();
        let n = r
            .by_ref()
            .take((MAX_HEADER - total) as u64 + 1)
            .read_line(&mut line)?;
        if n == 0 {
            return Err(HttpError::Malformed("connection closed in header"));
        }
        total += n;
        if total > MAX_HEADER {
            return Err(HttpError::Malformed("header too large"));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if first.is_empty() {
            if line.is_empty() {
                continue;
            }
            line.clone_into(&mut first);
            continue;
        }
        if line.is_empty() {
            return Ok((first, headers));
        }
        let (k, v) = line
            .split_once(':')
            .ok_or(HttpError::Malformed("header without colon"))?;
        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
    }
}

fn read_body<R: Read>(r: &mut R, headers: &Headers, limit: usize) -> Result<Vec<u8>, HttpError> {
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        return Err(HttpError::Malformed("chunked bodies are not supported"));
    }
    let len = match headers.get("content-length") {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| HttpError::Malformed("bad content-length"))?,
        None => 0,
    };
    if len > limit {
        return Err(HttpError::Malformed("body too large"));
    }
    let mut body = vec![0; len];
    r.read_exact(&mut body)?;
    Ok(body)
}

/// Parses one request from `r`.
pub fn read_request<R: BufRead>(r: &mut R) -> Result<Request, HttpError> {
    let (first, headers) = read_head(r)?;
    let mut parts = first.split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(HttpError::Malformed("bad request line"));
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(HttpError::Malformed("bad request line"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let body = read_body(r, &headers, MAX_BODY)?;
    Ok(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
        body,
    })
}

type StreamFn = Box<dyn FnOnce(&mut dyn Write) -> io::Result<()> + Send>;

/// The body of a response.
pub enum Body {
    /// A complete body.
    Bytes(Vec<u8>),
    /// A body written incrementally until the closure returns (e.g. server-sent events).
    Stream(StreamFn),
}

impl fmt::Debug for Body {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bytes(b) => write!(f, "Bytes({})", b.len()),
            Self::Stream(_) => f.write_str("Stream"),
        }
    }
}

/// A response.
#[derive(Debug)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Headers (`Content-Length` and `Connection` are added automatically).
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Body,
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        206 => "Partial Content",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        _ => "Status",
    }
}

impl Response {
    /// A response with a byte body.
    #[must_use]
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: Body::Bytes(body.into()),
        }
    }

    /// `200` with a JSON body.
    #[must_use]
    pub fn json(body: impl Into<String>) -> Self {
        Self::new(200, "application/json", body.into())
    }

    /// `200` with an HTML body.
    #[must_use]
    pub fn html(body: impl Into<String>) -> Self {
        Self::new(200, "text/html; charset=utf-8", body.into())
    }

    /// A plain-text error.
    #[must_use]
    pub fn error(status: u16, message: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", message)
    }

    /// A streamed `text/event-stream` response.
    pub fn event_stream(f: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send + 'static) -> Self {
        Self {
            status: 200,
            headers: vec![
                ("Content-Type".into(), "text/event-stream".into()),
                ("Cache-Control".into(), "no-cache".into()),
            ],
            body: Body::Stream(Box::new(f)),
        }
    }

    /// Serves `data`, honouring a `Range: bytes=N-` or `bytes=N-M` request header.
    #[must_use]
    pub fn bytes_with_range(req: &Request, data: &[u8], content_type: &str) -> Self {
        let len = data.len();
        let Some(spec) = req.header("range").and_then(|r| r.strip_prefix("bytes=")) else {
            let mut r = Self::new(200, content_type, data);
            r.headers.push(("Accept-Ranges".into(), "bytes".into()));
            return r;
        };
        let (start, end) = spec.split_once('-').unwrap_or((spec, ""));
        let start: Option<usize> = start.parse().ok();
        let end: Option<usize> = if end.is_empty() {
            len.checked_sub(1)
        } else {
            end.parse().ok()
        };
        match (start, end) {
            (Some(s), Some(e)) if s <= e && e < len => {
                let mut r = Self::new(206, content_type, data.get(s..=e).unwrap_or_default());
                r.headers
                    .push(("Content-Range".into(), format!("bytes {s}-{e}/{len}")));
                r
            }
            _ => {
                let mut r = Self::error(416, "range not satisfiable");
                r.headers
                    .push(("Content-Range".into(), format!("bytes */{len}")));
                r
            }
        }
    }

    /// Writes the response.
    pub fn write_to(self, w: &mut dyn Write) -> io::Result<()> {
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (k, v) in &self.headers {
            let _ = write!(head, "{k}: {v}\r\n");
        }
        head.push_str("Connection: close\r\n");
        match self.body {
            Body::Bytes(b) => {
                let _ = write!(head, "Content-Length: {}\r\n\r\n", b.len());
                w.write_all(head.as_bytes())?;
                w.write_all(&b)?;
                w.flush()
            }
            Body::Stream(f) => {
                head.push_str("\r\n");
                w.write_all(head.as_bytes())?;
                w.flush()?;
                f(w)
            }
        }
    }
}

/// Handles requests.
pub type Handler = Arc<dyn Fn(&Request) -> Response + Send + Sync>;

/// A running HTTP server.
#[derive(Debug)]
pub struct Server {
    local: SocketAddr,
    running: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    /// Serves `handler` on `addr`, one thread per connection.
    pub fn bind(addr: impl ToSocketAddrs, handler: Handler) -> io::Result<Self> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let running = Arc::new(AtomicBool::new(true));
        let r = Arc::clone(&running);
        let thread = thread::spawn(move || {
            while r.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let h = Arc::clone(&handler);
                        thread::spawn(move || {
                            let _ = serve(stream, &h);
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => thread::sleep(Duration::from_millis(50)),
                }
            }
        });
        Ok(Self {
            local,
            running,
            thread: Some(thread),
        })
    }

    /// The bound address.
    #[must_use]
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn serve(stream: TcpStream, handler: &Handler) -> io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut writer = stream.try_clone()?;
    let mut reader = BufReader::new(stream);
    let response = match read_request(&mut reader) {
        Ok(req) => handler(&req),
        Err(HttpError::Io(e)) => return Err(e),
        Err(e) => Response::error(400, &e.to_string()),
    };
    response.write_to(&mut writer)
}

/// A response received by the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientResponse {
    /// Status code.
    pub status: u16,
    /// Headers.
    pub headers: Headers,
    /// Body.
    pub body: Vec<u8>,
}

/// Splits `http://host:port/path` into `(host:port, /path)`.
pub fn split_url(url: &str) -> Result<(String, String), HttpError> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| HttpError::BadUrl(url.to_owned()))?;
    let (host, path) = rest.find('/').map_or((rest, "/"), |i| rest.split_at(i));
    if host.is_empty() {
        return Err(HttpError::BadUrl(url.to_owned()));
    }
    let host = if host.contains(':') {
        host.to_owned()
    } else {
        format!("{host}:80")
    };
    Ok((host, path.to_owned()))
}

/// Sends a request and reads the whole response (bodies up to [`MAX_BODY`]).
pub fn request(
    method: &str,
    url: &str,
    extra_headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<ClientResponse, HttpError> {
    let (host, path) = split_url(url)?;
    let stream = TcpStream::connect(&host)?;
    stream.set_read_timeout(Some(timeout))?;
    let mut writer = stream.try_clone()?;
    let mut head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in extra_headers {
        let _ = write!(head, "{k}: {v}\r\n");
    }
    let _ = write!(head, "Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(head.as_bytes())?;
    writer.write_all(body)?;
    let mut reader = BufReader::new(stream);
    let (status_line, headers) = read_head(&mut reader)?;
    let status = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or(HttpError::Malformed("bad status line"))?;
    let body = if headers.contains_key("content-length") {
        read_body(&mut reader, &headers, MAX_BODY)?
    } else {
        let mut b = Vec::new();
        reader.take(MAX_BODY as u64).read_to_end(&mut b)?;
        b
    };
    Ok(ClientResponse {
        status,
        headers,
        body,
    })
}

/// `GET url`, optionally from byte offset `from` (resume).
pub fn get(url: &str, from: Option<u64>, timeout: Duration) -> Result<ClientResponse, HttpError> {
    match from {
        Some(n) => request(
            "GET",
            url,
            &[("Range", &format!("bytes={n}-"))],
            &[],
            timeout,
        ),
        None => request("GET", url, &[], &[], timeout),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Duration = Duration::from_secs(5);

    fn server() -> Server {
        Server::bind(
            "127.0.0.1:0",
            Arc::new(
                |req: &Request| match (req.method.as_str(), req.path.as_str()) {
                    ("GET", "/hello") => Response::json(format!(
                        "{{\"q\":\"{}\"}}",
                        req.query_param("name").unwrap_or_default()
                    )),
                    ("POST", "/echo") => {
                        Response::new(200, "application/octet-stream", req.body.clone())
                    }
                    ("GET", "/file") => {
                        Response::bytes_with_range(req, b"0123456789", "application/octet-stream")
                    }
                    ("GET", "/events") => Response::event_stream(|w| {
                        for i in 0..3 {
                            write!(w, "data: {i}\n\n")?;
                        }
                        Ok(())
                    }),
                    _ => Response::error(404, "not found"),
                },
            ),
        )
        .unwrap()
    }

    fn url(s: &Server, path: &str) -> String {
        format!("http://{}{path}", s.local_addr())
    }

    #[test]
    fn get_post_and_errors() {
        let s = server();
        let r = get(&url(&s, "/hello?name=a+b"), None, T).unwrap();
        assert_eq!(
            (r.status, r.body.as_slice()),
            (200, &b"{\"q\":\"a b\"}"[..])
        );
        assert_eq!(r.headers["content-type"], "application/json");
        let r = request("POST", &url(&s, "/echo"), &[], b"payload", T).unwrap();
        assert_eq!(r.body, b"payload");
        assert_eq!(get(&url(&s, "/nope"), None, T).unwrap().status, 404);
    }

    #[test]
    fn ranges_resume_downloads() {
        let s = server();
        let full = get(&url(&s, "/file"), None, T).unwrap();
        assert_eq!(
            (full.status, full.headers["accept-ranges"].as_str()),
            (200, "bytes")
        );
        let tail = get(&url(&s, "/file"), Some(7), T).unwrap();
        assert_eq!((tail.status, tail.body.as_slice()), (206, &b"789"[..]));
        assert_eq!(tail.headers["content-range"], "bytes 7-9/10");
        assert_eq!(get(&url(&s, "/file"), Some(10), T).unwrap().status, 416);
    }

    #[test]
    fn event_streams_are_written_until_done() {
        let s = server();
        let r = get(&url(&s, "/events"), None, T).unwrap();
        assert_eq!(r.headers["content-type"], "text/event-stream");
        assert_eq!(
            String::from_utf8(r.body).unwrap(),
            "data: 0\n\ndata: 1\n\ndata: 2\n\n"
        );
    }

    #[test]
    fn parser_limits_and_errors() {
        let parse = |s: &str| read_request(&mut BufReader::new(s.as_bytes()));
        let ok = parse("GET /a?b=1 HTTP/1.1\r\nHost: x\r\nContent-Length: 2\r\n\r\nhi").unwrap();
        assert_eq!(
            (ok.path.as_str(), ok.query.as_str(), ok.body.as_slice()),
            ("/a", "b=1", &b"hi"[..])
        );
        assert_eq!(ok.header("HOST"), Some("x"));
        assert!(parse("GARBAGE\r\n\r\n").is_err());
        assert!(parse("GET http://x/ HTTP/1.1\r\n\r\n").is_err());
        assert!(parse("GET / HTTP/1.1\r\nBad header\r\n\r\n").is_err());
        assert!(parse("POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").is_err());
        assert!(parse("POST / HTTP/1.1\r\nContent-Length: 999999999999\r\n\r\n").is_err());
        let huge = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEADER));
        assert!(matches!(
            parse(&huge),
            Err(HttpError::Malformed("header too large"))
        ));
        assert!(parse("GET / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab").is_err());
    }

    #[test]
    fn url_splitting() {
        assert_eq!(
            split_url("http://h:8080/p/q").unwrap(),
            ("h:8080".into(), "/p/q".into())
        );
        assert_eq!(split_url("http://h").unwrap(), ("h:80".into(), "/".into()));
        assert!(split_url("https://h/").is_err());
        assert!(split_url("http:///x").is_err());
    }
}
