use std::collections::BTreeMap;

use super::*;
use crate::keeper::route::Route;

/// The type of a route with the fewest keys it takes.
fn kind(name: &str) -> Kind {
    let mut keys = serde_json::json!({"type": name, "name": "n", "secret": "s"});
    match name {
        "git-http" => {
            keys["upstream"] = "https://h.example".into();
            keys["user"] = "a".into();
        }
        "proxy" => {
            keys["allow"] = serde_json::json!([]);
            keys.as_object_mut().unwrap().remove("secret");
        }
        _ => {}
    }
    Route::from_json(keys.as_object().unwrap().clone())
        .unwrap()
        .kind
}

fn head(text: &str) -> Head {
    parse(text.as_bytes()).unwrap().unwrap().0
}

/// The answer to a request on a route of type `name`.
fn check(name: &str, text: &str) -> Result<(Ask, Option<usize>), (u16, &'static str)> {
    let (head, _) = parse(text.as_bytes())
        .map_err(|r| (r.0, r.1))?
        .expect("a whole head");
    head.check(&kind(name)).map_err(|r| (r.0, r.1))
}

#[test]
fn heads_that_parse() {
    let text = "POST /a?b HTTP/1.1\r\nHost: h\r\nX-A: 1\r\nx-a:  2 \r\n\r\nbody";
    let (head, length) = parse(text.as_bytes()).unwrap().unwrap();
    assert_eq!(length, text.len() - 4);
    assert_eq!(
        (&*head.method, &*head.target, head.version),
        ("POST", "/a?b", 1)
    );
    assert_eq!(head.values("x-a"), [b"1", b"2"]);
    // Every shorter start of it is incomplete.
    for end in 0..length {
        assert_eq!(parse(&text.as_bytes()[..end]), Ok(None), "{end}");
    }
    let h10 = self::head("GET / HTTP/1.0\r\n\r\n");
    assert_eq!((&*h10.method, &*h10.target, h10.version), ("GET", "/", 0));
}

#[test]
fn heads_that_do_not_parse() {
    for text in [
        "\x16\x03\x01\x02\x00\x01",
        "GET / HTTP/2.0\r\n\r\n",
        "GET / HTTP/1.2\r\n\r\n",
        "GET /\r\n\r\n",
        "GET  / HTTP/1.1\r\n\r\n",
        "GET /a b HTTP/1.1\r\n\r\n",
        "GET /\x01 HTTP/1.1\r\n\r\n",
        "GET / HTTP/1.1\r\nNo colon\r\n\r\n",
        "GET / HTTP/1.1\r\nA : b\r\n\r\n",
        "GET / HTTP/1.1\r\n: b\r\n\r\n",
        "GET / HTTP/1.1\r\nA: b\r\n folded\r\n\r\n",
        "GET / HTTP/1.1\r\nA: b\rC: d\r\n\r\n",
        "GET / HTTP/1.1\r\nA: \0\r\n\r\n",
    ] {
        let refusal = parse(text.as_bytes()).expect_err(text);
        assert_eq!((refusal.0, refusal.1), (400, "bad_request"), "{text:?}");
    }
}

#[test]
fn the_head_limits_are_inclusive() {
    let headers = |n: usize| format!("GET / HTTP/1.1\r\n{}\r\n", "a: b\r\n".repeat(n));
    assert_eq!(head(&headers(100)).headers.len(), 100);
    assert!(parse(headers(101).as_bytes()).is_err());
    let sized = |n: usize| {
        let empty = "GET / HTTP/1.1\r\na: \r\n\r\n".len();
        format!("GET / HTTP/1.1\r\na: {}\r\n\r\n", "x".repeat(n - empty))
    };
    let max = sized(64 * 1024);
    assert_eq!(parse(max.as_bytes()).unwrap().unwrap().1, 64 * 1024);
    // One byte more, whole or still incomplete.
    let over = sized(64 * 1024 + 1);
    assert!(parse(over.as_bytes()).is_err());
    assert_eq!(parse(&over.as_bytes()[..64 * 1024 - 1]), Ok(None));
    assert!(parse(&over.as_bytes()[..64 * 1024]).is_err());
}

