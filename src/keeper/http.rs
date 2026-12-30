//! Upstream forwarding for the generic `http` route (docs/design.md, "Routes"
//! and "Request rules"): swaps in the route's credential, forwards one request
//! per upstream connection with ureq over system CA roots and streams the
//! response back.

use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ureq::config::AutoHeaderValue;
use ureq::http::{HeaderName, HeaderValue, Method, Request, Uri};
use ureq::tls::{Certificate, RootCerts, TlsConfig};

use super::request::{Head, Refusal, bad_request};
use super::route::{Kind, Route};
use crate::error::{Error, Result};

/// Outcome of forwarding an allowed request.
pub struct Outcome {
    pub status: u16,
    pub bytes_out: u64,
    pub ms: u64,
    pub error: Option<Refusal>,
    pub truncated: bool,
}

/// Loads the system CA certificates for ureq's `RootCerts::Specific`. Fails
/// when none are found so HTTPS never falls back to bundled roots.
pub fn load_system_certs() -> Result<Arc<Vec<Certificate<'static>>>> {
    let loaded = rustls_native_certs::load_native_certs();
    let certs: Vec<_> = loaded
        .certs
        .into_iter()
        .map(|c| Certificate::from_der(c.as_ref()).to_owned())
        .collect();
    if certs.is_empty() {
        let why = loaded
            .errors
            .first()
            .map_or("none found".to_string(), ToString::to_string);
        return Err(Error::new(format!(
            "keeper: cannot load system CA certificates: {why}"
        )));
    }
    Ok(Arc::new(certs))
}

/// Forwards an allowed `http` request and streams the response to `stream`.
pub fn forward(
    route: &Route,
    roots: &Arc<Vec<Certificate<'static>>>,
    head: &Head,
    body: &[u8],
    secret: Option<&[u8]>,
    stream: &UnixStream,
) -> std::result::Result<Outcome, Refusal> {
    let Kind::Http {
        upstream,
        header,
        value,
        basic_user,
        ..
    } = &route.kind
    else {
        unreachable!("caller checked Kind::Http");
    };
    let timeout = Duration::from_secs(u64::from(route.timeout));
    let started = Instant::now();
    let ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    fn bad<E>(_: E) -> Refusal {
        bad_request("invalid upstream request")
    }
    let uri: Uri = format!("{}{}", upstream.0, head.target)
        .parse()
        .map_err(bad)?;
    let method: Method = head.method.parse().map_err(bad)?;
    let auth_name = HeaderName::from_bytes(header.as_bytes()).map_err(bad)?;
    let mut req = Request::builder().method(method).uri(uri);
    for (name, val) in &head.headers {
        if !drop_request_header(name, header) {
            req = req.header(
                HeaderName::from_bytes(name.as_bytes()).map_err(bad)?,
                HeaderValue::from_bytes(val).map_err(bad)?,
            );
        }
    }
    let Some(auth_val) = credential_value(value.as_deref(), basic_user.as_deref(), secret) else {
        return Err(Refusal(
            502,
            "secret_unavailable",
            "the secret is unavailable",
        ));
    };
    let no_body =
        body.is_empty() && matches!(head.method.as_str(), "GET" | "HEAD" | "DELETE" | "OPTIONS");
    let req = req
        .header("connection", "close")
        .header(auth_name, auth_val);
    let agent = build_agent(timeout, roots);
    let resp = if no_body {
        agent.run(req.body(()).map_err(bad)?)
    } else {
        agent.run(req.body(body).map_err(bad)?)
    };
    let response = match resp {
        Ok(r) => r,
        Err(err) => {
            let err = map_ureq_error(&err);
            return Ok(Outcome {
                status: err.0,
                bytes_out: 0,
                ms: ms(),
                error: Some(err),
                truncated: false,
            });
        }
    };
    let status = response.status().as_u16();
    let (bytes_out, truncated) = stream_response(response, stream, timeout, head);
    Ok(Outcome {
        status,
        bytes_out,
        ms: ms(),
        error: None,
        truncated,
    })
}

