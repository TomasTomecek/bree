//! `bree keeper --dir DIR` through the built binary: records on stdin, the log
//! on stderr, the sockets' files, the signals and the exit status.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const CONFIG: &str = "bree-keeper 1\n\
    route github 47\n\
    {\"type\":\"github\",\"name\":\"github\",\"secret\":\"gh\"}\n\
    secret gh 10\n\
    ghp_abc123\n\
    ready - 0\n\
    \n";

/// An empty directory, removed on drop.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Dir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let (pid, n) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(format!("bree-keeper-bin-{pid}-{n}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        Dir(dir)
    }

    fn is_empty(&self) -> bool {
        std::fs::read_dir(&self.0).unwrap().next().is_none()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn keeper(dir: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bree"));
    cmd.args(["keeper", "--dir"])
        .arg(dir)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

/// Runs the keeper on `input` and closes its stdin.
fn run(input: &str) -> Output {
    let dir = Dir::new();
    let mut child = keeper(&dir.0).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input.as_bytes()).unwrap();
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(dir.is_empty(), "a socket is left");
    output
}

/// A keeper on `CONFIG` that has logged its first line.
fn started(dir: &Dir) -> (Child, BufReader<std::process::ChildStderr>) {
    let mut child = keeper(&dir.0).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(CONFIG.as_bytes()).unwrap();
    let mut first = String::new();
    stderr.read_line(&mut first).unwrap();
    let want = json!({"event": "keeper_start", "routes": ["github"]});
    assert_eq!(log(&first), [want]);
    (child, stderr)
}

/// The status of a health request on the `github` socket.
fn health(dir: &Dir) -> String {
    let mut stream = UnixStream::connect(dir.0.join("github.sock")).unwrap();
    stream
        .write_all(b"GET /keeper/health HTTP/1.1\r\n\r\n")
        .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer
}

/// The log's lines without `ts`, whose form is checked here.
fn log(stderr: &str) -> Vec<Value> {
    let line = |l: &str| {
        let mut v: Value = serde_json::from_str(l).unwrap_or_else(|e| panic!("{l}: {e}"));
        let ts = v.as_object_mut().unwrap().remove("ts").unwrap();
        let ts = ts.as_str().unwrap();
        assert!(ts.len() == 20 && ts.ends_with('Z'), "{ts}");
        v
    };
    stderr.lines().map(line).collect()
}

fn stderr(o: &Output) -> String {
    String::from_utf8(o.stderr.clone()).unwrap()
}

#[test]
fn it_serves_from_ready_until_stdin_closes() {
    let dir = Dir::new();
    let (mut child, mut stderr) = started(&dir);
    let socket = dir.0.join("github.sock").symlink_metadata().unwrap();
    assert!(socket.file_type().is_socket());
    assert_eq!(socket.permissions().mode() & 0o7777, 0o600);
    assert!(health(&dir).ends_with("\r\n\r\n{\"ok\":true}"));
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"refresh gh 10\nghp_def456\n").unwrap();
    assert!(health(&dir).starts_with("HTTP/1.1 200 "));
    drop(stdin);
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert_eq!(
        log(&rest),
        [json!({"event": "keeper_stop", "reason": "eof"})]
    );
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(dir.is_empty());
}