#[test]
fn the_keepers_own_paths() {
    for name in ["github", "git-http", "proxy"] {
        let health = "GET /keeper/health HTTP/1.1\r\n\r\n";
        assert_eq!(check(name, health), Ok((Ask::Health, None)), "{name}");
        let run = |length: &str| format!("POST /keeper/run HTTP/1.1\r\n{length}\r\n");
        let ok = check(name, &run("Content-Length: 4096\r\n"));
        assert_eq!(ok, Ok((Ask::Run, Some(4096))), "{name}");
        for bad in ["", "Content-Length: 4097\r\n"] {
            let answer = check(name, &run(bad));
            assert_eq!(answer, Err((400, "bad_request")), "{name} {bad}");
        }
    }
    // Any other method or spelling is a request to the route.
    for text in [
        "POST /keeper/health HTTP/1.1\r\n\r\n",
        "HEAD /keeper/health HTTP/1.1\r\n\r\n",
        "GET /keeper/health/ HTTP/1.1\r\n\r\n",
        "GET /Keeper/health HTTP/1.1\r\n\r\n",
        "GET /keeper/run HTTP/1.1\r\n\r\n",
    ] {
        assert_eq!(check("github", text), Ok((Ask::Route, None)), "{text}");
    }
}

/// Rules 2, 3 and 6, in the order of the design: the first that fails answers.
#[test]
fn header_method_and_framing_rules() {
    let big = "Content-Length: 33554433";
    for (name, line, headers, want) in [
        (
            "github",
            "GET /a",
            "Upgrade: websocket",
            Err((403, "upgrade_header")),
        ),
        (
            "github",
            "GET /a",
            "Connection: a, UPGRADE ,b",
            Err((403, "upgrade_header")),
        ),
        (
            "github",
            "CONNECT /../a",
            "Upgrade: x",
            Err((403, "upgrade_header")),
        ),
        (
            "proxy",
            "GET /keeper/health",
            "Upgrade: x",
            Err((403, "upgrade_header")),
        ),
        ("github", "GET /a", "Connection: upgraded, close", Ok(None)),
        ("github", "CONNECT h:443", "", Err((403, "method_connect"))),
        (
            "git-http",
            "CONNECT h:443",
            "",
            Err((403, "method_connect")),
        ),
        ("github", "TRACE /a", "", Err((403, "method_not_allowed"))),
        ("github", "get /a", "", Err((403, "method_not_allowed"))),
        (
            "github",
            "PROPFIND //",
            "",
            Err((403, "method_not_allowed")),
        ),
        ("proxy", "GET /a", "", Err((403, "connect_only"))),
        ("proxy", "GET http://h/a", "", Err((403, "connect_only"))),
        ("proxy", "TRACE /a", "", Err((403, "connect_only"))),
        (
            "proxy",
            "GET /keeper//health",
            "",
            Err((403, "connect_only")),
        ),
        // The path comes before the framing.
        ("github", "POST //", big, Err((403, "double_slash"))),
        // Framing.
        ("github", "POST /a", "", Ok(None)),
        ("github", "POST /a", "Content-Length: 0", Ok(Some(0))),
        ("github", "POST /a", "content-length: 007", Ok(Some(7))),
        (
            "github",
            "POST /a",
            "Content-Length: 33554432",
            Ok(Some(33_554_432)),
        ),
        ("github", "POST /a", big, Err((413, "too_large"))),
        ("git-http", "POST /a", big, Ok(Some(33_554_433))),
        (
            "github",
            "POST /a",
            "Content-Length: 99999999999999999999999",
            Err((413, "too_large")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: ",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: +1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: -1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: 1, 1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: 0x1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: 1 1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: 1\r\nContent-Length: 1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Content-Length: 1\r\ncontent-length: 2",
            Err((400, "bad_request")),
        ),
        (
            "git-http",
            "POST /a",
            "Content-Length: 1\r\nTransfer-Encoding: chunked",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Transfer-Encoding: chunked\r\nContent-Length: 1",
            Err((400, "bad_request")),
        ),
        (
            "github",
            "POST /a",
            "Transfer-Encoding: chunked",
            Err((411, "length_required")),
        ),
        (
            "github",
            "POST /a",
            "Transfer-Encoding: identity",
            Err((411, "length_required")),
        ),
        (
            "github",
            "POST /a",
            "Transfer-Encoding: ",
            Err((411, "length_required")),
        ),
        (
            "git-http",
            "POST /a",
            "Transfer-Encoding: chunked",
            Ok(None),
        ),
        (
            "git-http",
            "POST /a",
            "Transfer-Encoding: gzip, chunked",
            Err((400, "bad_request")),
        ),
        (
            "git-http",
            "POST /a",
            "Transfer-Encoding: xchunked",
            Err((400, "bad_request")),
        ),
        (
            "git-http",
            "POST /a",
            "Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked",
            Err((400, "bad_request")),
        ),
        // CONNECT.
        ("proxy", "CONNECT h.example:443", "", Ok(None)),
        (
            "proxy",
            "CONNECT h.example:443",
            "Content-Length: 0",
            Ok(Some(0)),
        ),
        (
            "proxy",
            "CONNECT h.example:443",
            "Content-Length: 1",
            Err((400, "bad_request")),
        ),
        (
            "proxy",
            "CONNECT h.example:443",
            "Transfer-Encoding: chunked",
            Err((400, "bad_request")),
        ),
    ] {
        let end = if headers.is_empty() { "" } else { "\r\n" };
        let text = format!("{line} HTTP/1.1\r\n{headers}{end}\r\n");
        let want = want.map(|length| (Ask::Route, length));
        assert_eq!(check(name, &text), want, "{name} {text:?}");
    }
}

#[test]
fn connect_targets() {
    for target in [
        "h:1",
        "a-b_c.example:65535",
        "192.0.2.1:443",
        "[2001:db8::1]:443",
    ] {
        let text = format!("CONNECT {target} HTTP/1.1\r\n\r\n");
        assert_eq!(check("proxy", &text), Ok((Ask::Route, None)), "{target}");
    }
    for target in [
        "/",
        "h",
        "h:",
        ":443",
        "h:0",
        "h:65536",
        "h:+1",
        "h:0x1",
        "h:443/",
        "u@h:443",
        "::1",
        "::1:443",
        "[::1]",
        "[::1]:",
        "[h]:443",
        "[::1:443",
        "https://h:443",
        "h%2e:443",
        "h:1:2",
    ] {
        let text = format!("CONNECT {target} HTTP/1.1\r\n\r\n");
        let want = Err((403, "malformed_authority"));
        assert_eq!(check("proxy", &text), want, "{target}");
    }
}

#[test]
fn targets_that_pass() {
    for (target, path) in [
        ("/", "/"),
        ("/a/b", "/a/b"),
        ("/a/", "/a/"),
        ("/a?b=//../%2e&c=%zz", "/a"),
        ("/a%20b/%C3%A9", "/a b/é"),
        ("/%61%5B", "/a["),
        ("/a.b/.c/...", "/a.b/.c/..."),
        ("/a%25b", "/a%b"),
        ("/a%3Fb", "/a?b"),
        ("/<x>", "/<x>"),
    ] {
        assert_eq!(decode_path(target).as_deref(), Ok(path), "{target}");
    }
}

#[test]
fn targets_that_are_refused() {
    for (target, rule) in [
        ("", "not_origin_form"),
        ("*", "not_origin_form"),
        ("a", "not_origin_form"),
        ("http://h/a", "not_origin_form"),
        ("h:443", "not_origin_form"),
        ("?a", "not_origin_form"),
        ("/a b", "malformed_path"),
        ("/a\tb", "malformed_path"),
        ("/a\x7f", "malformed_path"),
        ("/a#b", "malformed_path"),
        ("/a\\b", "malformed_path"),
        ("/a?b#c", "malformed_path"),
        ("/a?b\\c", "malformed_path"),
        ("//", "double_slash"),
        ("//h/a", "double_slash"),
        ("/a//b", "double_slash"),
        ("/%2e%2e/a", "encoded_dot"),
        ("/a/%2E", "encoded_dot"),
        ("/.%2e/a", "encoded_dot"),
        ("/a%2fb", "encoded_slash"),
        ("/a%2Fb", "encoded_slash"),
        ("/a%5cb", "encoded_backslash"),
        ("/a%00", "encoded_nul"),
        ("/a%0d", "encoded_ctl"),
        ("/a%0Ab", "encoded_ctl"),
        ("/a%", "malformed_path"),
        ("/a%2", "malformed_path"),
        ("/a%/b", "malformed_path"),
        ("/a%zz", "malformed_path"),
        ("/a%+1", "malformed_path"),
        ("/a%é", "malformed_path"),
        ("/a%%41", "malformed_path"),
        ("/.", "dot_segment"),
        ("/..", "dot_segment"),
        ("/a/../b", "dot_segment"),
        ("/a/./b", "dot_segment"),
        ("/a/..?b", "dot_segment"),
        // Only after decoding.
        ("/a%01", "malformed_path"),
        ("/a%7F", "malformed_path"),
        ("/a%ff", "malformed_path"),
        ("/a%c3", "malformed_path"),
        ("/%252e%252e/a", "encoded_dot"),
        ("/%25%32%65", "encoded_dot"),
        ("/a%252fb", "encoded_slash"),
        ("/a%255cb", "encoded_backslash"),
        // More than one fault: the first of the design's list answers.
        ("//%2e", "double_slash"),
        ("/%2f%2e", "encoded_dot"),
        ("/%0a%00", "encoded_nul"),
        ("/../%zz", "malformed_path"),
        ("/../%01", "dot_segment"),
    ] {
        let refusal = decode_path(target).expect_err(target);
        assert_eq!((refusal.0, refusal.1), (403, rule), "{target:?}");
    }
}

/// xorshift64*: enough to pick pieces, and the same on every run.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % n
    }

    fn pick<'a>(&mut self, from: &[&'a str]) -> &'a str {
        from[self.below(from.len())]
    }
}

