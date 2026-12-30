//! The request rules every HTTP socket applies before any route rule
//! (docs/design.md, "Request rules"), as functions without I/O.

use super::route::{Kind, METHODS, ensure, host_of};

const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 32 * 1024 * 1024;

/// An error the keeper answers a request with itself: the status, the rule of a
/// `403` or else the error code, and the detail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal(pub u16, pub &'static str, pub &'static str);

pub const fn refused(rule: &'static str, detail: &'static str) -> Refusal {
    Refusal(403, rule, detail)
}

pub const fn bad_request(detail: &'static str) -> Refusal {
    Refusal(400, "bad_request", detail)
}

/// A request line and headers that parsed.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub method: String,
    /// The raw target.
    pub target: String,
    /// The HTTP/1 minor version (`0` for `HTTP/1.0`, `1` for `HTTP/1.1`).
    pub version: u8,
    pub headers: Vec<(String, Vec<u8>)>,
}

/// What a request that passed the rules asks for: `Health` and `Run` are the
/// keeper's own, and for `Route` the route's policy decides.
#[derive(Debug, PartialEq, Eq)]
pub enum Ask {
    Health,
    Run,
    Route,
}

/// Parses the head at the start of `buf`: the head and its length, or `None`
/// while it is incomplete.
pub fn parse(buf: &[u8]) -> Result<Option<(Head, usize)>, Refusal> {
    let mut headers = [httparse::EMPTY_HEADER; 100];
    let mut request = httparse::Request::new(&mut headers);
    let length = match request.parse(buf) {
        Ok(httparse::Status::Complete(length)) => length,
        Ok(httparse::Status::Partial) => buf.len() + 1,
        Err(_) => {
            return Err(bad_request(
                "the head does not parse or has over 100 headers",
            ));
        }
    };
    ensure(length <= MAX_HEAD, bad_request("the head is over 64 KiB"))?;
    if length > buf.len() {
        return Ok(None);
    }
    let version = match request.version {
        Some(v @ (0 | 1)) => v,
        _ => return Err(bad_request("unsupported HTTP version")),
    };
    let owned = |h: &httparse::Header| (h.name.to_ascii_lowercase(), h.value.to_vec());
    let head = Head {
        method: request.method.unwrap_or_default().to_string(),
        target: request.path.unwrap_or_default().to_string(),
        version,
        headers: request.headers.iter().map(owned).collect(),
    };
    Ok(Some((head, length)))
}

impl Head {
    fn values(&self, name: &str) -> Vec<&[u8]> {
        let headers = self.headers.iter().filter(|(n, _)| n == name);
        headers.map(|(_, value)| value.as_slice()).collect()
    }

    /// Rules 2 to 6 for a route of this kind. Returns what the request asks for
    /// and its `Content-Length`, if any.
    pub fn check(&self, kind: &Kind) -> Result<(Ask, Option<usize>), Refusal> {
        let ask = match (&*self.method, self.target.split('?').next()) {
            ("GET", Some("/keeper/health")) => Ask::Health,
            ("POST", Some("/keeper/run")) => Ask::Run,
            _ => Ask::Route,
        };
        let is_upgrade = |t: &[u8]| t.trim_ascii().eq_ignore_ascii_case(b"upgrade");
        let connection = self.values("connection");
        let mut tokens = connection.iter().flat_map(|v| v.split(|&b| b == b','));
        let upgrade = !self.values("upgrade").is_empty() || tokens.any(is_upgrade);
        ensure(!upgrade, refused("upgrade_header", "no Upgrade here"))?;
        let connect = self.method == "CONNECT";
        if matches!(kind, Kind::Proxy { .. }) {
            let detail = "only https:// goes through the proxy";
            ensure(
                connect || ask != Ask::Route,
                refused("connect_only", detail),
            )?;
        } else {
            ensure(!connect, refused("method_connect", "no CONNECT here"))?;
        }
        if connect {
            // `host_of` takes a missing port, and `[::1]` has a `:` but no port.
            let port = self.target.contains(':') && !self.target.ends_with(']');
            let valid = port && host_of(&self.target).is_some();
            ensure(valid, refused("malformed_authority", "not host:port"))?;
        } else {
            let known = METHODS.contains(&&*self.method);
            ensure(known, refused("method_not_allowed", "not a method here"))?;
            decode_path(&self.target)?;
        }
        if ask == Ask::Health {
            return Ok((ask, None));
        }
        let length = self.body_length(matches!(kind, Kind::GitHttp { .. }), connect)?;
        let fits = ask != Ask::Run || length.is_some_and(|n| n <= 4096);
        ensure(fits, bad_request("it needs a Content-Length up to 4096"))?;
        Ok((ask, length))
    }

