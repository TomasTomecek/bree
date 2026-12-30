//! Tests for the generic `http` route: policy matching, header replacement,
//! credential formatting, streaming, redirects, early upstream closes, timeouts
//! and logging against a fake local upstream.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use super::*;
use crate::keeper::Secrets;
use crate::keeper::log::Log;
use crate::keeper::route::{Line, Pattern, Route, check_policy};
use crate::keeper::serve::Server;

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// One HTTP/1.1 request captured by the fake upstream.
#[derive(Debug, Clone)]
struct Captured {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Captured {
    fn headers_named(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// Reads one HTTP/1.1 request from `stream` (headers + Content-Length body).
fn read_request(stream: &mut TcpStream) -> Option<Captured> {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let request_line = request_line.trim_end_matches(['\r', '\n']).to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let v = v.trim().to_string();
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.parse().unwrap_or(0);
            }
            headers.push((k.to_string(), v));
        }
    }
    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(Captured {
        request_line,
        headers,
        body,
    })
}

/// A fake upstream listening on `127.0.0.1:0` that calls `handler` per TCP
/// connection.
struct FakeUpstream {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<Captured>>>,
}

impl FakeUpstream {
    fn start<F>(handler: F) -> FakeUpstream
    where
        F: Fn(TcpStream, &Arc<Mutex<Vec<Captured>>>) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let captured = Arc::new(Mutex::new(Vec::new()));
        let hits_bg = Arc::clone(&hits);
        let captured_bg = Arc::clone(&captured);
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                hits_bg.fetch_add(1, SeqCst);
                let handler = Arc::clone(&handler);
                let captured = Arc::clone(&captured_bg);
                thread::spawn(move || handler(stream, &captured));
            }
        });
        FakeUpstream {
            addr,
            hits,
            captured,
        }
    }

    fn url(&self, base: &str) -> String {
        format!("http://{}{base}", self.addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(SeqCst)
    }

    fn take_captured(&self) -> Vec<Captured> {
        std::mem::take(&mut *self.captured.lock().unwrap())
    }
}

/// A keeper server with custom `http` routes and secrets in a temporary dir.
struct TestKeeper {
    dir: PathBuf,
    log: Sink,
    secrets: Secrets,
    server: Option<Server>,
}

impl TestKeeper {
    fn start(routes: Vec<Value>, secrets: &[(&str, &[u8])]) -> TestKeeper {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (pid, n) = (std::process::id(), NEXT.fetch_add(1, SeqCst));
        let dir = std::env::temp_dir().join(format!("bree-keeper-http-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let routes: Vec<Route> = routes
            .into_iter()
            .map(|v| Route::from_json(v.as_object().unwrap().clone()).unwrap())
            .collect();
        let map: BTreeMap<String, Vec<u8>> = secrets
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.to_vec()))
            .collect();
        let secrets = Arc::new(RwLock::new(map));
        let log = Sink::default();
        let server = Server::start(
            &dir,
            routes,
            Arc::clone(&secrets),
            Arc::new(Log(Mutex::new(Box::new(log.clone())))),
        )
        .unwrap();
        TestKeeper {
            dir,
            log,
            secrets,
            server: Some(server),
        }
    }

    fn connect(&self, name: &str) -> UnixStream {
        UnixStream::connect(self.dir.join(format!("{name}.sock"))).unwrap()
    }

    fn send_raw(&self, name: &str, req: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
        let mut stream = self.connect(name);
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        parse_response(&raw)
    }

    fn log(&self) -> Vec<Value> {
        let text = String::from_utf8(self.log.0.lock().unwrap().clone()).unwrap();
        text.lines()
            .map(|l| {
                let mut v: Value = serde_json::from_str(l).unwrap();
                v.as_object_mut().unwrap().remove("ts").unwrap();
                v
            })
            .collect()
    }
}