/// A request of borderline pieces, sometimes with a few bytes changed.
fn generate(random: &mut Random) -> Vec<u8> {
    let mut text = String::from(random.pick(&[
        "GET", "POST", "GET", "POST", "PUT", "HEAD", "CONNECT", "TRACE", "get", "",
    ]));
    text.push(' ');
    if random.below(20) > 0 {
        text.push('/');
    }
    for _ in 0..random.below(7) {
        text.push_str(random.pick(&[
            "a",
            "b",
            "keeper",
            "/",
            "/",
            "/",
            ".",
            "..",
            "%2e",
            "%2F",
            "%5c",
            "%00",
            "%0a",
            "%25",
            "%252e",
            "%25%32%66",
            "%41",
            "%c3%a9",
            "%ff",
            "%",
            "%4",
            "\\",
            "#",
            "?",
            "é",
            "h:443",
        ]));
    }
    text.push_str(random.pick(&[" HTTP/1.1", " HTTP/1.1", " HTTP/1.0", " HTTP/2.0", ""]));
    text.push_str(random.pick(&["\r\n", "\r\n", "\r\n", "\n"]));
    for _ in 0..random.below(4) {
        text.push_str(random.pick(&[
            "Host: h\r\n",
            "Content-Length: 5\r\n",
            "content-length: 5\r\n",
            "Content-Length: 5, 5\r\n",
            "Content-Length:\r\n",
            "Content-Length : 5\r\n",
            "Content-Length: 99999999\r\n",
            "Content-Length: 18446744073709551616\r\n",
            "Transfer-Encoding: chunked\r\n",
            "Transfer-Encoding:\tchunked\r\n",
            "transfer-encoding: x, chunked\r\n",
            " Transfer-Encoding: chunked\r\n",
            "Connection: close, upgrade\r\n",
            "Upgrade: h2c\r\n",
            "X: a\rContent-Length: 5\r\n",
            "X: é\r\n",
        ]));
    }
    text.push_str(random.pick(&["\r\n", "\r\n", "\r\n", "\n", ""]));
    let mut bytes = text.into_bytes();
    if random.below(4) == 0 {
        for _ in 0..=random.below(3) {
            let at = random.below(bytes.len());
            match random.below(3) {
                0 => bytes[at] = random.below(256) as u8,
                1 => drop(bytes.remove(at)),
                _ => bytes.insert(at, b"\r\n \0:%/."[random.below(8)]),
            }
            if bytes.is_empty() {
                break;
            }
        }
    }
    bytes
}

