//! `verne serve` over plain HTTP/1.1: the site, the dump with Range, the token, the `Host`
//! check, path traversal, the headers every response carries, and serving no dump.

#![cfg(feature = "web")]
#![allow(
    clippy::too_many_lines,
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::panic
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};

const INDEX: &str = "<!doctype html><title>verne</title>";
const APP: &str = "console.log('app');";
const SECRET: &str = "SECRET-OUTSIDE-THE-SITE";

/// The dump: a few megabytes of bytes that differ from their neighbours.
fn dump_bytes() -> Vec<u8> {
    (0..3 * 1024 * 1024 + 123_u32)
        .map(|i| (i.wrapping_mul(31) ^ (i >> 8)).to_le_bytes()[0])
        .collect()
}

/// A running `verne serve`, killed when dropped (also when a check fails).
struct Server {
    child: Child,
    port: u16,
    token: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Serves `site`, and `dump` if given; `note` is what the printed line adds to the URL.
    fn start(dump: Option<&Path>, site: &Path, note: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_verne"))
            .arg("serve")
            .args(dump)
            .args(["--port", "0", "--site"])
            .arg(site)
            .env_remove("VERNE_WEB_DIR")
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let read = BufReader::new(child.stdout.take().unwrap()).read_line(&mut line);
        // Built before any check can fail, so the child is killed either way.
        let mut server = Self {
            child,
            port: 0,
            token: String::new(),
        };
        read.unwrap();
        let rest = line
            .trim_end()
            .strip_suffix(note)
            .unwrap_or_else(|| panic!("not {note:?} at the end: {line:?}"))
            .strip_prefix("http://127.0.0.1:")
            .unwrap_or_else(|| panic!("not the URL: {line:?}"));
        let (port, token) = rest.split_once('/').unwrap();
        // With a dump the address ends in `<token>/`; without one it is the root.
        let token = token.strip_suffix('/').unwrap_or(token);
        if dump.is_some() {
            assert_eq!(token.len(), 32, "{line:?}");
            assert!(token.bytes().all(|b| b.is_ascii_hexdigit()), "{line:?}");
        } else {
            assert!(token.is_empty(), "a token with no dump to guard: {line:?}");
        }
        server.port = port.parse().unwrap();
        token.clone_into(&mut server.token);
        server
    }

    fn host(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    /// `GET path` with the right `Host` and `extra` header lines.
    fn get(&self, path: &str, extra: &[&str]) -> Reply {
        self.get_as(&self.host(), path, extra)
    }

    fn get_as(&self, host: &str, path: &str, extra: &[&str]) -> Reply {
        let mut s = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        let mut req = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for h in extra {
            req.push_str(h);
            req.push_str("\r\n");
        }
        req.push_str("\r\n");
        s.write_all(req.as_bytes()).unwrap();
        let mut raw = Vec::new();
        s.read_to_end(&mut raw).unwrap();
        Reply::parse(&raw)
    }
}

/// A parsed HTTP/1.1 response.
#[derive(Debug)]
struct Reply {
    status: u16,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn parse(raw: &[u8]) -> Self {
        let end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("end of headers");
        let head = std::str::from_utf8(&raw[..end]).unwrap();
        let mut lines = head.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap();
        let headers: Vec<(String, String)> = lines
            .map(|l| {
                let (n, v) = l.split_once(':').unwrap();
                (n.trim().to_ascii_lowercase(), v.trim().to_owned())
            })
            .collect();
        let mut body = raw[end + 4..].to_vec();
        if headers
            .iter()
            .any(|(n, v)| n == "transfer-encoding" && v.contains("chunked"))
        {
            body = dechunk(&body);
        }
        Self {
            status: status.parse().unwrap(),
            headers,
            body,
        }
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }

    /// The headers every response carries, and no CORS ones.
    fn check_headers(&self, what: &str) {
        self.check_headers_with("no-store", what);
    }

