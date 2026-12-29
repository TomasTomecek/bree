//! `bree keeper` (docs/design.md, "The keeper"): the process that holds a run's
//! secrets outside the agent's container. This is per-run mode with its
//! sockets, the request rules and the generic `http` route.

mod http;
mod log;
mod protocol;
mod request;
pub mod route;
mod serve;

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::process::ExitCode;
use std::sync::{Arc, Mutex, PoisonError, RwLock, mpsc};
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};

use crate::error::{Error, Result};
use log::Log;
use protocol::{Session, Stop};
use route::Route;
use serve::Server;

/// Live secret values in memory, updated by `refresh` records on stdin.
pub type Secrets = Arc<RwLock<BTreeMap<String, Vec<u8>>>>;

enum Event {
    /// `ready`: every route and secret is there.
    Ready(Vec<Route>),
    /// The keeper ends: its last event with the fields, and the exit status.
    End(&'static str, Value, ExitCode),
}

/// Runs the keeper, with the routes' sockets in `dir`, until stdin ends or a
/// signal comes.
pub fn run(dir: &Path) -> Result<ExitCode> {
    if !dir.is_dir() {
        let dir = dir.display();
        return Err(Error::new(format!("keeper: {dir} is not a directory")));
    }
    let log = Arc::new(Log(Mutex::new(Box::new(io::stderr()))));
    let secrets: Secrets = Arc::default();
    // A socket gets mode 0777 without these bits, so 0600.
    // SAFETY: umask cannot fail, and no other thread runs yet.
    unsafe { libc::umask(0o177) };
    let (events, received) = mpsc::channel();
    // The signals first: the threads after it inherit the blocked mask.
    watch_signals(events.clone());
    let shared = Arc::clone(&secrets);
    thread::spawn(move || read_stdin(&events, &shared));
    let mut server = None;
    loop {
        match received.recv().expect("the signal thread is there") {
            Event::Ready(routes) => {
                let names: Vec<_> = routes.iter().map(|r| r.name.clone()).collect();
                server = Some(Server::start(
                    dir,
                    routes,
                    Arc::clone(&secrets),
                    Arc::clone(&log),
                )?);
                log.event("keeper_start", json!({"routes": names}));
            }
            Event::End(event, fields, status) => {
                if let Some(server) = server {
                    server.stop(Duration::from_secs(5));
                }
                log.event(event, fields);
                return Ok(status);
            }
        }
    }
}

fn read_stdin(events: &mpsc::Sender<Event>, secrets: &Secrets) {
    let mut session = Session::new(io::stdin().lock());
    let mut result = session.read_config();
    if result.is_ok() {
        sync_secrets(secrets, &session.secrets);
        let _ = events.send(Event::Ready(session.routes.clone()));
    }
    while result.is_ok() {
        result = session.read_record();
        if result.is_ok() {
            sync_secrets(secrets, &session.secrets);
        }
    }
    let _ = events.send(if let Err(Stop::Bad(reason)) = result {
        let fields = json!({"reason": reason, "record": session.record, "kind": session.kind});
        Event::End("keeper_protocol", fields, crate::EXIT_USAGE.into())
    } else {
        stopped("eof")
    });
}

fn sync_secrets(shared: &Secrets, source: &BTreeMap<String, Option<Vec<u8>>>) {
    let mut map = shared.write().unwrap_or_else(PoisonError::into_inner);
    map.extend(
        source
            .iter()
            .filter_map(|(k, v)| v.clone().map(|v| (k.clone(), v))),
    );
}

fn stopped(reason: &str) -> Event {
    Event::End("keeper_stop", json!({"reason": reason}), ExitCode::SUCCESS)
}

/// Blocks SIGTERM, SIGINT and SIGHUP in this thread and those it starts later, and
/// waits for the first of them in a thread of its own.
fn watch_signals(events: mpsc::Sender<Event>) {
    // SAFETY: sigset_t may be all zero, and `set` outlives the pointers to it.
    let set = unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&raw mut set);
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&raw mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut());
        set
    };
    thread::spawn(move || {
        let mut signal = 0;
        // SAFETY: both pointers are to locals.
        unsafe { libc::sigwait(&raw const set, &raw mut signal) };
        let _ = events.send(stopped("signal"));
    });
}