    /// The `Content-Length`, if any, after the framing rules.
    fn body_length(&self, git: bool, connect: bool) -> Result<Option<usize>, Refusal> {
        let codings = self.values("transfer-encoding");
        let lengths = self.values("content-length");
        let once = lengths.len() + codings.len() <= 1;
        ensure(once, bad_request("the body's length is given twice"))?;
        if let Some(&coding) = codings.first() {
            let no_length = Refusal(411, "length_required", "no Content-Length");
            ensure(git || connect, no_length)?;
            let chunked = git && coding == b"chunked";
            ensure(chunked, bad_request("not a known Transfer-Encoding"))?;
        }
        let Some(&digits) = lengths.first() else {
            return Ok(None);
        };
        let digits = String::from_utf8_lossy(digits);
        let number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
        ensure(number, bad_request("Content-Length is not a number"))?;
        // Only a number too big for usize fails to parse here.
        let length = digits.parse().unwrap_or(usize::MAX);
        ensure(!connect || length == 0, bad_request("CONNECT has no body"))?;
        let fits = git || length <= MAX_BODY;
        ensure(fits, Refusal(413, "too_large", "a body over 32 MiB"))?;
        Ok(Some(length))
    }
}

/// Checks a target and returns its path, percent-decoded once and without the
/// query: what policy rules match.
pub fn decode_path(target: &str) -> Result<String, Refusal> {
    const BAD: Refusal = refused("malformed_path", "a character that is not allowed");
    let origin = target.starts_with('/');
    ensure(origin, refused("not_origin_form", "not a path from /"))?;
    let bad = |c: char| c.is_ascii_control() || " #\\".contains(c);
    ensure(!target.contains(bad), BAD)?;
    let path = target.split('?').next().unwrap_or_default();
    check_encodings(path)?;
    let hex = |s: &str| (s.bytes().take(2).filter(u8::is_ascii_hexdigit)).count() == 2;
    let valid = path.split('%').skip(1).all(hex);
    ensure(valid, refused("malformed_path", "a % without hex digits"))?;
    let dots = path.split('/').any(|s| s == "." || s == "..");
    ensure(!dots, refused("dot_segment", "a . or .. path segment"))?;
    let (first, encoded) = path.split_once('%').unwrap_or((path, ""));
    let mut decoded = first.as_bytes().to_vec();
    for part in encoded.split('%').filter(|p| !p.is_empty()) {
        decoded.push(u8::from_str_radix(&part[..2], 16).unwrap_or(0));
        decoded.extend(&part.as_bytes()[2..]);
    }
    let decoded = String::from_utf8(decoded).map_err(|_| BAD)?;
    let bad = |c: char| c.is_ascii_control() || c == '\\';
    ensure(!decoded.contains(bad), BAD)?;
    // Encoded twice; no `//` or dot segment can be new, as `%2f` and `%2e` are out.
    check_encodings(&decoded)?;
    Ok(decoded)
}

/// Refuses an empty segment and the encodings that could make a policy rule and
/// an upstream read two different paths.
fn check_encodings(path: &str) -> Result<(), Refusal> {
    let double = path.contains("//");
    ensure(!double, refused("double_slash", "an empty path segment"))?;
    let lower = path.to_ascii_lowercase();
    for (encoding, rule) in [
        ("%2e", "encoded_dot"),
        ("%2f", "encoded_slash"),
        ("%5c", "encoded_backslash"),
        ("%00", "encoded_nul"),
        ("%0d", "encoded_ctl"),
        ("%0a", "encoded_ctl"),
    ] {
        ensure(!lower.contains(encoding), refused(rule, "an encoding"))?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "tests/request.rs"]
mod tests;