impl Drop for TestKeeper {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.stop(Duration::from_secs(1));
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn parse_response(raw: &[u8]) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let sep = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response head separator");
    let head = std::str::from_utf8(&raw[..sep]).unwrap();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap();
    let status = status_line.strip_prefix("HTTP/1.1 ").expect(status_line)[..3]
        .parse()
        .unwrap();
    let headers = lines
        .map(|l| {
            let (k, v) = l.split_once(':').expect(l);
            (k.to_string(), v.trim().to_string())
        })
        .collect();
    (status, headers, raw[sep + 4..].to_vec())
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Decodes an HTTP/1.1 `Transfer-Encoding: chunked` body, failing when the
/// framing is invalid or the terminating `0\r\n\r\n` chunk is missing.
fn decode_chunked(mut raw: &[u8]) -> std::result::Result<Vec<u8>, &'static str> {
    let mut out = Vec::new();
    loop {
        let crlf = raw
            .windows(2)
            .position(|w| w == b"\r\n")
            .ok_or("missing chunk size line")?;
        let size_str = std::str::from_utf8(&raw[..crlf]).map_err(|_| "non-utf8 size")?;
        let size = usize::from_str_radix(size_str, 16).map_err(|_| "bad chunk size")?;
        raw = &raw[crlf + 2..];
        if size == 0 {
            if raw == b"\r\n" {
                return Ok(out);
            }
            return Err("missing terminating CRLF");
        }
        if raw.len() < size + 2 {
            return Err("truncated chunk data");
        }
        out.extend_from_slice(&raw[..size]);
        if &raw[size..size + 2] != b"\r\n" {
            return Err("missing chunk trailing CRLF");
        }
        raw = &raw[size + 2..];
    }
}

#[test]
fn base64_matches_rfc_4648() {
    for (input, want) in [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
        (
            "alice@example.com:s3cr3t",
            "YWxpY2VAZXhhbXBsZS5jb206czNjcjN0",
        ),
    ] {
        assert_eq!(base64(input.as_bytes()), want, "{input}");
    }
}

#[test]
fn policy_patterns_and_deny_precedence() {
    let pat = |p: &str| Pattern::try_from(p.to_string()).unwrap();
    assert!(pat("/").matches("/"));
    assert!(!pat("/").matches("/a"));
    assert!(pat("/**").matches("/"));
    assert!(pat("/**").matches("/a/b/c"));
    assert!(!pat("/*").matches("/"));
    assert!(pat("/*").matches("/a"));
    assert!(pat("/*").matches("/a/"));
    assert!(!pat("/*").matches("/a/b"));
    assert!(pat("/api/v1/*/**").matches("/api/v1/repos"));
    assert!(pat("/api/v1/*/**").matches("/API/V1/Repos/"));
    assert!(pat("/api/v1/*/**").matches("/api/v1/repos/acme/hooks"));
    assert!(!pat("/api/v1/*/**").matches("/api/v1"));

    let line = |l: &str| Line::try_from(l.to_string()).unwrap();
    let allow = vec![line("GET|POST /api/v1/*/**")];
    let deny = vec![
        line("* /api/v1/admin/**"),
        line("POST /api/v1/repos/acme/*"),
    ];
    assert_eq!(check_policy(&allow, &deny, "GET", "/api/v1/repos"), Ok(()));
    assert_eq!(
        check_policy(&allow, &deny, "POST", "/api/v1/repos/"),
        Ok(())
    );
    assert_eq!(
        check_policy(&allow, &deny, "DELETE", "/api/v1/repos"),
        Err("not_allowed")
    );
    assert_eq!(
        check_policy(&allow, &deny, "GET", "/other"),
        Err("not_allowed")
    );
    assert_eq!(
        check_policy(&allow, &deny, "GET", "/api/v1/ADMIN/users"),
        Err("denied")
    );
    assert_eq!(
        check_policy(&allow, &deny, "POST", "/api/v1/repos/Acme/one/"),
        Err("denied")
    );
    assert_eq!(
        check_policy(&allow, &deny, "GET", "/api/v1/repos/Acme/one"),
        Ok(())
    );
}