fn stream_response(
    response: ureq::http::Response<ureq::Body>,
    stream: &UnixStream,
    timeout: Duration,
    req_head: &Head,
) -> (u64, bool) {
    let status = response.status().as_u16();
    let reason = response.status().canonical_reason().unwrap_or("");
    let no_body = req_head.method == "HEAD" || matches!(status, 100..=199 | 204 | 304);
    let has_te = response
        .headers()
        .contains_key(ureq::http::header::TRANSFER_ENCODING);
    let has_cl = response
        .headers()
        .contains_key(ureq::http::header::CONTENT_LENGTH);
    // RFC 9112 6.1: never send Transfer-Encoding to an HTTP/1.0 client.
    let rechunk = req_head.version >= 1 && !no_body && (has_te || !has_cl);
    let mut head = format!("HTTP/1.1 {status} {reason}\r\n").into_bytes();
    for (name, val) in response.headers() {
        let lower = name.as_str();
        if matches!(lower, "connection" | "keep-alive" | "transfer-encoding")
            || (has_te && lower == "content-length")
        {
            continue;
        }
        head.extend_from_slice(lower.as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(val.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    if rechunk {
        head.extend_from_slice(b"Transfer-Encoding: chunked\r\n");
    }
    head.extend_from_slice(b"Connection: close\r\n\r\n");
    let _ = stream.set_write_timeout(Some(timeout.max(Duration::from_secs(30))));
    let (mut bytes_out, mut truncated) = (0u64, (&*stream).write_all(&head).is_err());
    if !truncated && !no_body {
        let mut reader = response.into_body().into_reader();
        let mut buf = [0u8; 8192];
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => {
                    truncated = true;
                    break;
                }
            };
            let ok = if rechunk {
                write_chunk(stream, &buf[..n]).is_ok()
            } else {
                (&*stream).write_all(&buf[..n]).is_ok()
            };
            if !ok {
                truncated = true;
                break;
            }
            bytes_out += n as u64;
        }
        if !truncated && rechunk && (&*stream).write_all(b"0\r\n\r\n").is_err() {
            truncated = true;
        }
    }
    (bytes_out, truncated)
}

fn write_chunk(mut stream: &UnixStream, data: &[u8]) -> std::io::Result<()> {
    write!(stream, "{:x}\r\n", data.len())?;
    stream.write_all(data)?;
    stream.write_all(b"\r\n")
}

fn build_agent(timeout: Duration, roots: &Arc<Vec<Certificate<'static>>>) -> ureq::Agent {
    let tls = TlsConfig::builder()
        .root_certs(RootCerts::Specific(Arc::clone(roots)))
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_idle_connections(0)
        .max_idle_connections_per_host(0)
        .user_agent(AutoHeaderValue::None)
        .accept(AutoHeaderValue::None)
        .accept_encoding(AutoHeaderValue::None)
        .timeout_resolve(Some(timeout))
        .timeout_connect(Some(timeout))
        .timeout_per_write(Some(timeout))
        .timeout_per_read(Some(timeout))
        .build()
        .into()
}

fn drop_request_header(name: &str, auth_header: &str) -> bool {
    const DROPPED: &str = " host connection keep-alive proxy-connection proxy-authorization \
        transfer-encoding content-length upgrade te trailer authorization cookie \
        x-api-key x-run-token ";
    DROPPED.contains(&format!(" {name} "))
        || name.starts_with("x-forwarded-")
        || name.eq_ignore_ascii_case(auth_header)
}

fn credential_value(
    value: Option<&str>,
    basic_user: Option<&str>,
    secret: Option<&[u8]>,
) -> Option<HeaderValue> {
    let secret = secret.filter(|s| !s.is_empty())?;
    let text = if let Some(user) = basic_user {
        format!(
            "Basic {}",
            base64(&[user.as_bytes(), b":", secret].concat())
        )
    } else {
        let secret = std::str::from_utf8(secret)
            .ok()
            .filter(|s| !s.contains(char::is_control))?;
        value
            .unwrap_or("Bearer {secret}")
            .replace("{secret}", secret)
    };
    HeaderValue::from_str(&text).ok()
}

fn map_ureq_error(err: &ureq::Error) -> Refusal {
    let timeout = matches!(err, ureq::Error::Timeout(_))
        || matches!(err, ureq::Error::Io(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock));
    if timeout {
        Refusal(504, "upstream_timeout", "the upstream timed out")
    } else {
        Refusal(502, "upstream_error", "the upstream failed")
    }
}

/// Standard RFC 4648 base64 encoding with `=` padding, for `basic-user`.
fn base64(bytes: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        let ch = |i: u32| T[((n >> i) & 63) as usize] as char;
        out.extend([
            ch(18),
            ch(12),
            if c.len() > 1 { ch(6) } else { '=' },
            if c.len() > 2 { ch(0) } else { '=' },
        ]);
    }
    out
}

#[cfg(test)]
#[path = "tests/http.rs"]
mod tests;