    /// The same, with the `Cache-Control` expected.
    fn check_headers_with(&self, cache: &str, what: &str) {
        assert_eq!(self.header("cache-control"), Some(cache), "{what}");
        assert_eq!(
            self.header("x-content-type-options"),
            Some("nosniff"),
            "{what}"
        );
        assert_eq!(
            self.header("referrer-policy"),
            Some("no-referrer"),
            "{what}"
        );
        assert!(
            !self
                .headers
                .iter()
                .any(|(n, _)| n.starts_with("access-control-")),
            "{what}: {:?}",
            self.headers
        );
    }
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let eol = b.windows(2).position(|w| w == b"\r\n").unwrap();
        let size = std::str::from_utf8(&b[..eol]).unwrap();
        let size = usize::from_str_radix(size.split(';').next().unwrap().trim(), 16).unwrap();
        b = &b[eol + 2..];
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

#[test]
fn serves_the_site_and_the_dump_on_localhost_only() {
    let tmp = tempfile::tempdir().unwrap();
    let site = tmp.path().join("site");
    std::fs::create_dir_all(site.join("sub")).unwrap();
    std::fs::write(site.join("index.html"), INDEX).unwrap();
    std::fs::write(site.join("app.js"), APP).unwrap();
    std::fs::write(site.join("app.js.gz"), b"gzipped app").unwrap();
    std::fs::write(tmp.path().join("secret.txt"), SECRET).unwrap();
    let dump = tmp.path().join("heap.hprof");
    let bytes = dump_bytes();
    std::fs::write(&dump, &bytes).unwrap();
    let n = bytes.len();

    let s = Server::start(Some(&dump), &site, "");
    let t = s.token.clone();

    // The site.
    let r = s.get(&format!("/{t}/"), &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), INDEX);
    r.check_headers("index");
    let r = s.get(&format!("/{t}/app.js"), &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), APP);
    assert_eq!(r.header("content-encoding"), None);
    r.check_headers("file");
    let r = s.get(&format!("/{t}/app.js"), &["Accept-Encoding: gzip"]);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-encoding"), Some("gzip"));
    assert_eq!(r.body, b"gzipped app");
    // No listings, no index in subdirectories.
    for p in [
        format!("/{t}/sub/"),
        format!("/{t}/sub"),
        format!("/{t}/none.js"),
    ] {
        let r = s.get(&p, &[]);
        assert_eq!(r.status, 404, "{p}");
        assert!(r.body.is_empty(), "{p}");
        r.check_headers(&p);
    }

    // The dump's name and length.
    let r = s.get(&format!("/{t}/dump.json"), &[]);
    assert_eq!(r.status, 200);
    r.check_headers("dump.json");
    let doc: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(doc, serde_json::json!({ "name": "heap.hprof", "bytes": n }));

    // The whole dump, then ranges of it.
    let r = s.get(&format!("/{t}/dump"), &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.body, bytes);
    r.check_headers("dump");
    let ranges = [
        (0, 9),
        (1_500_000, 1_600_000),
        (n - 1, n - 1),
        // Past the end: cut at the last byte.
        (n - 5, n + 100),
    ];
    for (a, b) in ranges {
        let r = s.get(&format!("/{t}/dump"), &[&format!("Range: bytes={a}-{b}")]);
        let last = b.min(n - 1);
        assert_eq!(r.status, 206, "{a}-{b}");
        assert_eq!(
            r.header("content-range"),
            Some(format!("bytes {a}-{last}/{n}").as_str()),
            "{a}-{b}"
        );
        assert!(r.body == bytes[a..=last], "{a}-{b}: wrong bytes");
        r.check_headers("range");
    }
    let r = s.get(&format!("/{t}/dump"), &[&format!("Range: bytes={n}-")]);
    assert_eq!(r.status, 416);
    r.check_headers("416");

    // Wrong or missing token.
    let wrong = "0".repeat(32);
    for p in [
        format!("/{wrong}/"),
        format!("/{wrong}/dump"),
        format!("/{wrong}/dump.json"),
        "/".to_owned(),
        "/index.html".to_owned(),
        "/dump".to_owned(),
        format!("/{}/", &t[..31]),
        format!("/{t}"),
    ] {
        let r = s.get(&p, &[]);
        assert_eq!(r.status, 404, "{p}");
        assert!(r.body.is_empty(), "{p}");
        r.check_headers(&p);
    }

