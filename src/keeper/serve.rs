//! The keeper's HTTP sockets (docs/design.md, "The socket directory" and
//! "Request rules"): one per route, one request per connection, and the limits
//! that all sockets of one agent share.

use std::io::{ErrorKind, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use libc::{SO_PEERCRED, SOL_SOCKET};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::Secrets;
use super::http::{forward, load_system_certs};
use super::log::Log;
use super::request::{Ask, Head, Refusal, bad_request, decode_path, parse, refused};
use super::route::{Kind, Route, check_policy};
use crate::error::{Error, Result};
use crate::render::hex;
use ureq::tls::Certificate;

/// The limits per agent: open connections, and bytes of request bodies in memory.
const MAX_CONNECTIONS: usize = 64;
const MAX_BYTES: usize = 64 * 1024 * 1024;
/// How long a head may take from the connection on, and a body from its head.
const HEAD_TIME: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });
const BODY_TIME: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

const LATE_HEAD: Refusal = bad_request("the head did not arrive in time");
const LATE_BODY: Refusal = Refusal(408, "body_timeout", "the body did not arrive in time");
const TOO_MANY_BYTES: Refusal = Refusal(503, "too_many_bytes", "too many bodies in memory");
const TOO_MANY: Refusal = Refusal(503, "too_many_connections", "too many open connections");

type Answer<T> = std::result::Result<T, Refusal>;

/// What all sockets of one agent share. `run` is the run tag.
struct Agent {
    log: Arc<Log>,
    secrets: Secrets,
    roots: Arc<Vec<Certificate<'static>>>,
    run: Mutex<Option<String>>,
    connections: Arc<AtomicUsize>,
    bytes: Arc<AtomicUsize>,
    stopping: AtomicBool,
}

/// A part of a limit, given back on drop.
struct Share(Arc<AtomicUsize>, usize);

impl Share {
    fn take(used: &Arc<AtomicUsize>, count: usize, max: usize) -> Option<Share> {
        let share = Share(Arc::clone(used), count);
        (used.fetch_add(count, SeqCst) + count <= max).then_some(share)
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, SeqCst);
    }
}

/// The running sockets.
pub struct Server {
    agent: Arc<Agent>,
    sockets: Vec<PathBuf>,
}

impl Server {
    /// Binds `DIR/<name>.sock` for every route, then serves them. The caller's
    /// umask decides the sockets' mode.
    pub fn start(
        dir: &Path,
        routes: Vec<Route>,
        secrets: Secrets,
        log: Arc<Log>,
    ) -> Result<Server> {
        let agent = Arc::new(Agent {
            log,
            secrets,
            roots: load_system_certs()?,
            run: Mutex::default(),
            connections: Arc::default(),
            bytes: Arc::default(),
            stopping: AtomicBool::default(),
        });
        let sockets = Vec::new();
        let mut server = Server { agent, sockets };
        let mut listeners = Vec::new();
        for route in routes {
            let path = dir.join(format!("{}.sock", route.name));
            // A dead keeper leaves its sockets behind.
            let old = path.symlink_metadata();
            if old.is_ok_and(|m| m.file_type().is_socket()) {
                let _ = std::fs::remove_file(&path);
            }
            let listener = UnixListener::bind(&path)
                .map_err(|e| Error::new(format!("keeper: {}: {e}", path.display())))?;
            listeners.push((listener, route));
            server.sockets.push(path);
        }
        for (listener, route) in listeners {
            let agent = Arc::clone(&server.agent);
            thread::spawn(move || accept(&listener, &Arc::new(route), &agent));
        }
        Ok(server)
    }

