//! Shared by the integration tests: a small library in a temp folder, with
//! the fixtures from `scripts/make-fixtures.sh` copied in when
//! `SHOEBOX_FIXTURES` points at them, and the guard snapshot.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;
use shoebox::fingerprint::{self, Stamp};
use shoebox::{scan, serve, verify};

pub const NFD_DIR: &str = "2019-08 Urlaub O\u{308}sterreich";
pub const NFC_DIR: &str = "2019-08 Urlaub \u{d6}sterreich";

pub struct Library {
    pub root: PathBuf,
}

impl Library {
    pub fn new(test: &str) -> Library {
        let root = std::env::temp_dir().join(format!("shoebox-it-{}-{test}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let lib = Library { root };

        if let Some(fixtures) = std::env::var_os("SHOEBOX_FIXTURES").filter(|f| !f.is_empty()) {
            copy_dir(Path::new(&fixtures), &lib.root.join("fixtures"));
        }
        lib.jpeg("2020-07 Urlaub Griechenland/IMG_0001.JPG", 1);
        lib.jpeg("2020-07 Urlaub Griechenland/IMG_0002.JPG", 2);
        lib.jpeg("Familie/Weihnachten/DSC_2001.jpg", 3);
        lib.jpeg(&format!("{NFD_DIR}/IMG_0100.JPG"), 4);
        lib.jpeg("Ordner mit Leerzeichen/Bild 1.jpeg", 5);
        image::RgbImage::from_fn(64, 48, |x, y| image::Rgb([x as u8, y as u8, 9]))
            .save(lib.path("Familie/Screenshot.png"))
            .unwrap();
        lib.write("2020-07 Urlaub Griechenland/._IMG_0001.JPG", b"AppleDouble");
        lib.write(".DS_Store", b"junk");
        lib.write(".Spotlight-V100/store.db", b"x");
        lib.write("Familie/notes.txt", b"not a photo");
        lib
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    pub fn write(&self, rel: &str, data: &[u8]) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, data).unwrap();
    }

    /// A real JPEG whose content depends on `seed`.
    pub fn jpeg(&self, rel: &str, seed: u8) {
        let p = self.path(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        image::RgbImage::from_fn(320, 240, |x, y| {
            image::Rgb([(x as u8).wrapping_mul(seed), (y as u8).wrapping_add(seed), seed.wrapping_mul(40)])
        })
        .save(p)
        .unwrap();
    }

    pub fn scan(&self) -> scan::Stats {
        self.scan_with(true, false)
    }

    pub fn scan_with(&self, full_hash: bool, forget_missing: bool) -> scan::Stats {
        self.scan_opts(full_hash, true, forget_missing)
    }

    pub fn scan_opts(&self, full_hash: bool, thumbs: bool, forget_missing: bool) -> scan::Stats {
        let stats =
            scan::run(&scan::Options { root: self.root.clone(), db: None, full_hash, thumbs, forget_missing }).unwrap();
        assert!(stats.skipped.is_empty(), "skipped: {:?}", stats.skipped);
        stats
    }

    pub fn verify(&self, quick: bool) -> verify::Report {
        verify::run(&verify::Options { root: self.root.clone(), db: None, quick, limit: None }).unwrap()
    }

    pub fn db(&self) -> Connection {
        Connection::open(self.path(".shoebox/library.db")).unwrap()
    }

    /// (id, full_hash, missing) of the record at an NFC path.
    pub fn record(&self, path_nfc: &str) -> Option<(i64, Option<String>, bool)> {
        self.db()
            .query_row(
                "SELECT id, full_hash, missing_since IS NOT NULL FROM files WHERE path_nfc = ?1",
                [path_nfc],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap()
    }

    /// The content key (`quick_hash`) of the file at an NFC path.
    pub fn record_key(&self, path_nfc: &str) -> String {
        self.db().query_row("SELECT quick_hash FROM files WHERE path_nfc = ?1", [path_nfc], |r| r.get(0)).unwrap()
    }

    pub fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// Size, timestamps and full hash of every file outside `.shoebox`.
    pub fn snapshot(&self) -> BTreeMap<PathBuf, (Stamp, String)> {
        walkdir::WalkDir::new(&self.root)
            .into_iter()
            .filter_entry(|e| e.file_name() != ".shoebox")
            .map(|e| e.unwrap())
            .filter(|e| e.file_type().is_file())
            .map(|e| {
                let p = e.path();
                (p.to_path_buf(), (fingerprint::stamp(p).unwrap(), fingerprint::full_hash(p).unwrap()))
            })
            .collect()
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

pub fn copy_dir(src: &Path, dst: &Path) {
    for entry in walkdir::WalkDir::new(src) {
        let entry = entry.unwrap();
        let target = dst.join(entry.path().strip_prefix(src).unwrap());
        if entry.file_type().is_dir() {
            fs::create_dir_all(&target).unwrap();
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

pub fn set_mtime(path: &Path, mtime_ns: i128) {
    let t = std::time::UNIX_EPOCH + Duration::from_nanos(mtime_ns as u64);
    fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

// ---------------------------------------------------------------- HTTP

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&self.body)))
    }
}

/// Library routes live under `/api/lib/{id}/`; the tests write `/api/…` and
/// this adds the id of the server at `addr` (asked once from
/// `/api/libraries`). `/raw/api/…` is sent as it is, to test the refusal.
fn scoped(addr: SocketAddr, path: &str) -> String {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static IDS: OnceLock<Mutex<HashMap<SocketAddr, String>>> = OnceLock::new();
    if let Some(raw) = path.strip_prefix("/raw") {
        return raw.to_string();
    }
    let global = ["/api/session", "/api/login", "/api/libraries", "/api/lib/"];
    if !path.starts_with("/api/") || global.iter().any(|g| path.starts_with(g)) {
        return path.to_string();
    }
    let ids = IDS.get_or_init(Default::default);
    let known = ids.lock().unwrap().get(&addr).cloned();
    let id = known.unwrap_or_else(|| {
        let r = send(addr, "GET /api/libraries HTTP/1.1\r\nConnection: close\r\nHost: localhost\r\n".to_string(), b"");
        let id = r.json()[0]["id"].as_str().unwrap().to_string();
        ids.lock().unwrap().insert(addr, id.clone());
        id
    });
    format!("/api/lib/{id}/{}", &path["/api/".len()..])
}

/// A bare HTTP/1.1 client, enough for these tests.
pub fn request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
    let path = &scoped(addr, path);
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\n", body.len());
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        head.push_str("Host: localhost\r\n");
    }
    // What the UI sends with every change; `bare_request` leaves it out.
    if method != "GET" {
        head.push_str("X-Shoebox: 1\r\n");
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    send(addr, head, body)
}

/// Like `request`, without the `X-Shoebox` header.
pub fn bare_request(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> Response {
    let path = &scoped(addr, path);
    let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\nContent-Length: {}\r\nHost: localhost\r\n", body.len());
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    send(addr, head, body)
}

fn send(addr: SocketAddr, mut head: String, body: &[u8]) -> Response {
    let mut s = TcpStream::connect(addr).unwrap();
    head.push_str("\r\n");
    // One write, so the server has the whole request when it answers. A
    // request refused before its body is read (no `X-Shoebox`) otherwise
    // races: the body arrives after the server closed, and the reset that
    // follows can make the read below fail (seen on macOS runners).
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    s.write_all(&req).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();

    let split = raw.windows(4).position(|w| w == b"\r\n\r\n").expect("no header end");
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    if headers.iter().any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked")) {
        body = dechunk(&body);
    }
    Response { status, headers, body }
}

fn dechunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let line_end = data.windows(2).position(|w| w == b"\r\n").unwrap();
        let size = usize::from_str_radix(std::str::from_utf8(&data[..line_end]).unwrap().split(';').next().unwrap(), 16)
            .unwrap();
        if size == 0 {
            return out;
        }
        out.extend_from_slice(&data[line_end + 2..line_end + 2 + size]);
        data = &data[line_end + 2 + size + 2..];
    }
}

pub fn get(addr: SocketAddr, path: &str) -> Response {
    request(addr, "GET", path, &[], b"")
}

/// POST a JSON body, as the UI does.
pub fn post(addr: SocketAddr, path: &str, body: &serde_json::Value) -> Response {
    request(addr, "POST", path, &[("Content-Type", "application/json")], body.to_string().as_bytes())
}

pub fn encode(s: &str) -> String {
    s.bytes()
        .map(|b| if b.is_ascii_alphanumeric() { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect()
}

/// The tests' rules for regrouping: after every card, and 300 ms after
/// anything else (`start_regrouping` for others).
pub const REGROUP_AT_ONCE: serve::RegroupRules =
    serve::RegroupRules { cards: 1, pause: std::time::Duration::from_millis(300), soon: std::time::Duration::from_millis(300) };

/// Like `start`, with the rules for regrouping.
pub fn start_regrouping(lib: &Library, regroup: serve::RegroupRules) -> serve::Server {
    serve::start(
        &serve::Options {
            root: lib.root.clone(),
            more_roots: Vec::new(),
            db: None,
            port: 0,
            lan: false,
            pin: None,
            reveal: None,
            recognizer: Some(env!("CARGO_BIN_EXE_shoebox-fake-recognizer").into()),
            regroup,
            hold: None, slow: None, playback: None,
        },
        false,
    )
    .unwrap()
}

pub fn start(lib: &Library, pin: Option<&str>) -> serve::Server {
    start_with(lib, pin, None)
}

/// Like `start`, with what "Show in Finder" runs (`None`: the real command).
pub fn start_with(lib: &Library, pin: Option<&str>, reveal: Option<serve::RevealFn>) -> serve::Server {
    serve::start(
        &serve::Options {
            root: lib.root.clone(),
            more_roots: Vec::new(),
            db: None,
            port: 0,
            lan: false,
            pin: pin.map(str::to_string),
            reveal,
            recognizer: Some(env!("CARGO_BIN_EXE_shoebox-fake-recognizer").into()),
            regroup: REGROUP_AT_ONCE,
            hold: None, slow: None, playback: None,
        },
        false,
    )
    .unwrap()
}

/// One server for several libraries (the first is the main one).
pub fn start_many(libs: &[&Library], extra_missing: &[&Path]) -> serve::Server {
    start_many_with(libs, extra_missing, None)
}

/// Like `start_many`, with what "Show in Finder" runs (`None`: the real command).
pub fn start_many_with(libs: &[&Library], extra_missing: &[&Path], reveal: Option<serve::RevealFn>) -> serve::Server {
    serve::start(
        &serve::Options {
            root: libs[0].root.clone(),
            more_roots: libs[1..].iter().map(|l| l.root.clone()).chain(extra_missing.iter().map(|p| p.to_path_buf())).collect(),
            db: None,
            port: 0,
            lan: false,
            pin: None,
            reveal,
            recognizer: Some(env!("CARGO_BIN_EXE_shoebox-fake-recognizer").into()),
            regroup: REGROUP_AT_ONCE,
            hold: None, slow: None, playback: None,
        },
        false,
    )
    .unwrap()
}

pub fn ids(timeline: &Value) -> Vec<i64> {
    timeline["ids"].as_array().unwrap().iter().map(|v| v.as_i64().unwrap()).collect()
}

pub fn id_of(lib: &Library, path_nfc: &str) -> i64 {
    lib.record(path_nfc).unwrap().0
}