    // Another host (DNS rebinding), or the right one without its port.
    let port = s.port;
    for host in [
        format!("evil.example:{port}"),
        "127.0.0.1".to_owned(),
        format!("127.0.0.1:{}", port.wrapping_add(1)),
    ] {
        let r = s.get_as(&host, &format!("/{t}/"), &[]);
        assert_eq!(r.status, 403, "{host}");
        r.check_headers(&host);
    }
    let r = s.get_as(&format!("localhost:{port}"), &format!("/{t}/"), &[]);
    assert_eq!(r.status, 200);

    // Nothing outside the site.
    let secret = tmp.path().join("secret.txt");
    let abs = secret.to_str().unwrap();
    let abs_enc = abs.replace('/', "%2f");
    for p in [
        format!("/{t}/../secret.txt"),
        format!("/{t}/sub/../../secret.txt"),
        format!("/{t}/%2e%2e/secret.txt"),
        format!("/{t}/%2E%2E/secret.txt"),
        format!("/{t}/..%2fsecret.txt"),
        format!("/{t}/%2e%2e%2fsecret.txt"),
        format!("/{t}/sub/%2e%2e%2f%2e%2e%2fsecret.txt"),
        format!("/{t}/..%5csecret.txt"),
        format!("/{t}/dump/../../secret.txt"),
        format!("/{t}/{abs}"),
        format!("/{t}/{abs_enc}"),
        format!("/{t}/%2f{}", &abs_enc[3..]),
        format!("/{t}//{abs}"),
    ] {
        let r = s.get(&p, &[]);
        assert!(
            !String::from_utf8_lossy(&r.body).contains(SECRET),
            "{p} escaped the site: {}",
            r.status
        );
        assert_ne!(r.status, 200, "{p}");
    }
}

#[test]
fn serves_only_the_site_without_a_dump() {
    let tmp = tempfile::tempdir().unwrap();
    let site = tmp.path().join("site");
    std::fs::create_dir_all(&site).unwrap();
    std::fs::write(site.join("index.html"), INDEX).unwrap();
    // Files the site happens to hold under the dump's paths are not served there either.
    std::fs::write(site.join("dump"), SECRET).unwrap();
    std::fs::write(site.join("dump.json"), SECRET).unwrap();

    // Nothing secret is served, so the site is at the root with no token in the address.
    let s = Server::start(None, &site, " (no dump served)");
    let r = s.get("/", &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), INDEX);
    // The site may be kept by the browser, which then asks whether it changed.
    r.check_headers_with("no-cache", "index");
    let modified = r.header("last-modified").expect("a date to ask with");
    let again = s.get("/", &[&format!("If-Modified-Since: {modified}")]);
    assert_eq!(again.status, 304);
    assert!(again.body.is_empty(), "a body with 304");
    again.check_headers_with("no-cache", "index, unchanged");
    // The host check stays: it is not about the dump.
    assert_eq!(s.get_as("evil.example", "/", &[]).status, 403);
    for p in ["/dump", "/dump.json"] {
        for extra in [&[][..], &["Range: bytes=0-9"][..]] {
            let r = s.get(p, extra);
            assert_eq!(r.status, 404, "{p} {extra:?}");
            assert!(r.body.is_empty(), "{p} {extra:?}");
            r.check_headers_with("no-cache", p);
        }
    }
}

#[test]
fn a_site_without_index_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let dump = tmp.path().join("heap.hprof");
    std::fs::write(&dump, b"JAVA PROFILE 1.0.2\0").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_verne"))
        .arg("serve")
        .arg(&dump)
        .args(["--port", "0", "--site"])
        .arg(tmp.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(tmp.path().to_str().unwrap()), "{err}");
    assert!(err.contains("built first"), "{err}");
}