    /// Stops accepting, removes the sockets and gives open connections up to
    /// `grace` to finish.
    pub fn stop(self, grace: Duration) {
        self.agent.stopping.store(true, SeqCst);
        for path in &self.sockets {
            let _ = std::fs::remove_file(path);
        }
        let end = Instant::now() + grace;
        while self.agent.connections.load(SeqCst) > 0 && Instant::now() < end {
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn accept(listener: &UnixListener, route: &Arc<Route>, agent: &Arc<Agent>) {
    for stream in listener.incoming() {
        if agent.stopping.load(SeqCst) {
            return;
        }
        let Ok(stream) = stream else {
            // Out of file descriptors, say: let some connections end.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        if !is_own(&stream) {
            continue;
        }
        let mut client = Client {
            agent: Arc::clone(agent),
            route: Arc::clone(route),
            stream,
            head: None,
            body: None,
            drain: true,
            shares: Vec::new(),
        };
        if let Some(share) = Share::take(&agent.connections, 1, MAX_CONNECTIONS) {
            client.shares.push(share);
            // Without a thread, dropping the client closes its connection.
            let _ = thread::Builder::new().spawn(move || client.serve());
        } else {
            client.refuse(TOO_MANY);
        }
    }
}

/// Whether the process that connected runs as the keeper's user.
fn is_own(stream: &UnixStream) -> bool {
    let fd = stream.as_raw_fd();
    // SAFETY: a ucred may be all zero, and both pointers are to locals that
    // outlive the call, with `size` the size of `cred`. geteuid cannot fail.
    unsafe {
        let mut cred: libc::ucred = std::mem::zeroed();
        let mut size = size_of::<libc::ucred>() as libc::socklen_t;
        let out = (&raw mut cred).cast();
        let status = libc::getsockopt(fd, SOL_SOCKET, SO_PEERCRED, out, &raw mut size);
        status == 0 && cred.uid == libc::geteuid()
    }
}

/// One connection, with what was read of its request.
struct Client {
    agent: Arc<Agent>,
    route: Arc<Route>,
    stream: UnixStream,
    head: Option<Head>,
    body: Option<Vec<u8>>,
    drain: bool,
    /// What this client takes of the agent's limits.
    shares: Vec<Share>,
}

impl Client {
    fn serve(mut self) {
        match self.answer() {
            Ok(None) if !self.drain => return,
            Ok(None) => {}
            Ok(Some(answer)) => self.respond(200, &answer),
            Err(refusal) => self.refuse(refusal),
        }
        // Closing with unread bytes resets the connection, and a client that is
        // still sending would not see the answer.
        let end = Instant::now() + Duration::from_secs(1);
        while matches!(
            self.read(&mut Vec::new(), usize::MAX, end, LATE_BODY),
            Ok(1..)
        ) {}
    }

    /// Appends up to `max` bytes to `buf` and returns how many; 0 is the end of
    /// the connection. `late` is the error when nothing came until `end`.
    fn read(&self, buf: &mut Vec<u8>, max: usize, end: Instant, late: Refusal) -> Answer<usize> {
        let mut chunk = [0; 8192];
        let max = max.min(chunk.len());
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() || self.stream.set_read_timeout(Some(left)).is_err() {
            return Err(late);
        }
        let read = match (&self.stream).read(&mut chunk[..max]) {
            Err(e) if e.kind() == ErrorKind::WouldBlock => return Err(late),
            read => read.unwrap_or(0),
        };
        buf.extend_from_slice(&chunk[..read]);
        Ok(read)
    }

    /// Reads one request and applies the request rules and route handler.
    /// `None` means no JSON answer is left to send (empty connection or already
    /// answered by forwarding).
    fn answer(&mut self) -> Answer<Option<Value>> {
        let end = Instant::now() + HEAD_TIME;
        let mut buf = Vec::new();
        let (head, head_length) = loop {
            if self.read(&mut buf, usize::MAX, end, LATE_HEAD)? == 0 {
                let cut = Err(bad_request("the connection ended in the head"));
                if buf.is_empty() {
                    self.drain = false;
                    return Ok(None);
                }
                return cut;
            }
            if let Some(parsed) = parse(&buf)? {
                break parsed;
            }
        };
        let (ask, length) = self.head.insert(head).check(&self.route.kind)?;
        if ask == Ask::Health {
            return Ok(Some(json!({"ok": true})));
        }
        // `git-http` streams its bodies, and what follows a CONNECT is no body.
        let streams = matches!(self.route.kind, Kind::GitHttp { .. } | Kind::Proxy { .. });
        if ask == Ask::Run || !streams {
            let length = length.unwrap_or(0);
            let share = Share::take(&self.agent.bytes, length, MAX_BYTES);
            self.shares.push(share.ok_or(TOO_MANY_BYTES)?);
            let mut body = buf.split_off(head_length);
            body.truncate(length);
            let end = Instant::now() + BODY_TIME;
            while body.len() < length {
                let missing = length - body.len();
                if self.read(&mut body, missing, end, LATE_BODY)? == 0 {
                    return Err(bad_request("the connection ended in the body"));
                }
            }
            self.body = Some(body);
        }
        if ask == Ask::Run {
            return self.set_run().map(Some);
        }
        if let Kind::Http { allow, deny, .. } = &self.route.kind {
            let head = self.head.as_ref().expect("head was parsed");
            let body = self.body.as_deref().unwrap_or_default();
            let decoded = decode_path(&head.target)?;
            check_policy(allow, deny, &head.method, &decoded).map_err(|r| {
                let detail = if r == "denied" {
                    "denied by route policy"
                } else {
                    "not allowed by route policy"
                };
                refused(r, detail)
            })?;
            let secret = self.route.secret.as_deref().and_then(|name| {
                self.agent
                    .secrets
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(name)
                    .cloned()
            });
            let out = forward(
                &self.route,
                &self.agent.roots,
                head,
                body,
                secret.as_deref(),
                &self.stream,
            )?;
            let path: String = decoded.chars().take(300).collect();
            let run = self.run_tag().clone();
            self.agent.log.event(
                "keeper_request",
                json!({
                    "agent": null, "route": self.route.name, "run": run, "method": head.method,
                    "path": path, "status": out.status, "bytes_in": body.len(),
                    "bytes_out": out.bytes_out, "ms": out.ms,
                }),
            );
            if head.method != "GET" && head.method != "HEAD" {
                self.agent.log.event(
                    "keeper_write",
                    json!({
                        "agent": null, "route": self.route.name, "run": run, "method": head.method,
                        "path": path, "status": out.status, "body_bytes": body.len(),
                        "body_sha256": hex(&Sha256::digest(body)),
                    }),
                );
            }
            if let Some(Refusal(status, code, detail)) = out.error {
                self.respond(status, &json!({"error": code, "detail": detail}));
            } else if !out.truncated {
                let _ = self.stream.shutdown(Shutdown::Write);
            }
            self.drain = !out.truncated;
            return Ok(None);
        }
        // The remaining routes' upstreams come in later tasks.
        Err(refused("not_allowed", "this route does not forward yet"))
    }

    fn run_tag(&self) -> MutexGuard<'_, Option<String>> {
        (self.agent.run.lock()).unwrap_or_else(PoisonError::into_inner)
    }

    /// `POST /keeper/run`: sets or clears the run tag of the log lines.
    fn set_run(&self) -> Answer<Value> {
        const BAD: Refusal = bad_request("not {\"run\": TAG}, TAG [A-Za-z0-9._:-]{1,128} or null");
        let ok = |b: u8| b.is_ascii_alphanumeric() || b"._:-".contains(&b);
        let body = self.body.as_deref().unwrap_or_default();
        let body: Value = serde_json::from_slice(body).map_err(|_| BAD)?;
        let run = match body.get("run").ok_or(BAD)? {
            Value::Null => None,
            Value::String(t) if (1..=128).contains(&t.len()) && t.bytes().all(ok) => Some(t),
            _ => return Err(BAD),
        };
        let old = std::mem::replace(&mut *self.run_tag(), run.cloned());
        let fields = json!({"agent": null, "route": self.route.name, "run": run, "previous": old});
        self.agent.log.event("keeper_run", fields);
        Ok(json!({"ok": true, "run": run}))
    }

    fn refuse(&self, Refusal(status, rule, detail): Refusal) {
        let (head, body) = (self.head.as_ref(), self.body.as_ref());
        let path = head.map(|h| h.target.chars().take(300).collect::<String>());
        let fields = json!({
            "agent": null, "route": self.route.name, "run": *self.run_tag(), "method": head.map(|h| &h.method),
            "path": path, "status": status, "rule": rule, "body_bytes": body.map(Vec::len),
            "body_sha256": body.map(|b| hex(&Sha256::digest(b))),
        });
        self.agent.log.event("keeper_refusal", fields);
        let mut answer = json!({"error": rule, "detail": detail});
        if status == 403 {
            answer = json!({"error": "refused", "rule": rule, "detail": detail});
        }
        self.respond(status, &answer);
    }

    fn respond(&self, status: u16, body: &Value) {
        let reason = ureq::http::StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("Error");
        let mut body = body.to_string();
        let length = body.len();
        if self.head.as_ref().is_some_and(|h| h.method == "HEAD") {
            body.clear();
        }
        let text = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
             Content-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        );
        let _ = self.stream.set_write_timeout(Some(Duration::from_secs(1)));
        let _ = (&self.stream).write_all(text.as_bytes());
        let _ = self.stream.shutdown(Shutdown::Write);
    }
}

#[cfg(test)]
#[path = "tests/serve.rs"]
mod tests;
