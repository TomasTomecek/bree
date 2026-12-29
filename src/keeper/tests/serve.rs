//! The sockets in this process, where a head and a body have one second. The
//! sockets' mode and the signals are tested on the binary (`tests/keeper.rs`).

use std::sync::atomic::AtomicU32;

use super::*;

const PLAIN: &str = r#"{"type":"github","name":"plain","secret":"s"}"#;
const GIT: &str =
    r#"{"type":"git-http","name":"git","secret":"s","upstream":"https://h.example","user":"a"}"#;
const PROXY: &str = r#"{"type":"proxy","name":"proxy","allow":[]}"#;
const HEALTH: &str = "GET /keeper/health HTTP/1.1\r\n\r\n";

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

/// A server with the three routes in a directory of its own.
struct Keeper {
    dir: PathBuf,
    log: Sink,
    server: Option<Server>,
}

impl Keeper {
    fn start() -> Keeper {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (pid, n) = (std::process::id(), NEXT.fetch_add(1, SeqCst));
        let dir = std::env::temp_dir().join(format!("bree-keeper-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let mut keeper = Keeper {
            dir,
            log: Sink::default(),
            server: None,
        };
        keeper.server = Some(keeper.serve().unwrap());
        keeper
    }

    fn serve(&self) -> Result<Server> {
        let route = |r: &str| Route::from_json(serde_json::from_str(r).unwrap()).unwrap();
        let routes = [PLAIN, GIT, PROXY].map(route).to_vec();
        let log = Log(Mutex::new(Box::new(self.log.clone())));
        Server::start(&self.dir, routes, Secrets::default(), Arc::new(log))
    }

    fn connect(&self, name: &str) -> UnixStream {
        UnixStream::connect(self.dir.join(format!("{name}.sock"))).unwrap()
    }

    /// Sends `text` and reads the answer.
    fn ask(&self, name: &str, text: &str) -> (u16, Value) {
        let mut stream = self.connect(name);
        stream.write_all(text.as_bytes()).unwrap();
        answer(&mut stream)
    }

    /// The log's lines without `ts`.
    fn log(&self) -> Vec<Value> {
        let text = String::from_utf8(self.log.0.lock().unwrap().clone()).unwrap();
        let line = |l: &str| {
            let mut line: Value = serde_json::from_str(l).unwrap();
            line.as_object_mut().unwrap().remove("ts").unwrap();
            line
        };
        text.lines().map(line).collect()
    }

    fn agent(&self) -> &Agent {
        &self.server.as_ref().unwrap().agent
    }

    /// Waits until every client is gone and its shares are given back.
    fn idle(&self) {
        let used = |a: &Agent| a.connections.load(SeqCst) + a.bytes.load(SeqCst);
        wait_until(|| used(self.agent()) == 0);
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn wait_until(mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "timed out");
        thread::sleep(Duration::from_millis(5));
    }
}

/// The status and the JSON body, after a check of the headers.
fn answer(stream: &mut UnixStream) -> (u16, Value) {
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").expect(&text);
    let headers = format!(
        "\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close",
        body.len()
    );
    assert!(head.ends_with(&headers), "{text}");
    let status = head.strip_prefix("HTTP/1.1 ").unwrap()[..3].parse();
    (status.unwrap(), serde_json::from_str(body).unwrap())
}

fn run(body: &str) -> String {
    let length = body.len();
    format!("POST /keeper/run HTTP/1.1\r\nContent-Length: {length}\r\n\r\n{body}")
}

#[test]
fn health_on_every_socket_is_not_logged() {
    let keeper = Keeper::start();
    for name in ["plain", "git", "proxy"] {
        assert_eq!(keeper.ask(name, HEALTH), (200, json!({"ok": true})));
    }
    assert_eq!(keeper.log(), Vec::<Value>::new());
}

#[test]
fn a_head_may_come_byte_by_byte() {
    let keeper = Keeper::start();
    let mut stream = keeper.connect("plain");
    for byte in HEALTH.as_bytes() {
        stream.write_all(&[*byte]).unwrap();
        thread::sleep(Duration::from_millis(1));
    }
    assert_eq!(answer(&mut stream).0, 200);
}

#[test]
fn a_request_that_passes_the_rules_is_refused_for_now() {
    let keeper = Keeper::start();
    let text = "POST /a/%41?q=1 HTTP/1.1\r\nContent-Length: 3\r\n\r\nabcGET / HTTP/1.1\r\n\r\n";
    let (status, body) = keeper.ask("plain", text);
    assert_eq!((status, &body["error"]), (403, &"refused".into()));
    assert_eq!(body["rule"], "not_allowed");
    assert_eq!(body["detail"], "this route does not forward yet");
    // One line: what follows the body is not a second request.
    keeper.idle();
    let sha256 = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
    assert_eq!(
        keeper.log(),
        [json!({
            "event": "keeper_refusal", "agent": null, "route": "plain", "run": null,
            "method": "POST", "path": "/a/%41?q=1", "status": 403, "rule": "not_allowed",
            "body_bytes": 3, "body_sha256": sha256,
        })]
    );
    // These two hold no body in memory, so the log has none.
    for (name, text) in [
        (
            "git",
            "POST /a HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
        ),
        (
            "git",
            "POST /a HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n",
        ),
        ("proxy", "CONNECT h.example:443 HTTP/1.1\r\n\r\ntunnel"),
    ] {
        let (status, body) = keeper.ask(name, text);
        assert_eq!((status, &body["rule"]), (403, &"not_allowed".into()));
        let line = keeper.log().pop().unwrap();
        assert_eq!(
            (&line["route"], &line["body_bytes"]),
            (&name.into(), &Value::Null)
        );
    }
}

#[test]
fn a_refusal_names_its_rule_and_what_was_read() {
    let keeper = Keeper::start();
    let long = format!("GET /{}/../a HTTP/1.1\r\n\r\n", "é".repeat(400));
    for (text, status, rule, method) in [
        (
            "GET /%2e HTTP/1.1\r\n\r\n",
            403,
            "encoded_dot",
            json!("GET"),
        ),
        (
            "CONNECT h:1 HTTP/1.1\r\n\r\n",
            403,
            "method_connect",
            json!("CONNECT"),
        ),
        ("\x16\x03\x01", 400, "bad_request", Value::Null),
        (&long, 403, "dot_segment", json!("GET")),
        (
            "POST / HTTP/1.1\r\nContent-Length: 33554433\r\n\r\n",
            413,
            "too_large",
            json!("POST"),
        ),
        (
            "POST / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n",
            411,
            "length_required",
            json!("POST"),
        ),
    ] {
        let (got, body) = keeper.ask("plain", text);
        assert_eq!(got, status, "{body}");
        let error = if status == 403 { "refused" } else { rule };
        assert_eq!(body["error"], error, "{body}");
        assert_eq!(body.get("rule").is_some(), status == 403, "{body}");
        assert!(!body["detail"].as_str().unwrap().is_empty(), "{body}");
        let line = keeper.log().pop().unwrap();
        assert_eq!((&line["rule"], &line["method"]), (&rule.into(), &method));
        assert_eq!(line["status"], status);
        assert_eq!(line["path"].is_null(), method.is_null());
        assert_eq!(line["body_bytes"], Value::Null);
        assert!(line["path"].as_str().unwrap_or("").chars().count() <= 300);
    }
}

#[test]
fn a_refused_head_request_gets_no_body() {
    let keeper = Keeper::start();
    let mut stream = keeper.connect("plain");
    stream.write_all(b"HEAD /a HTTP/1.1\r\n\r\n").unwrap();
    let mut text = String::new();
    stream.read_to_string(&mut text).unwrap();
    assert!(text.starts_with("HTTP/1.1 403 "), "{text}");
    assert!(text.ends_with("Connection: close\r\n\r\n"), "{text}");
}

/// The answer comes before the body, and a client that sends all of it before
/// it reads still gets the answer.
#[test]
fn a_body_over_the_limit_is_refused_and_drained() {
    let keeper = Keeper::start();
    let mut stream = keeper.connect("plain");
    let size = 32 * 1024 * 1024 + 1;
    let head = format!("POST / HTTP/1.1\r\nContent-Length: {size}\r\n\r\n");
    stream.write_all(head.as_bytes()).unwrap();
    stream.write_all(&vec![0; 4 * 1024 * 1024]).unwrap();
    assert_eq!(answer(&mut stream).0, 413);
}

#[test]
fn the_run_tag_is_shared_by_the_sockets() {
    let keeper = Keeper::start();
    let tag = "a.B_1:-".repeat(18) + "xx";
    assert_eq!(tag.len(), 128);
    let body = json!({"run": tag}).to_string();
    let ok = json!({"ok": true, "run": tag});
    assert_eq!(keeper.ask("git", &run(&body)), (200, ok));
    keeper.ask("plain", "GET /a HTTP/1.1\r\n\r\n");
    for bad in [
        "",
        "{",
        "[]",
        "{}",
        r#"{"run":1}"#,
        r#"{"run":""}"#,
        r#"{"run":"a b"}"#,
        r#"{"run":"é"}"#,
        &json!({"run": tag.clone() + "x"}).to_string(),
    ] {
        let (status, body) = keeper.ask("proxy", &run(bad));
        assert_eq!(
            (status, &body["error"]),
            (400, &"bad_request".into()),
            "{bad}"
        );
    }
    let cleared = keeper.ask("proxy", &run(r#"{"run":null}"#));
    assert_eq!(cleared, (200, json!({"ok": true, "run": null})));
    let log = keeper.log();
    assert_eq!(
        log[0],
        json!({"event": "keeper_run", "agent": null, "route": "git", "run": tag, "previous": null})
    );
    assert!(log[1..11].iter().all(|l| l["event"] == "keeper_refusal"));
    assert!(log[1..11].iter().all(|l| l["run"] == *tag));
    assert_eq!(
        log[11],
        json!({"event": "keeper_run", "agent": null, "route": "proxy", "run": null, "previous": tag})
    );
    assert_eq!(log.len(), 12);
}

#[test]
fn late_and_broken_requests() {
    let keeper = Keeper::start();
    let start = Instant::now();
    // Nothing, half a head and half a body, all left open.
    let mut silent = keeper.connect("plain");
    let mut head = keeper.connect("plain");
    head.write_all(b"GET / HT").unwrap();
    let mut body = keeper.connect("plain");
    body.write_all(b"POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab")
        .unwrap();
    // A byte now and then does not buy more time.
    let mut slow = keeper.connect("plain");
    let mut sender = slow.try_clone().unwrap();
    thread::spawn(move || {
        while sender.write_all(b"G").is_ok() {
            thread::sleep(Duration::from_millis(100));
        }
    });
    assert_eq!(answer(&mut silent).0, 400);
    assert_eq!(answer(&mut head).0, 400);
    let (status, late) = answer(&mut body);
    assert_eq!((status, &late["error"]), (408, &"body_timeout".into()));
    let mut text = String::new();
    let _ = slow.read_to_string(&mut text);
    assert!(text.starts_with("HTTP/1.1 400 "), "{text}");
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(start.elapsed() < Duration::from_secs(10));
    // The same, but the client ends its side.
    for (text, status) in [
        ("GET / HT", 400),
        ("POST / HTTP/1.1\r\nContent-Length: 5\r\n\r\nab", 400),
    ] {
        let mut stream = keeper.connect("plain");
        stream.write_all(text.as_bytes()).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        assert_eq!(answer(&mut stream).0, status, "{text}");
    }
    // No request at all is no refusal.
    keeper.idle();
    let lines = keeper.log().len();
    let mut stream = keeper.connect("plain");
    stream.shutdown(Shutdown::Write).unwrap();
    assert_eq!(stream.read(&mut [0; 10]).unwrap(), 0);
    assert_eq!(keeper.log().len(), lines);
}

/// The limit holds over all sockets together, for the health request too, and
/// ends when a client leaves.
#[test]
fn at_most_64_connections() {
    let keeper = Keeper::start();
    let mut held: Vec<_> = (0..64)
        .map(|i| keeper.connect(["plain", "git", "proxy"][i % 3]))
        .collect();
    wait_until(|| keeper.agent().connections.load(SeqCst) == 64);
    let mut stream = keeper.connect("plain");
    let (status, body) = answer(&mut stream);
    assert_eq!(
        (status, &body["error"]),
        (503, &"too_many_connections".into())
    );
    let line = keeper.log().pop().unwrap();
    assert_eq!(line["rule"], "too_many_connections");
    assert_eq!(
        (&line["method"], &line["path"]),
        (&Value::Null, &Value::Null)
    );
    held.pop();
    wait_until(|| keeper.agent().connections.load(SeqCst) == 63);
    assert_eq!(keeper.ask("proxy", HEALTH).0, 200);
}

#[test]
fn at_most_64_mib_of_bodies() {
    let keeper = Keeper::start();
    let post = |length: usize| format!("POST / HTTP/1.1\r\nContent-Length: {length}\r\n\r\n");
    let max = 32 * 1024 * 1024;
    let mut held = Vec::new();
    for _ in 0..2 {
        let mut stream = keeper.connect("plain");
        stream.write_all(post(max).as_bytes()).unwrap();
        held.push(stream);
    }
    wait_until(|| keeper.agent().bytes.load(SeqCst) == 2 * max);
    let (status, body) = keeper.ask("plain", &(post(1) + "a"));
    assert_eq!((status, &body["error"]), (503, &"too_many_bytes".into()));
    assert_eq!(keeper.log().pop().unwrap()["body_bytes"], Value::Null);
    // An empty body still fits, and so does another one once these are gone.
    assert_eq!(keeper.ask("plain", &post(0)).0, 403);
    drop(held);
    keeper.idle();
    assert_eq!(keeper.ask("plain", &(post(1) + "a")).0, 403);
}

#[test]
fn a_stale_socket_is_replaced_and_another_file_is_not() {
    let mut keeper = Keeper::start();
    // A dead keeper: its socket files are there and nobody listens.
    keeper.server = None;
    let path = keeper.dir.join("plain.sock");
    std::fs::remove_file(&path).unwrap();
    drop(UnixListener::bind(&path).unwrap());
    assert!(UnixStream::connect(&path).is_err());
    keeper.server = Some(keeper.serve().unwrap());
    assert_eq!(keeper.ask("plain", HEALTH).0, 200);
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, "mine").unwrap();
    let e = keeper.serve().err().unwrap().to_string();
    assert!(
        e.starts_with("keeper: ") && e.contains("plain.sock: "),
        "{e}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), b"mine");
}

#[test]
fn stop_removes_the_sockets_and_lets_a_request_finish() {
    let mut keeper = Keeper::start();
    let mut stream = keeper.connect("plain");
    stream
        .write_all(b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\na")
        .unwrap();
    wait_until(|| keeper.agent().bytes.load(SeqCst) == 2);
    let server = keeper.server.take().unwrap();
    let stopping = thread::spawn(move || server.stop(Duration::from_secs(5)));
    wait_until(|| std::fs::read_dir(&keeper.dir).unwrap().next().is_none());
    assert!(!stopping.is_finished());
    stream.write_all(b"b").unwrap();
    assert_eq!(answer(&mut stream).0, 403);
    drop(stream);
    stopping.join().unwrap();
}

#[test]
fn stop_does_not_wait_longer_than_the_grace() {
    let mut keeper = Keeper::start();
    let _stream = keeper.connect("plain");
    wait_until(|| keeper.agent().connections.load(SeqCst) == 1);
    let start = Instant::now();
    keeper
        .server
        .take()
        .unwrap()
        .stop(Duration::from_millis(100));
    assert!(start.elapsed() < Duration::from_millis(900));
}

#[test]
fn the_peer_is_checked_by_its_uid() {
    let (a, _b) = UnixStream::pair().unwrap();
    assert!(is_own(&a));
}

#[test]
fn http_route_enforces_policy_and_checks_live_secret() {
    let dir = std::env::temp_dir().join(format!("bree-keeper-pol-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let route = Route::from_json(
        serde_json::from_str(
            r#"{"type":"http","name":"api","secret":"tok","upstream":"http://127.0.0.1:1","allow":["GET /v1/**"],"deny":["* /v1/admin/**"]}"#,
        )
        .unwrap(),
    )
    .unwrap();
    let secrets: Secrets = Arc::default();
    let log = Sink::default();
    let server = Server::start(
        &dir,
        vec![route],
        Arc::clone(&secrets),
        Arc::new(Log(Mutex::new(Box::new(log)))),
    )
    .unwrap();
    let ask = |req: &str| {
        let mut s = UnixStream::connect(dir.join("api.sock")).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        answer(&mut s)
    };
    let (st, body) = ask("POST /v1/items HTTP/1.1\r\n\r\n");
    assert_eq!((st, &body["rule"]), (403, &"not_allowed".into()));
    assert_eq!(body["detail"], "not allowed by route policy");
    let (st, body) = ask("GET /v1/ADMIN/x HTTP/1.1\r\n\r\n");
    assert_eq!((st, &body["rule"]), (403, &"denied".into()));
    let (st, body) = ask("GET /v1/items HTTP/1.1\r\n\r\n");
    assert_eq!((st, &body["error"]), (502, &"secret_unavailable".into()));
    secrets
        .write()
        .unwrap()
        .insert("tok".into(), b"val".to_vec());
    let (st, body) = ask("GET /v1/items HTTP/1.1\r\n\r\n");
    assert_eq!((st, &body["error"]), (502, &"upstream_error".into()));
    server.stop(Duration::from_secs(1));
    let _ = std::fs::remove_dir_all(&dir);
}