#[test]
fn http_route_uses_live_secrets_from_stdin() {
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen);
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut auth = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if line.to_ascii_lowercase().starts_with("authorization:") {
                    auth = line.trim().to_string();
                }
            }
            seen_bg.lock().unwrap().push(auth);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
        }
    });

    let dir = Dir::new();
    let route = format!(
        r#"{{"type":"http","name":"api","secret":"tok","upstream":"http://{addr}","allow":["GET /v1/**"],"deny":["* /v1/admin/**"]}}"#
    );
    let config = format!(
        "bree-keeper 1\nroute api {}\n{route}\nsecret tok 10\nold_secret\nready - 0\n\n",
        route.len()
    );
    let mut child = keeper(&dir.0).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(config.as_bytes()).unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    stderr.read_line(&mut line).unwrap();
    assert_eq!(
        log(&line),
        [json!({"event": "keeper_start", "routes": ["api"]})]
    );

    let send = |req: &str| -> (String, String) {
        let mut stream = UnixStream::connect(dir.0.join("api.sock")).unwrap();
        stream.write_all(req.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").expect(&raw);
        (head.lines().next().unwrap().to_string(), body.to_string())
    };
    let mut ask = |req: &str| -> (String, String, Value) {
        let (status, body) = send(req);
        let mut log_line = String::new();
        stderr.read_line(&mut log_line).unwrap();
        (status, body, log(&log_line).pop().unwrap())
    };

    // Denied path never reaches the upstream and logs keeper_refusal.
    let (status, body, entry) = ask("GET /v1/admin/x HTTP/1.1\r\n\r\n");
    let json_body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, "HTTP/1.1 403 Forbidden");
    assert_eq!(json_body["rule"], "denied");
    assert_eq!(
        (&entry["event"], &entry["status"], &entry["rule"]),
        (&json!("keeper_refusal"), &json!(403), &json!("denied"))
    );
    assert!(seen.lock().unwrap().is_empty());

    // Allowed path forwards with the initial secret from stdin.
    let (status, body, entry) = ask("GET /v1/items HTTP/1.1\r\n\r\n");
    assert_eq!((status.as_str(), body.as_str()), ("HTTP/1.1 200 OK", "ok"));
    assert_eq!(
        (&entry["event"], &entry["status"]),
        (&json!("keeper_request"), &json!(200))
    );
    assert_eq!(
        seen.lock().unwrap()[0].to_ascii_lowercase(),
        "authorization: bearer old_secret"
    );

    // Clearing the secret via stdin refresh yields 502 secret_unavailable while health stays 200.
    stdin.write_all(b"refresh tok 0\n\n").unwrap();
    stdin.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    let (status, body, entry) = loop {
        let reply = ask("GET /v1/items HTTP/1.1\r\n\r\n");
        if reply.0 == "HTTP/1.1 502 Bad Gateway" {
            break reply;
        }
        assert!(
            Instant::now() < end,
            "refresh to empty secret did not reach server: {reply:?}"
        );
        thread::sleep(Duration::from_millis(5));
    };
    let json_body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(status, "HTTP/1.1 502 Bad Gateway");
    assert_eq!(
        json_body,
        json!({"error": "secret_unavailable", "detail": "the secret is unavailable"})
    );
    assert_eq!(
        (&entry["event"], &entry["status"], &entry["rule"]),
        (
            &json!("keeper_refusal"),
            &json!(502),
            &json!("secret_unavailable")
        )
    );
    assert_eq!(
        send("GET /keeper/health HTTP/1.1\r\n\r\n"),
        ("HTTP/1.1 200 OK".into(), r#"{"ok":true}"#.into())
    );

    // Restoring the secret via stdin refresh forwards with the new value.
    stdin.write_all(b"refresh tok 10\nnew_secret\n").unwrap();
    stdin.flush().unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = ask("GET /v1/items HTTP/1.1\r\n\r\n");
        if reply.0 == "HTTP/1.1 200 OK" {
            assert_eq!(reply.1, "ok");
            break;
        }
        assert!(
            Instant::now() < end,
            "refresh to non-empty secret did not reach server: {reply:?}"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        seen.lock().unwrap().last().unwrap().to_ascii_lowercase(),
        "authorization: bearer new_secret"
    );

    drop(stdin);
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    assert!(
        !rest.contains("old_secret") && !rest.contains("new_secret"),
        "{rest}"
    );
    assert_eq!(
        log(&rest),
        [json!({"event": "keeper_stop", "reason": "eof"})]
    );
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert!(dir.is_empty());
}

#[test]
fn a_signal_ends_it_like_eof() {
    for signal in ["TERM", "INT", "HUP"] {
        let dir = Dir::new();
        let (mut child, mut stderr) = started(&dir);
        let kill = format!("kill -s {signal} {}", child.id());
        let status = Command::new("sh").args(["-c", &kill]).status();
        assert!(status.unwrap().success());
        let mut rest = String::new();
        stderr.read_to_string(&mut rest).unwrap();
        assert_eq!(
            log(&rest),
            [json!({"event": "keeper_stop", "reason": "signal"})],
            "{signal}"
        );
        assert_eq!(child.wait().unwrap().code(), Some(0), "{signal}");
        assert!(dir.is_empty(), "{signal}");
    }
}