#[test]
fn system_certs_load_and_https_fails_closed_against_non_tls() {
    let certs = load_system_certs().unwrap();
    assert!(!certs.is_empty());

    // Plain TCP listener: an https:// upstream must fail TLS handshake (502).
    let upstream = FakeUpstream::start(|mut stream, _| {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
    });
    let route = json!({
        "type": "http", "name": "tls", "secret": "tok",
        "upstream": format!("https://{}", upstream.addr),
        "allow": ["GET /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"secret-val")]);
    let (status, _, body) = keeper.send_raw("tls", "GET /ping HTTP/1.1\r\n\r\n");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, &body["error"]), (502, &"upstream_error".into()));
}

#[test]
fn allowed_and_refused_methods_paths_and_bad_spellings() {
    let upstream = FakeUpstream::start(|mut stream, captured| {
        if let Some(req) = read_request(&mut stream) {
            captured.lock().unwrap().push(req);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\nok",
            );
        }
    });
    let route = json!({
        "type": "http", "name": "api", "secret": "tok",
        "upstream": upstream.url("/base"),
        "allow": ["GET|POST /v1/**"],
        "deny": ["* /v1/admin/**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"s3cr3t")]);

    // Allowed GET with encoded space and query: upstream gets raw target under /base.
    let (status, headers, body) = keeper.send_raw(
        "api",
        "GET /v1/items%201?a=1&b=2 HTTP/1.1\r\nHost: client.invalid\r\n\r\n",
    );
    assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(header(&headers, "connection"), Some("close"));
    let got = upstream.take_captured();
    assert_eq!(got.len(), 1);
    assert_eq!(
        got[0].request_line,
        "GET /base/v1/items%201?a=1&b=2 HTTP/1.1"
    );

    // Allowed POST logs both keeper_request and keeper_write (never secret or body).
    let post_body = "private-request-body-marker-not-for-logs-94821";
    let (status, _, _) = keeper.send_raw(
        "api",
        &format!(
            "POST /v1/items HTTP/1.1\r\nContent-Length: {}\r\n\r\n{post_body}",
            post_body.len()
        ),
    );
    assert_eq!(status, 200);
    assert_eq!(upstream.take_captured()[0].body, post_body.as_bytes());

    // Refused by policy (method, outside allow, deny) and every bad spelling:
    // upstream receives zero requests.
    let before_hits = upstream.hits();
    for (req, want_status, want_rule) in [
        ("DELETE /v1/items HTTP/1.1\r\n\r\n", 403, "not_allowed"),
        ("GET /v2/items HTTP/1.1\r\n\r\n", 403, "not_allowed"),
        ("GET /v1/ADMIN/x HTTP/1.1\r\n\r\n", 403, "denied"),
        ("GET /v1/admin/ HTTP/1.1\r\n\r\n", 403, "denied"),
        ("GET http://h/v1/a HTTP/1.1\r\n\r\n", 403, "not_origin_form"),
        ("GET /v1/a\\b HTTP/1.1\r\n\r\n", 403, "malformed_path"),
        ("GET /v1//a HTTP/1.1\r\n\r\n", 403, "double_slash"),
        ("GET /v1/%2e%2e/a HTTP/1.1\r\n\r\n", 403, "encoded_dot"),
        ("GET /v1/a%2fb HTTP/1.1\r\n\r\n", 403, "encoded_slash"),
        ("GET /v1/a%5cb HTTP/1.1\r\n\r\n", 403, "encoded_backslash"),
        ("GET /v1/a%00 HTTP/1.1\r\n\r\n", 403, "encoded_nul"),
        ("GET /v1/a%0d HTTP/1.1\r\n\r\n", 403, "encoded_ctl"),
        ("GET /v1/../a HTTP/1.1\r\n\r\n", 403, "dot_segment"),
        ("CONNECT h:443 HTTP/1.1\r\n\r\n", 403, "method_connect"),
        ("TRACE /v1/a HTTP/1.1\r\n\r\n", 403, "method_not_allowed"),
        (
            "GET /v1/a HTTP/1.1\r\nUpgrade: websocket\r\n\r\n",
            403,
            "upgrade_header",
        ),
        ("GET /v1/<x> HTTP/1.1\r\n\r\n", 400, "bad_request"),
    ] {
        let (status, _, body) = keeper.send_raw("api", req);
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(status, want_status, "{req:?}: {body}");
        let key = if want_status == 403 { "rule" } else { "error" };
        assert_eq!(body[key], want_rule, "{req:?}: {body}");
    }
    assert_eq!(upstream.hits(), before_hits);

    // Log check: decoded path without query for keeper_request/keeper_write, no secret.
    let log = keeper.log();
    let req0 = &log[0];
    assert_eq!(req0["event"], "keeper_request");
    assert_eq!(req0["path"], "/v1/items 1");
    assert_eq!(req0["bytes_in"], 0);
    assert_eq!(req0["bytes_out"], 2);
    assert_eq!(log[1]["event"], "keeper_request");
    assert_eq!(log[2]["event"], "keeper_write");
    assert_eq!(log[2]["body_bytes"], post_body.len());
    assert_eq!(
        log[2]["body_sha256"],
        "126d80590bc1b5de40ea167f3c1bc78c430f7b35c81374f1c9976d4ca090f846"
    );
    let raw_log = String::from_utf8(keeper.log.0.lock().unwrap().clone()).unwrap();
    assert!(!raw_log.contains("s3cr3t"), "{raw_log}");
    assert!(!raw_log.contains(post_body), "{raw_log}");
}

#[test]
fn header_replacement_custom_value_basic_auth_and_one_connection_per_request() {
    let upstream = FakeUpstream::start(|mut stream, captured| {
        if let Some(req) = read_request(&mut stream) {
            captured.lock().unwrap().push(req);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nConnection: keep-alive\r\nKeep-Alive: timeout=5\r\nX-Upstream: yes\r\nContent-Length: 2\r\n\r\nok",
            );
        }
    });
    let routes = vec![
        json!({
            "type": "http", "name": "bearer", "secret": "tok",
            "upstream": upstream.url(""), "allow": ["* /**"],
        }),
        json!({
            "type": "http", "name": "custom", "secret": "tok",
            "upstream": upstream.url(""), "header": "X-My-Key", "value": "key={secret}",
            "allow": ["* /**"],
        }),
        json!({
            "type": "http", "name": "basic", "secret": "tok",
            "upstream": upstream.url(""), "basic-user": "alice@example.com",
            "allow": ["* /**"],
        }),
    ];
    let keeper = TestKeeper::start(routes, &[("tok", b"real-secret")]);

    let req = "GET /check HTTP/1.1\r\n\
        Host: evil.example\r\n\
        Authorization: Bearer client-fake\r\n\
        X-Api-Key: client-api\r\n\
        Cookie: sid=1\r\n\
        X-Run-Token: run-fake\r\n\
        X-Forwarded-For: 1.2.3.4\r\n\
        X-Forwarded-Proto: https\r\n\
        X-My-Key: spoofed\r\n\
        X-Keep: preserved\r\n\r\n";

    // Default bearer route: dropped headers absent, Host replaced, Connection: close.
    let (status, resp_headers, _) = keeper.send_raw("bearer", req);
    assert_eq!(status, 200);
    assert_eq!(header(&resp_headers, "x-upstream"), Some("yes"));
    assert_eq!(header(&resp_headers, "connection"), Some("close"));
    assert_eq!(header(&resp_headers, "keep-alive"), None);
    let c = upstream.take_captured().pop().unwrap();
    assert_eq!(
        c.headers_named("host"),
        [upstream.addr.to_string().as_str()]
    );
    assert_eq!(c.headers_named("connection"), ["close"]);
    assert_eq!(c.headers_named("authorization"), ["Bearer real-secret"]);
    assert_eq!(c.headers_named("x-keep"), ["preserved"]);
    for dropped in [
        "x-api-key",
        "cookie",
        "x-run-token",
        "x-forwarded-for",
        "x-forwarded-proto",
    ] {
        assert!(
            c.headers_named(dropped).is_empty(),
            "{dropped}: {:?}",
            c.headers
        );
    }

    // Custom header route: client's X-My-Key is dropped and replaced.
    assert_eq!(keeper.send_raw("custom", req).0, 200);
    let c = upstream.take_captured().pop().unwrap();
    assert_eq!(c.headers_named("x-my-key"), ["key=real-secret"]);
    assert!(c.headers_named("authorization").is_empty());

    // Basic auth route.
    assert_eq!(keeper.send_raw("basic", req).0, 200);
    let c = upstream.take_captured().pop().unwrap();
    assert_eq!(
        c.headers_named("authorization"),
        [format!("Basic {}", base64(b"alice@example.com:real-secret")).as_str()]
    );

    // Three requests opened three distinct upstream connections (no reuse).
    assert_eq!(upstream.hits(), 3);
}

#[test]
fn response_is_streamed_without_buffering() {
    let (tx, rx) = mpsc::channel::<()>();
    let rx = Arc::new(Mutex::new(rx));
    let upstream = FakeUpstream::start(move |mut stream, _| {
        let _ = read_request(&mut stream);
        // Send chunked response with a bogus Content-Length to check both are stripped.
        let _ = stream.write_all(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 999\r\nX-Stream: 1\r\n\r\n\
              6\r\nfirst\n\r\n",
        );
        let _ = stream.flush();
        // Block until the client confirms it received the first chunk.
        let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
        let _ = stream.write_all(b"7\r\nsecond\n\r\n0\r\n\r\n");
        let _ = stream.flush();
    });
    let route = json!({
        "type": "http", "name": "stream", "secret": "tok",
        "upstream": upstream.url(""), "allow": ["GET /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    let mut client = keeper.connect("stream");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client.write_all(b"GET /events HTTP/1.1\r\n\r\n").unwrap();

    // Read until we have the head and the first chunk BEFORE releasing chunk 2.
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    while !got.windows(6).any(|w| w == b"first\n") {
        let n = client.read(&mut buf).unwrap();
        assert!(
            n > 0,
            "eof before first chunk: {:?}",
            String::from_utf8_lossy(&got)
        );
        got.extend_from_slice(&buf[..n]);
    }
    tx.send(()).unwrap();
    client.read_to_end(&mut got).unwrap();

    let (status, headers, body) = parse_response(&got);
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "x-stream"), Some("1"));
    assert_eq!(header(&headers, "connection"), Some("close"));
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert_eq!(header(&headers, "content-length"), None);
    assert_eq!(decode_chunked(&body).unwrap(), b"first\nsecond\n");
    assert_eq!(keeper.log()[0]["bytes_out"], 13);
}

#[test]
fn chunked_and_close_delimited_mid_body_failures_omit_final_chunk() {
    let upstream = FakeUpstream::start(|mut stream, _| {
        if let Some(req) = read_request(&mut stream) {
            if req.request_line.starts_with("GET /chunked-eof ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n",
                );
            } else if req.request_line.starts_with("GET /chunked-mid ") {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n20\r\nshort");
            } else if req.request_line.starts_with("GET /chunked-timeout ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n",
                );
                let _ = stream.flush();
                thread::sleep(Duration::from_secs(3));
            } else if req.request_line.starts_with("GET /close-timeout ") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\npartial");
                let _ = stream.flush();
                thread::sleep(Duration::from_secs(3));
            } else if req.request_line.starts_with("GET /close-ok ") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nwhole");
            } else if req.request_line.starts_with("GET /no-content ") {
                let _ = stream.write_all(b"HTTP/1.1 204 No Content\r\nX-Empty: yes\r\n\r\n");
            } else if req.request_line.starts_with("GET /not-modified ") {
                let _ = stream.write_all(b"HTTP/1.1 304 Not Modified\r\nETag: \"v1\"\r\n\r\n");
            } else if req.request_line.starts_with("HEAD /chunked-head ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nX-Head: 1\r\n\r\n",
                );
            }
        }
    });
    let route = json!({
        "type": "http", "name": "stream", "secret": "tok",
        "upstream": upstream.url(""), "timeout": 1, "allow": ["GET|HEAD /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    // Chunked upstream closing without 0\r\n\r\n: client gets Transfer-Encoding: chunked
    // with the partial chunk and no terminating 0 chunk, so HTTP/1.1 sees truncation.
    let (status, headers, body) = keeper.send_raw("stream", "GET /chunked-eof HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert_eq!(header(&headers, "content-length"), None);
    assert_eq!(body, b"6\r\nfirst\n\r\n");
    assert!(decode_chunked(&body).is_err());

    // Chunked upstream closing mid-chunk: no terminating 0 chunk.
    let (status, headers, body) = keeper.send_raw("stream", "GET /chunked-mid HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert!(decode_chunked(&body).is_err());

    // Chunked upstream hitting per-read timeout mid-body: no terminating 0 chunk.
    let (status, headers, body) =
        keeper.send_raw("stream", "GET /chunked-timeout HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert_eq!(body, b"6\r\nfirst\n\r\n");
    assert!(decode_chunked(&body).is_err());

    // Close-delimited upstream timing out mid-body: re-chunked without final 0 chunk.
    let (status, headers, body) = keeper.send_raw("stream", "GET /close-timeout HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert_eq!(body, b"7\r\npartial\r\n");
    assert!(decode_chunked(&body).is_err());

    // Close-delimited upstream finishing cleanly: re-chunked with terminating 0 chunk.
    let (status, headers, body) = keeper.send_raw("stream", "GET /close-ok HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), Some("chunked"));
    assert_eq!(decode_chunked(&body).unwrap(), b"whole");

    // 204, 304 and HEAD never get Transfer-Encoding: chunked or a 0 chunk body.
    let (status, headers, body) = keeper.send_raw("stream", "GET /no-content HTTP/1.1\r\n\r\n");
    assert_eq!(status, 204);
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "x-empty"), Some("yes"));
    assert!(body.is_empty());

    let (status, headers, body) = keeper.send_raw("stream", "GET /not-modified HTTP/1.1\r\n\r\n");
    assert_eq!(status, 304);
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "etag"), Some("\"v1\""));
    assert!(body.is_empty());

    let (status, headers, body) = keeper.send_raw("stream", "HEAD /chunked-head HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "x-head"), Some("1"));
    assert!(body.is_empty());
}

#[test]
fn http_1_0_clients_get_close_delimited_bodies_never_chunked() {
    let upstream = FakeUpstream::start(|mut stream, _| {
        if let Some(req) = read_request(&mut stream) {
            if req.request_line.starts_with("GET /chunked ") {
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 999\r\n\
                      X-Stream: 1\r\n\r\n6\r\nfirst\n\r\n7\r\nsecond\n\r\n0\r\n\r\n",
                );
            } else if req.request_line.starts_with("GET /close ") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\nwhole");
            } else if req.request_line.starts_with("GET /sized ") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
            }
        }
    });
    let route = json!({
        "type": "http", "name": "stream", "secret": "tok",
        "upstream": upstream.url(""), "allow": ["GET /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    // Chunked upstream for an HTTP/1.0 client: decoded and framed by close,
    // no Transfer-Encoding and bogus Content-Length stripped (RFC 9112 6.1).
    let (status, headers, body) = keeper.send_raw("stream", "GET /chunked HTTP/1.0\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "x-stream"), Some("1"));
    assert_eq!(header(&headers, "connection"), Some("close"));
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "content-length"), None);
    assert_eq!(body, b"first\nsecond\n");

    // Close-delimited upstream for an HTTP/1.0 client stays close-delimited.
    let (status, headers, body) = keeper.send_raw("stream", "GET /close HTTP/1.0\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "connection"), Some("close"));
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "content-length"), None);
    assert_eq!(body, b"whole");

    // Content-Length upstream for an HTTP/1.0 client keeps Content-Length.
    let (status, headers, body) = keeper.send_raw("stream", "GET /sized HTTP/1.0\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "connection"), Some("close"));
    assert_eq!(header(&headers, "transfer-encoding"), None);
    assert_eq!(header(&headers, "content-length"), Some("5"));
    assert_eq!(body, b"hello");
}

#[test]
fn redirects_and_error_statuses_pass_through_unchanged() {
    let upstream = FakeUpstream::start(|mut stream, captured| {
        if let Some(req) = read_request(&mut stream) {
            let line = req.request_line.clone();
            captured.lock().unwrap().push(req);
            let resp: &[u8] = if line.starts_with("GET /redir ") {
                b"HTTP/1.1 302 Found\r\nLocation: https://other.example/steal\r\nContent-Length: 5\r\n\r\nmoved"
            } else if line.starts_with("GET /limit ") {
                b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 4\r\n\r\nslow"
            } else {
                b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nboom"
            };
            let _ = stream.write_all(resp);
        }
    });
    let route = json!({
        "type": "http", "name": "api", "secret": "tok",
        "upstream": upstream.url(""), "allow": ["GET /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    let (status, headers, body) = keeper.send_raw("api", "GET /redir HTTP/1.1\r\n\r\n");
    assert_eq!((status, body.as_slice()), (302, b"moved".as_slice()));
    assert_eq!(
        header(&headers, "location"),
        Some("https://other.example/steal")
    );
    assert_eq!(upstream.hits(), 1);

    let (status, headers, body) = keeper.send_raw("api", "GET /limit HTTP/1.1\r\n\r\n");
    assert_eq!((status, body.as_slice()), (429, b"slow".as_slice()));
    assert_eq!(header(&headers, "retry-after"), Some("7"));

    let (status, _, body) = keeper.send_raw("api", "GET /err HTTP/1.1\r\n\r\n");
    assert_eq!((status, body.as_slice()), (500, b"boom".as_slice()));
}

#[test]
fn upstream_closes_early_timeouts_and_missing_secret() {
    let upstream = FakeUpstream::start(|mut stream, _| {
        if let Some(req) = read_request(&mut stream) {
            if req.request_line.starts_with("POST /drop-head ") {
                // Close immediately without writing any response.
            } else if req.request_line.starts_with("GET /drop-body ") {
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nhello");
            } else if req.request_line.starts_with("GET /slow ") {
                thread::sleep(Duration::from_secs(3));
            }
        }
    });
    let routes = vec![
        json!({
            "type": "http", "name": "api", "secret": "tok",
            "upstream": upstream.url(""), "timeout": 1, "allow": ["* /**"],
        }),
        json!({
            "type": "http", "name": "empty", "secret": "missing",
            "upstream": upstream.url(""), "allow": ["* /**"],
        }),
    ];
    let keeper = TestKeeper::start(routes, &[("tok", b"t")]);

    // Close before response head -> 502 upstream_error, logs keeper_request + keeper_write.
    let (status, _, body) = keeper.send_raw(
        "api",
        "POST /drop-head HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi",
    );
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, &body["error"]), (502, &"upstream_error".into()));
    let log = keeper.log();
    assert_eq!(
        (&log[0]["event"], &log[0]["status"]),
        (&json!("keeper_request"), &json!(502))
    );
    assert_eq!(
        (&log[1]["event"], &log[1]["status"]),
        (&json!("keeper_write"), &json!(502))
    );

    // Close mid-body -> client sees truncated body (5 of 100 bytes).
    let (status, headers, body) = keeper.send_raw("api", "GET /drop-body HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-length"), Some("100"));
    assert_eq!(body, b"hello");

    // Upstream timeout -> 504 upstream_timeout.
    let (status, _, body) = keeper.send_raw("api", "GET /slow HTTP/1.1\r\n\r\n");
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!((status, &body["error"]), (504, &"upstream_timeout".into()));

    // Missing/empty secret -> 502 secret_unavailable, logged as keeper_refusal without forwarding.
    let hits_before = upstream.hits();
    let log_before = keeper.log().len();
    let (status, _, body) = keeper.send_raw(
        "empty",
        "POST /any HTTP/1.1\r\nContent-Length: 4\r\n\r\ndata",
    );
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (status, &body["error"]),
        (502, &"secret_unavailable".into())
    );
    assert_eq!(upstream.hits(), hits_before);
    let log = keeper.log();
    assert_eq!(log.len(), log_before + 1, "{log:?}");
    let refusal = &log[log_before];
    assert_eq!(
        (&refusal["event"], &refusal["status"], &refusal["rule"]),
        (
            &json!("keeper_refusal"),
            &json!(502),
            &json!("secret_unavailable")
        )
    );
    assert_eq!(refusal["body_bytes"], 4);

    // Secret update via live map takes effect on the next request.
    keeper
        .secrets
        .write()
        .unwrap()
        .insert("missing".into(), b"fresh".to_vec());
    let (status, _, _) = keeper.send_raw("empty", "GET /drop-body HTTP/1.1\r\n\r\n");
    assert_eq!(status, 200);
}

#[test]
fn upstream_403_head_delete_and_run_tag_logging() {
    let upstream = FakeUpstream::start(|mut stream, captured| {
        if let Some(req) = read_request(&mut stream) {
            let line = req.request_line.clone();
            captured.lock().unwrap().push(req);
            let resp: &[u8] = if line.starts_with("GET /forbid ") {
                b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: 4\r\n\r\nnope"
            } else if line.starts_with("HEAD /info ") {
                b"HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n"
            } else {
                b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok"
            };
            let _ = stream.write_all(resp);
        }
    });
    let route = json!({
        "type": "http", "name": "api", "secret": "tok",
        "upstream": upstream.url(""), "allow": ["* /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    let run_body = r#"{"run":"job-42"}"#;
    let run_req = format!(
        "POST /keeper/run HTTP/1.1\r\nContent-Length: {}\r\n\r\n{run_body}",
        run_body.len()
    );
    assert_eq!(keeper.send_raw("api", &run_req).0, 200);

    // Upstream 403 passes through as keeper_request, not keeper_refusal.
    let (status, _, body) = keeper.send_raw("api", "GET /forbid HTTP/1.1\r\n\r\n");
    assert_eq!((status, body.as_slice()), (403, b"nope".as_slice()));

    // HEAD forwards without a body and logs only keeper_request (no keeper_write).
    let (status, headers, body) = keeper.send_raw("api", "HEAD /info HTTP/1.1\r\n\r\n");
    assert_eq!((status, body.as_slice()), (200, b"".as_slice()));
    assert_eq!(header(&headers, "content-length"), Some("42"));

    // DELETE with a request body forwards it and logs both keeper_request and keeper_write.
    let (status, _, body) = keeper.send_raw(
        "api",
        "DELETE /item HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody",
    );
    assert_eq!((status, body.as_slice()), (200, b"ok".as_slice()));
    assert_eq!(upstream.take_captured().last().unwrap().body, b"body");

    let log = keeper.log();
    let events: Vec<_> = log
        .iter()
        .map(|l| {
            (
                l["event"].as_str().unwrap(),
                l["status"].as_u64(),
                l["run"].as_str(),
            )
        })
        .collect();
    assert_eq!(
        events,
        [
            ("keeper_run", None, Some("job-42")),
            ("keeper_request", Some(403), Some("job-42")),
            ("keeper_request", Some(200), Some("job-42")),
            ("keeper_request", Some(200), Some("job-42")),
            ("keeper_write", Some(200), Some("job-42")),
        ]
    );
}

#[test]
fn client_disconnect_mid_stream_keeps_upstream_status_and_single_audit() {
    let (tx, rx) = mpsc::channel::<()>();
    let rx = Arc::new(Mutex::new(rx));
    let upstream = FakeUpstream::start(move |mut stream, _| {
        let _ = read_request(&mut stream);
        let _ = stream
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nfirst\n\r\n");
        let _ = stream.flush();
        let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(5));
        for _ in 0..64 {
            if stream
                .write_all(b"4000\r\n")
                .and_then(|()| stream.write_all(&[b'x'; 16384]))
                .and_then(|()| stream.write_all(b"\r\n"))
                .is_err()
            {
                break;
            }
        }
        let _ = stream.write_all(b"0\r\n\r\n");
    });
    let route = json!({
        "type": "http", "name": "stream", "secret": "tok",
        "upstream": upstream.url(""), "allow": ["POST /**"],
    });
    let keeper = TestKeeper::start(vec![route], &[("tok", b"t")]);

    let mut client = keeper.connect("stream");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"POST /stream HTTP/1.1\r\nContent-Length: 2\r\n\r\nhi")
        .unwrap();
    let mut got = Vec::new();
    let mut buf = [0u8; 256];
    while !got.windows(6).any(|w| w == b"first\n") {
        let n = client.read(&mut buf).unwrap();
        assert!(n > 0);
        got.extend_from_slice(&buf[..n]);
    }
    // Close the client socket while the upstream still has chunks to send.
    drop(client);
    tx.send(()).unwrap();

    // Wait for the handler thread to finish and log the single request + write.
    let end = std::time::Instant::now() + Duration::from_secs(5);
    while keeper.log().len() < 2 {
        assert!(std::time::Instant::now() < end, "log: {:?}", keeper.log());
        thread::sleep(Duration::from_millis(10));
    }
    let log = keeper.log();
    assert_eq!(log.len(), 2, "{log:?}");
    assert_eq!(
        (&log[0]["event"], &log[0]["status"]),
        (&json!("keeper_request"), &json!(200))
    );
    assert_eq!(
        (&log[1]["event"], &log[1]["status"]),
        (&json!("keeper_write"), &json!(200))
    );
}