/// Decodes every `%XX` once and leaves any other `%`, as a lenient upstream
/// could, independently of `decode_path`.
fn decode_leniently(path: &str) -> String {
    let path = path.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < path.len() {
        let code = path.get(i + 1..i + 3).filter(|_| path[i] == b'%');
        let code = code.and_then(|c| std::str::from_utf8(c).ok());
        let byte = code.and_then(|c| u8::from_str_radix(c, 16).ok());
        out.push(byte.unwrap_or(path[i]));
        i += if byte.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whatever the bytes are, the parser answers without a panic, and a request it
/// lets through has one reading only: no second length, and a path with the
/// same segments for the policy and for an upstream that decodes it once more.
#[test]
fn generated_requests() {
    let mut random = Random(0x5EED);
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    let kinds = [kind("github"), kind("git-http"), kind("proxy")];
    for round in 0..200_000 {
        let bytes = generate(&mut random);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let (head, length) = match parse(&bytes) {
            Ok(Some(parsed)) => parsed,
            Ok(None) => {
                *seen.entry("incomplete").or_default() += 1;
                continue;
            }
            Err(refusal) => {
                assert_eq!(refusal.1, "bad_request");
                *seen.entry("unparsed").or_default() += 1;
                continue;
            }
        };
        if round % 16 == 0 {
            for end in 0..length {
                assert_eq!(parse(&bytes[..end]), Ok(None), "{:?}", &text[..]);
            }
        }
        let git = round % 3 == 1;
        let (ask, body) = match head.check(&kinds[round % 3]) {
            Ok(passed) => passed,
            Err(Refusal(status, rule, detail)) => {
                assert!((400..=413).contains(&status), "{text:?}");
                assert!(!detail.contains(['\r', '\n']), "{text:?}");
                *seen.entry(rule).or_default() += 1;
                continue;
            }
        };
        *seen.entry("passed").or_default() += 1;
        if ask == Ask::Health {
            continue;
        }
        let raw = String::from_utf8_lossy(&bytes[..length]).to_lowercase();
        let lengths = raw.matches("\ncontent-length:").count();
        let codings = raw.matches("\ntransfer-encoding:").count();
        assert!(lengths + codings <= 1, "{text:?}");
        assert!(codings == 0 || git, "{text:?}");
        assert_eq!(body.is_some(), lengths == 1, "{text:?}");
        for upgrade in ["\nupgrade:", "\nconnection: close, upgrade\r"] {
            assert!(!raw.contains(upgrade), "{text:?}");
        }
        if head.method == "CONNECT" {
            continue;
        }
        let path = head.target.split('?').next().unwrap();
        let decoded = decode_path(&head.target).unwrap();
        assert_eq!(decoded, decode_leniently(path), "{text:?}");
        assert!(
            !decoded.contains(|c: char| c.is_ascii_control()),
            "{text:?}"
        );
        for reading in [&decoded, &decode_leniently(&decoded)] {
            let segments: Vec<_> = reading.split('/').collect();
            assert_eq!(segments.len(), path.split('/').count(), "{text:?}");
            let dots = segments.iter().any(|s| [".", ".."].contains(s));
            assert!(!dots && !reading.contains("//"), "{text:?}");
            assert!(!reading.contains('\\'), "{text:?}");
        }
    }
    // The generator reaches every rule, and lets enough requests through.
    for rule in [
        "incomplete",
        "unparsed",
        "bad_request",
        "upgrade_header",
        "method_connect",
        "method_not_allowed",
        "connect_only",
        "malformed_authority",
        "not_origin_form",
        "malformed_path",
        "double_slash",
        "encoded_dot",
        "encoded_slash",
        "encoded_backslash",
        "encoded_nul",
        "encoded_ctl",
        "dot_segment",
        "length_required",
        "too_large",
        "passed",
    ] {
        let count = seen.get(rule).copied().unwrap_or(0);
        assert!(count >= 20, "{rule}: {count} of {seen:?}");
    }
}