/// `SIGKILL` leaves the socket behind, and the next keeper replaces it.
#[test]
fn a_killed_keepers_socket_is_replaced() {
    let dir = Dir::new();
    let (mut child, _stderr) = started(&dir);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(!dir.is_empty());
    let (mut child, _stderr) = started(&dir);
    assert!(health(&dir).starts_with("HTTP/1.1 200 "));
    child.kill().unwrap();
    child.wait().unwrap();
}

#[test]
fn a_socket_it_cannot_bind_is_an_error() {
    let dir = Dir::new();
    std::fs::write(dir.0.join("github.sock"), "a file").unwrap();
    let mut child = keeper(&dir.0).spawn().unwrap();
    let stdin = child.stdin.as_mut().unwrap();
    stdin.write_all(CONFIG.as_bytes()).unwrap();
    // It ends by itself: stdin is still open.
    assert_eq!(child.wait().unwrap().code(), Some(2));
    let mut text = String::new();
    child.stderr.unwrap().read_to_string(&mut text).unwrap();
    assert!(text.starts_with("bree: keeper: ") && text.contains("github.sock"));
}

#[test]
fn stdin_that_closes_before_ready_is_a_clean_end() {
    for end in [0, 5, 20, CONFIG.len() - 1] {
        let o = run(&CONFIG[..end]);
        assert_eq!(o.status.code(), Some(0), "{end}: {}", stderr(&o));
        assert_eq!(log(&stderr(&o)).len(), 1, "{end}");
        assert_eq!(log(&stderr(&o))[0]["event"], "keeper_stop", "{end}");
    }
}

/// The reason, record and kind are logged, and no byte of a body or of a
/// header that did not parse.
#[test]
fn a_broken_protocol_exits_2_and_logs_no_input() {
    let bad_route = CONFIG.replace("\"type\":\"github\"", "\"ghp_\":\"github\"");
    for (input, reason, record, kind) in [
        ("ghp_abc123\n".to_string(), "bad_version", 0, Value::Null),
        (bad_route, "bad_route", 1, "route".into()),
        // The body is one byte longer than LENGTH says.
        (
            CONFIG.replace("secret gh 10", "secret gh 9"),
            "missing_newline",
            2,
            "secret".into(),
        ),
        // The secret's rest is where the next header should be.
        (
            CONFIG.replace("ghp_abc123", "123456789\nghp_abc123"),
            "missing_newline",
            2,
            "secret".into(),
        ),
        (
            CONFIG.replace("ghp_abc123", "1234567890\nghp_abc123 a 1"),
            "unknown_kind",
            3,
            Value::Null,
        ),
        (
            format!("{CONFIG}refresh ghp_x 0\n\n"),
            "bad_header",
            4,
            "refresh".into(),
        ),
    ] {
        let o = run(&input);
        let text = stderr(&o);
        assert_eq!(o.status.code(), Some(2), "{input}: {text}");
        let want = json!({
            "event": "keeper_protocol", "reason": reason, "record": record, "kind": kind,
        });
        assert_eq!(log(&text).last(), Some(&want), "{input}");
        assert!(!text.contains("ghp_"), "{text}");
        assert!(o.stdout.is_empty());
    }
}

#[test]
fn the_directory_must_exist() {
    let o = keeper(Path::new("/nonexistent")).output().unwrap();
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(
        stderr(&o),
        "bree: keeper: /nonexistent is not a directory\n"
    );
}

#[test]
fn help_lists_it_under_internal_commands() {
    let o = Command::new(env!("CARGO_BIN_EXE_bree"))
        .arg("--help")
        .output()
        .unwrap();
    let help = String::from_utf8(o.stdout).unwrap();
    let (commands, internal) = help.split_once("Internal commands:").unwrap();
    assert!(!commands.contains("keeper"), "{help}");
    assert!(internal.contains("\n  keeper  "), "{help}");
}
