//! Converted video playback (`playback.rs`): `/api/lib/<lib>/files/<id>/playback`
//! and `…/playback/info`, against the fake ffmpeg (`shoebox-fake-ffmpeg`, which
//! echoes its process id and arguments in the stream's `moov`) and, when
//! `SHOEBOX_FIXTURES` is set, the real one. The "videos" for the fake are
//! text files that say how it behaves (see the fake's docs).
//!
//! The tests of this file share one program folder (`SHOEBOX_HOME`, set once
//! for the process), as `libraries_readonly.rs` does, for the read-only library.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use common::*;
use serde_json::Value;
use shoebox::playback::{self, Settings};
use shoebox::{libraries, serve};

const FAKE: &str = env!("CARGO_BIN_EXE_shoebox-fake-ffmpeg");

/// The program folder of this process, made and put in the environment once.
fn home() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!("shoebox-it-{}-playback-home", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        // SAFETY: runs once, inside the OnceLock, before any test of this file starts a server.
        unsafe { std::env::set_var(libraries::HOME_ENV, &home) };
        home
    })
}

fn settings(ffmpeg: Option<PathBuf>) -> Settings {
    Settings {
        ffmpeg,
        budget: playback::BUDGET,
        ahead: playback::AHEAD,
        linger: Duration::from_millis(400),
        first_output: Duration::from_secs(3),
        videotoolbox: false,
    }
}

fn fake() -> Settings {
    settings(Some(FAKE.into()))
}

fn serve_with(lib: &Library, pin: Option<&str>, settings: Settings) -> serve::Server {
    home();
    serve::start(
        &serve::Options {
            root: lib.root.clone(),
            more_roots: Vec::new(),
            db: None,
            port: 0,
            lan: false,
            pin: pin.map(str::to_string),
            reveal: None,
            recognizer: None,
            regroup: REGROUP_AT_ONCE,
            hold: None,
            slow: None,
            playback: Some(settings),
        },
        false,
    )
    .unwrap()
}

/// A library with fake videos (`rel`, the fake's lines), scanned.
fn library(test: &str, videos: &[(&str, &str)]) -> Library {
    home();
    let lib = Library::new(test);
    for (rel, script) in videos {
        match script.strip_prefix('!') {
            // Not a fake video: as it is.
            Some(raw) => lib.write(rel, raw.as_bytes()),
            None => lib.write(rel, format!("shoebox-fake-video\n{script}\n").as_bytes()),
        }
    }
    lib.scan_opts(true, false, false);
    lib
}

/// The server's own start-up work (grouping faces) has written its index.
fn settled(addr: SocketAddr) {
    wait_for(30, "the grouping at start", || {
        let c = get(addr, "/api/info").json()["clusters"].clone();
        c["stale"] == false && c["running"] == false && c["state"] == "done"
    });
}

fn info(addr: SocketAddr) -> Value {
    get(addr, "/api/info").json()["playback"].clone()
}

/// Wait for `what` (no fixed sleeps): polls until it holds or `secs` pass.
fn wait_for(secs: u64, what: &str, mut cond: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(secs);
    while !cond() {
        assert!(Instant::now() < until, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(unix)]
fn alive(pid: u64) -> bool {
    // A process not reaped yet (a zombie) still counts.
    unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
}

#[cfg(not(unix))]
fn alive(_pid: u64) -> bool {
    false
}

// ---------------------------------------------------------------- a streaming client

/// A reply read as it comes, which may be cut off.
struct Open {
    s: TcpStream,
    status: u16,
    headers: Vec<(String, String)>,
    raw: Vec<u8>,
    eof: bool,
}

fn open(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Open {
    try_open(addr, path, headers).expect("no reply header")
}

/// `None` when the connection closed before the reply's header (a reply cut
/// off right after its first bytes may lose them all).
fn try_open(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Option<Open> {
    let path = scoped_path(addr, path);
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    let mut head = format!("GET {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
        head.push_str("Host: localhost\r\n");
    }
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    s.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    let split = loop {
        if let Some(p) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            break p;
        }
        let n = loop {
            match s.read(&mut buf) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                r => break r.unwrap(),
            }
        };
        if n == 0 {
            return None;
        }
        raw.extend_from_slice(&buf[..n]);
    };
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let headers = lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect();
    Some(Open { s, status, headers, raw: raw[split + 4..].to_vec(), eof: false })
}

/// `/api/…` with the library's id, as `common::request` sends it.
fn scoped_path(addr: SocketAddr, path: &str) -> String {
    static IDS: OnceLock<std::sync::Mutex<BTreeMap<SocketAddr, String>>> = OnceLock::new();
    let ids = IDS.get_or_init(Default::default);
    let known = ids.lock().unwrap().get(&addr).cloned();
    let id = known.unwrap_or_else(|| {
        let id = get(addr, "/api/libraries").json()[0]["id"].as_str().unwrap().to_string();
        ids.lock().unwrap().insert(addr, id.clone());
        id
    });
    format!("/api/lib/{id}/{}", &path["/api/".len()..])
}

impl Open {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn chunked(&self) -> bool {
        self.header("transfer-encoding").is_some_and(|v| v.contains("chunked"))
    }

    /// The body so far, and whether it ended properly.
    fn body(&self) -> (Vec<u8>, bool) {
        if !self.chunked() {
            return (self.raw.clone(), self.eof);
        }
        let mut out = Vec::new();
        let mut data = &self.raw[..];
        loop {
            let Some(end) = data.windows(2).position(|w| w == b"\r\n") else { return (out, false) };
            let size = usize::from_str_radix(std::str::from_utf8(&data[..end]).unwrap().split(';').next().unwrap(), 16).unwrap();
            if size == 0 {
                return (out, true);
            }
            if data.len() < end + 2 + size + 2 {
                out.extend_from_slice(&data[end + 2..data.len().min(end + 2 + size)]);
                return (out, false);
            }
            out.extend_from_slice(&data[end + 2..end + 2 + size]);
            data = &data[end + 2 + size + 2..];
        }
    }

    fn read_more(&mut self) -> bool {
        let mut buf = [0u8; 65536];
        let mut read = self.s.read(&mut buf);
        while read.as_ref().is_err_and(|e| e.kind() == std::io::ErrorKind::Interrupted) {
            read = self.s.read(&mut buf);
        }
        match read {
            Ok(0) | Err(_) => {
                self.eof = true;
                false
            }
            Ok(n) => {
                self.raw.extend_from_slice(&buf[..n]);
                true
            }
        }
    }

    /// Read until the body holds at least `n` bytes (or it ends).
    fn read_at_least(&mut self, n: usize) -> Vec<u8> {
        while self.body().0.len() < n && self.read_more() {}
        self.body().0
    }

    /// Read to the end: (body, ended properly).
    fn finish(mut self) -> (Vec<u8>, bool) {
        while self.read_more() {}
        self.body()
    }

    /// Read to the end, but for at most `secs`: (body, ended properly), or
    /// `None` when it was still going then.
    fn finish_within(mut self, secs: u64) -> Option<(Vec<u8>, bool)> {
        let until = Instant::now() + Duration::from_secs(secs);
        self.s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let mut buf = [0u8; 65536];
        while Instant::now() < until {
            match self.s.read(&mut buf) {
                Ok(0) => return Some(self.body()),
                Ok(n) => self.raw.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted) => {}
                Err(_) => return Some(self.body()),
            }
        }
        None
    }

    fn json(self) -> Value {
        let (b, _) = self.finish();
        serde_json::from_slice(&b).unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&b)))
    }
}

// ---------------------------------------------------------------- the stream's boxes

/// The top-level boxes of a stream: (type, whole box).
fn boxes(b: &[u8]) -> Vec<(String, &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= b.len() {
        let mut size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        if size == 1 {
            size = u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap()) as usize;
        }
        assert!(size >= 8 && at + size <= b.len(), "broken box at {at}");
        out.push((String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned(), &b[at..at + size]));
        at += size;
    }
    assert_eq!(at, b.len(), "the stream ends inside a box");
    out
}

/// The kinds of the top-level boxes that came whole (a stream cut off ends inside one).
fn whole_boxes(b: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 16 <= b.len() {
        let mut size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        if size == 1 {
            size = u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap()) as usize;
        }
        if size < 8 || at + size > b.len() {
            break;
        }
        out.push(String::from_utf8_lossy(&b[at + 4..at + 8]).into_owned());
        at += size;
    }
    out
}

/// The kinds in order, folding the fragments: `["ftyp", "moov", "moof", "mdat", …]`.
fn kinds(b: &[u8]) -> Vec<String> {
    boxes(b).into_iter().map(|(k, _)| k).collect()
}

/// The fake's echo in the `moov`: its pid and arguments.
fn echo(stream: &[u8]) -> (u64, Vec<String>) {
    let at = stream.windows(4).position(|w| w == b"echo").expect("no echo");
    let size = u32::from_be_bytes(stream[at - 4..at].try_into().unwrap()) as usize;
    let v: Value = serde_json::from_slice(&stream[at + 4..at - 4 + size]).unwrap();
    let args = v["args"].as_array().unwrap().iter().map(|a| a.as_str().unwrap().to_string()).collect();
    (v["pid"].as_u64().unwrap(), args)
}

/// The video track's time of each fragment (seconds of the stream's clock).
fn times(stream: &[u8]) -> Vec<f64> {
    let all = boxes(stream);
    let moov = all.iter().find(|(k, _)| k == "moov").unwrap().1;
    let tracks = playback::tracks(&moov[8..]);
    all.iter().filter(|(k, _)| k == "moof").map(|(_, m)| playback::moof_time(&m[8..], &tracks).unwrap()).collect()
}

fn arg_after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.iter().position(|a| a == flag).map(|i| args[i + 1].as_str())
}

fn unchanged(lib: &Library, before: &BTreeMap<PathBuf, (shoebox::fingerprint::Stamp, String)>) {
    assert_eq!(&lib.snapshot(), before, "an original changed");
}

// ---------------------------------------------------------------- tests

#[test]
fn a_fragmented_mp4_with_the_start_passed_on() {
    let lib = library("pb-stream", &[("Clips/a clip.mov", "duration=10")]);
    let before = lib.snapshot();
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let id = id_of(&lib, "Clips/a clip.mov");

    // ?start= goes to ffmpeg's -ss; the stream's own times start at 0, X-Start says from where.
    let r = open(addr, &format!("/api/files/{id}/playback?start=6.5"), &[]);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-type"), Some("video/mp4"));
    assert_eq!(r.header("cache-control"), Some("no-store"));
    assert_eq!((r.header("x-start"), r.header("x-reused")), (Some("6.5"), Some("0")));
    let (body, complete) = r.finish();
    assert!(complete);
    assert_eq!(kinds(&body), ["ftyp", "moov", "moof", "mdat", "moof", "mdat"]);
    assert_eq!(times(&body), [0.0, 2.0]);
    let (_, args) = echo(&body);
    let path = lib.root.canonicalize().unwrap().join("Clips/a clip.mov");
    assert_eq!(arg_after(&args, "-ss"), Some("6.5"));
    assert_eq!(arg_after(&args, "-i"), Some(path.to_str().unwrap()), "the indexed path, as one argument");
    let expected = playback::args(&path, 6.5, playback::Encoder::Libx264);
    assert_eq!(args, expected.iter().map(|a| a.to_str().unwrap()).collect::<Vec<_>>());

    // From 0 (before that buffer): a new conversion without -ss.
    let r = open(addr, &format!("/api/files/{id}/playback?start=0"), &[]);
    assert_eq!((r.status, r.header("x-start"), r.header("x-reused")), (200, Some("0"), Some("0")));
    let (body, complete) = r.finish();
    assert!(complete);
    let k = kinds(&body);
    assert_eq!(&k[..2], ["ftyp", "moov"]);
    assert_eq!(k.len(), 2 + 2 * 5);
    assert!(k[2..].chunks(2).all(|p| p == ["moof", "mdat"]), "{k:?}");
    assert_eq!(times(&body), [0.0, 2.0, 4.0, 6.0, 8.0]);
    let (_, args) = echo(&body);
    assert_eq!(arg_after(&args, "-ss"), None, "no -ss from 0");
    assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
    assert_eq!(args.last().map(String::as_str), Some("pipe:1"));

    let s = info(addr);
    assert_eq!((s["conversions"].as_u64(), s["runs"].as_u64(), s["reused"].as_u64()), (Some(2), Some(2), Some(0)));
    assert_eq!(s["dropped"], 1, "the first buffer went for the earlier start");
    server.stop().unwrap();
    unchanged(&lib, &before);
}

#[test]
fn a_start_inside_the_buffer_is_served_from_memory() {
    let lib = library("pb-reuse", &[("a.mov", "duration=20\nbytes=3000")]);
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");

    let (first, _) = open(addr, &format!("/api/files/{id}/playback"), &[]).finish();
    let (pid, _) = echo(&first);
    for start in ["0", "4", "5.9", "19.5"] {
        let r = open(addr, &format!("/api/files/{id}/playback?start={start}"), &[]);
        assert_eq!((r.status, r.header("x-reused"), r.header("x-start")), (200, Some("1"), Some("0")), "start {start}");
        let (body, complete) = r.finish();
        assert!(complete);
        assert_eq!(echo(&body).0, pid, "the header of the first run: no second ffmpeg");
        let t = start.parse::<f64>().unwrap();
        let first_t = (t / 2.0).floor() * 2.0;
        assert_eq!(times(&body)[0], first_t.min(18.0), "start {start} begins with its fragment");
        assert!(first.ends_with(&body[body.len() - 3000..]), "the same bytes");
    }
    let s = info(addr);
    assert_eq!((s["conversions"].as_u64(), s["runs"].as_u64(), s["reused"].as_u64()), (Some(1), Some(1), Some(4)));
    assert!(s["running"] == false && s["bytes"].as_u64().unwrap() > 10 * 3000, "{s}");
    assert_eq!((s["start"].as_f64(), s["end"].as_f64()), (Some(0.0), Some(20.0)));
    server.stop().unwrap();
}

#[test]
fn another_video_or_an_earlier_start_drops_the_buffer() {
    let lib = library("pb-drop", &[("a.mov", "duration=20"), ("b.mov", "duration=8")]);
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let (a, b) = (id_of(&lib, "a.mov"), id_of(&lib, "b.mov"));
    let count = |key: &str| info(addr)[key].as_u64().unwrap();

    let (x, _) = open(addr, &format!("/api/files/{a}/playback?start=10"), &[]).finish();
    assert_eq!(count("conversions"), 1);
    let r = open(addr, &format!("/api/files/{a}/playback?start=2"), &[]);
    assert_eq!((r.header("x-reused"), r.header("x-start")), (Some("0"), Some("2")), "before the buffer: a new conversion");
    let (y, _) = r.finish();
    assert_ne!(echo(&x).0, echo(&y).0);
    assert_eq!((count("conversions"), count("dropped")), (2, 1));
    let r = open(addr, &format!("/api/files/{b}/playback"), &[]);
    assert_eq!((r.status, r.header("x-reused")), (200, Some("0")));
    let (z, _) = r.finish();
    assert_eq!(times(&z).len(), 4);
    assert_eq!((count("conversions"), count("dropped")), (3, 2));
    // a.mov's buffer is gone: asking again converts again.
    let r = open(addr, &format!("/api/files/{a}/playback?start=3"), &[]);
    assert_eq!(r.header("x-reused"), Some("0"));
    drop(r);
    assert_eq!(count("conversions"), 4);
    server.stop().unwrap();
}

/// A reader that stops reading holds the fragments it still has to send;
/// over the budget ffmpeg then waits instead of the buffer growing, and the
/// fast reader waits with it. Once the slow one reads on, both get it all.
#[test]
fn the_budget_holds_with_a_slow_and_a_fast_reader() {
    const FRAGMENT: usize = 1 << 20;
    // The second reader comes before the first fragment, so both start at 0.
    let lib = library("pb-budget", &[("a.mov", &format!("duration=120\nbytes={FRAGMENT}\nfirst_delay_ms=1500"))]);
    let budget = 4 << 20;
    let server = serve_with(&lib, None, Settings { budget, ahead: 10_000.0, ..fake() });
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");

    let mut slow = open(addr, &format!("/api/files/{id}/playback"), &[]);
    slow.read_at_least(1);
    let fast = std::thread::spawn(move || {
        let r = open(addr, &format!("/api/files/{id}/playback?start=0"), &[]);
        assert_eq!(r.header("x-reused"), Some("1"));
        r.finish()
    });
    // 60 MB of video does not fit the sockets: ffmpeg waits for the slow reader.
    wait_for(30, "ffmpeg to wait", || info(addr)["paused"] == true);
    let s = info(addr);
    assert!(s["bytes"].as_u64().unwrap() as usize <= budget + 2 * FRAGMENT, "{s}");
    assert!(s["end"].as_f64().unwrap() < 100.0, "{s}");
    let (all_slow, complete) = slow.finish();
    assert!(complete);
    let (all_fast, complete) = fast.join().unwrap();
    assert!(complete);
    assert_eq!(times(&all_slow).len(), 60);
    assert_eq!(all_slow, all_fast, "both got all of it, in order");
    let s = info(addr);
    assert!(s["peak_bytes"].as_u64().unwrap() as usize <= budget + 2 * FRAGMENT + 65536, "{s}");
    assert!(s["evicted"].as_u64().unwrap() > 40, "{s}");
    server.stop().unwrap();
}

/// ffmpeg waits when it is far ahead of what was sent, and goes on when the reader does.
#[test]
fn ffmpeg_waits_when_far_ahead_of_what_was_sent() {
    let lib = library("pb-ahead", &[("a.mov", &format!("duration=400\nbytes={}", 256 << 10))]);
    let server = serve_with(&lib, None, Settings { ahead: 30.0, ..fake() });
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");
    let mut r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    r.read_at_least(1);
    wait_for(30, "ffmpeg to wait", || info(addr)["paused"] == true);
    let end = info(addr)["end"].as_f64().unwrap();
    assert!(end < 300.0, "stopped well before the end: {end}");
    let (body, complete) = r.finish();
    assert!(complete);
    assert_eq!(times(&body).len(), 200);
    server.stop().unwrap();
}

#[test]
fn ffmpeg_is_killed_after_the_last_reader_closed() {
    let lib = library("pb-linger", &[("a.mov", "duration=3600\ndelay_ms=20")]);
    let before = lib.snapshot();
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");
    let mut r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    let (pid, _) = echo(&r.read_at_least(2000));
    assert!(alive(pid) || cfg!(not(unix)));
    assert_eq!(info(addr)["running"], true);
    drop(r);
    wait_for(10, "ffmpeg to be stopped", || info(addr)["running"] == false);
    wait_for(5, "ffmpeg to be reaped", || !alive(pid));
    let s = info(addr);
    assert_eq!((s["dropped"].as_u64(), s["bytes"].as_u64(), s["readers"].as_u64()), (Some(1), Some(0), Some(0)));
    // Its buffer went with it: the same start converts again.
    let r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    assert_eq!(r.header("x-reused"), Some("0"));
    drop(r);
    server.stop().unwrap();
    unchanged(&lib, &before);
}

#[test]
fn stopping_the_server_with_an_open_stream_kills_ffmpeg() {
    let lib = library("pb-stop", &[("a.mov", "duration=3600\ndelay_ms=20")]);
    let server = serve_with(&lib, None, Settings { linger: Duration::from_secs(600), ..fake() });
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");
    let mut r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    let (pid, _) = echo(&r.read_at_least(2000));
    let t = Instant::now();
    server.stop().unwrap();
    assert!(t.elapsed() < Duration::from_secs(10), "the open stream held the server: {:?}", t.elapsed());
    assert!(!alive(pid), "ffmpeg killed and reaped by stop");
    let (_, complete) = r.finish();
    assert!(!complete, "the stream was cut off, not ended");
}

#[test]
fn another_video_gets_503_and_a_seek_cuts_off_the_old_reply() {
    let lib = library("pb-busy", &[("a.mov", "duration=3600\ndelay_ms=20"), ("b.mov", "duration=10")]);
    let server = serve_with(&lib, None, Settings { linger: Duration::from_secs(600), ..fake() });
    let addr = server.addr;
    let (a, b) = (id_of(&lib, "a.mov"), id_of(&lib, "b.mov"));

    let mut playing = open(addr, &format!("/api/files/{a}/playback"), &[]);
    let (pid, _) = echo(&playing.read_at_least(2000));
    let t = Instant::now();
    let refused = open(addr, &format!("/api/files/{b}/playback"), &[]);
    assert_eq!(refused.status, 503);
    assert!(t.elapsed() >= Duration::from_millis(900), "waited for a crossing abort first");
    let msg = refused.json()["error"].as_str().unwrap().to_string();
    assert!(msg.contains("another video"), "{msg}");
    assert_eq!(info(addr)["refused"], 1);
    assert!(alive(pid) || cfg!(not(unix)), "the playing one goes on");

    // A seek in the same video, outside the buffer: never 503; the old reply is cut off.
    let seek = open(addr, &format!("/api/files/{a}/playback?start=1800"), &[]);
    assert_eq!((seek.status, seek.header("x-reused"), seek.header("x-start")), (200, Some("0"), Some("1800")));
    let (_, complete) = playing.finish();
    assert!(!complete, "the old reply was cut off");
    wait_for(5, "the old ffmpeg to be reaped", || !alive(pid));

    // The player of b.mov tries again while a.mov's is closed meanwhile: it
    // waits for that crossing abort and plays.
    let closer = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        drop(seek);
    });
    let r = open(addr, &format!("/api/files/{b}/playback"), &[]);
    assert_eq!(r.status, 200);
    closer.join().unwrap();
    let (body, complete) = r.finish();
    assert!(complete && times(&body).len() == 5);
    server.stop().unwrap();
}

#[test]
fn refusals() {
    let lib = library(
        "pb-refuse",
        &[("a.mov", "duration=10"), ("fails.mov", "mode=fail"), ("changed.mov", "duration=10"), ("garbage.mov", "!not a video at all")],
    );
    let garbage_id = id_of(&lib, "garbage.mov");
    let server = serve_with(&lib, Some("4711"), fake());
    let addr = server.addr;
    let (a, fails, changed) = (id_of(&lib, "a.mov"), id_of(&lib, "fails.mov"), id_of(&lib, "changed.mov"));
    let photo = id_of(&lib, "Familie/Weihnachten/DSC_2001.jpg");
    let status = |path: &str| get(addr, path).status;

    for bad in ["-1", "abc", "NaN", "inf", "1e3", "", "10.01", "11"] {
        assert_eq!(status(&format!("/api/files/{a}/playback?start={bad}")), 400, "start={bad}");
    }
    assert_eq!(status(&format!("/api/files/{a}/playback?start=10")), 200, "the very end is allowed");
    for path in ["playback", "playback/info"] {
        assert_eq!(status(&format!("/api/files/999999/{path}")), 404);
        assert_eq!(status(&format!("/api/files/{photo}/{path}")), 404, "not a video");
        assert_eq!(status(&format!("/api/files/abc/{path}")), 400);
    }
    // 409: not what the index says.
    std::fs::write(lib.path("changed.mov"), b"shoebox-fake-video\nduration=12\n").unwrap();
    for path in ["playback", "playback/info"] {
        let r = get(addr, &format!("/api/files/{changed}/{path}"));
        assert_eq!(r.status, 409, "{path}");
    }
    // 500, without ffmpeg's words (they name the path).
    for id in [fails, garbage_id] {
        let r = get(addr, &format!("/api/files/{id}/playback"));
        assert_eq!(r.status, 500);
        let msg = r.json()["error"].as_str().unwrap().to_string();
        assert!(!msg.contains(lib.root.to_str().unwrap()) && !msg.contains(".mov") && !msg.contains("Invalid"), "{msg}");
    }
    // 403 for a device on the network, logged in with the PIN.
    let evil = ("Host", "photos.evil.example");
    let login = request(addr, "POST", "/api/login", &[evil, ("Content-Type", "application/json")], br#"{"pin":"4711"}"#);
    let cookie = login.header("set-cookie").unwrap().split(';').next().unwrap().to_string();
    let lan = [evil, ("Cookie", cookie.as_str())];
    assert_eq!(request(addr, "GET", "/api/info", &lan, b"").json()["playback"]["available"], false);
    for path in ["playback", "playback/info"] {
        assert_eq!(request(addr, "GET", &format!("/api/files/{a}/{path}"), &lan, b"").status, 403);
    }
    let s = info(addr);
    assert_eq!(s["available"], true);
    server.stop().unwrap();

    // 501 without ffmpeg, and with one that cannot make H.264; no hang.
    let server = serve_with(&lib, None, settings(None));
    assert_eq!(info(server.addr)["available"], false);
    for path in ["playback", "playback/info"] {
        let r = get(server.addr, &format!("/api/files/{a}/{path}"));
        assert_eq!(r.status, 501, "{path}");
        assert!(r.json()["error"].as_str().unwrap().contains("ffmpeg"));
    }
    server.stop().unwrap();
    let dir = tool_dir(&lib, "nox264");
    let server = serve_with(&lib, None, settings(Some(dir.join(exe("ffmpeg-nox264")))));
    let r = get(server.addr, &format!("/api/files/{a}/playback"));
    assert_eq!(r.status, 501);
    assert!(r.json()["error"].as_str().unwrap().contains("H.264"));
    server.stop().unwrap();
}

fn exe(name: &str) -> String {
    format!("{name}{}", std::env::consts::EXE_SUFFIX)
}

/// A folder of its own with a copy of the fake under a name that changes
/// what it lists (`vt`, `nox264`), outside the library.
fn tool_dir(lib: &Library, kind: &str) -> PathBuf {
    let dir = lib.root.with_file_name(format!("{}-tools", lib.root.file_name().unwrap().to_string_lossy()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(FAKE, dir.join(exe(&format!("ffmpeg-{kind}")))).unwrap();
    dir
}

/// The pids of the processes running the program `exe` (Linux; elsewhere
/// none are found).
fn running(exe: &Path) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|c| c.split(|&b| b == 0).next() == Some(exe.as_os_str().as_encoded_bytes()))
        })
        .collect()
}

#[test]
fn a_hanging_encoder_listing_is_killed_not_waited_for() {
    let lib = library("pb-hang-list", &[("a.mov", "duration=4\nvt=ok")]);
    for kind in ["hangenc", "vt-hanghw"] {
        let dir = tool_dir(&lib, kind);
        let ffmpeg = dir.join(exe(&format!("ffmpeg-{kind}")));
        let s = Settings { videotoolbox: true, first_output: Duration::from_secs(1), ..settings(Some(ffmpeg.clone())) };
        let server = serve_with(&lib, None, s);
        let t = Instant::now();
        let r = open(server.addr, &format!("/api/files/{}/playback", id_of(&lib, "a.mov")), &[]);
        assert_eq!(r.status, 200, "{kind}");
        let (body, complete) = r.finish();
        assert!(complete, "{kind}");
        assert!(t.elapsed() < Duration::from_secs(10), "{kind}: waited {:?}", t.elapsed());
        // No listing to go by: libx264, as when it cannot be read; without
        // `-hwaccels` VideoToolbox decodes in software.
        let args = echo(&body).1;
        if kind == "hangenc" {
            assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
        } else {
            assert_eq!(arg_after(&args, "-c:v"), Some("h264_videotoolbox"));
            assert!(!args.iter().any(|a| a == "-hwaccel"), "{args:?}");
        }
        wait_for(10, "ffmpeg to be done", || info(server.addr)["running"] == false);
        assert_eq!(running(&ffmpeg), Vec::<u32>::new(), "{kind}: the hanging listing is killed");
        server.stop().unwrap();
    }
}

#[test]
fn a_hanging_ffmpeg_is_killed_not_waited_for() {
    let lib = library(
        "pb-hang",
        &[("broken.mov", "mode=broken"), ("silent.mov", "mode=silent"), ("probe.mov", "mode=hang-probe"), ("late.mov", "mode=fail-late\nduration=30")],
    );
    let server = serve_with(&lib, None, Settings { first_output: Duration::from_secs(1), ..fake() });
    let addr = server.addr;
    let id = |p| id_of(&lib, p);

    // A broken box after the header: the reply is cut off, ffmpeg killed.
    let t = Instant::now();
    if let Some(mut r) = try_open(addr, &format!("/api/files/{}/playback", id("broken.mov")), &[]) {
        assert_eq!(r.status, 200, "{:?}", String::from_utf8_lossy(&r.raw));
        let got = r.read_at_least(100);
        let (_, complete) = r.finish();
        assert!(!complete);
        if got.len() >= 100 {
            let (pid, _) = echo(&got);
            wait_for(5, "the broken ffmpeg to be reaped", || !alive(pid));
        }
    }
    wait_for(5, "the broken ffmpeg to be stopped", || info(addr)["running"] == false);
    assert_eq!(info(addr)["conversions"], 1);
    // Nothing at all: 500 after `first_output`.
    let r = get(addr, &format!("/api/files/{}/playback", id("silent.mov")));
    assert_eq!(r.status, 500);
    // `-i` that never ends.
    let r = get(addr, &format!("/api/files/{}/playback/info", id("probe.mov")));
    assert_eq!(r.status, 500);
    assert!(t.elapsed() < Duration::from_secs(15), "{:?}", t.elapsed());
    // An error after two fragments: those two, then cut off.
    if let Some(r) = try_open(addr, &format!("/api/files/{}/playback", id("late.mov")), &[]) {
        assert_eq!(r.status, 200);
        let (body, complete) = r.finish();
        assert!(!complete);
        let whole = whole_boxes(&body);
        assert!(whole.iter().filter(|k| *k == "moof").count() <= 2, "no more than its two fragments: {whole:?}");
    }
    wait_for(5, "ffmpeg to be gone", || info(addr)["running"] == false);
    server.stop().unwrap();
}

#[test]
fn a_video_that_changes_while_it_is_converted_is_cut_off() {
    // Ten hours at 20 ms a fragment: the end of the run is far away, so only
    // the look while it runs can cut the stream off within seconds.
    let lib = library("pb-guard", &[("a.mov", "duration=36000\ndelay_ms=20")]);
    let server = serve_with(&lib, None, Settings { linger: Duration::from_secs(600), ..fake() });
    let addr = server.addr;
    let id = id_of(&lib, "a.mov");
    let mut r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    let (pid, _) = echo(&r.read_at_least(3000));
    // Touched (as a program that rewrites it would): same size, new mtime.
    set_mtime(&lib.path("a.mov"), 1_500_000_000_000_000_000);
    let (_, complete) = r.finish_within(10).expect("still streaming 10 s after the original changed");
    assert!(!complete, "cut off");
    wait_for(5, "ffmpeg to be killed", || !alive(pid) && info(addr)["running"] == false);
    assert_eq!(get(addr, &format!("/api/files/{id}/playback")).status, 409);
    server.stop().unwrap();
}

#[test]
fn info_says_duration_and_codecs() {
    let lib = library("pb-info", &[("a.mov", "duration=62.5"), ("mute.mts", "duration=3\nvideo=mpeg2video\naudio=none")]);
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let r = get(addr, &format!("/api/files/{}/playback/info", id_of(&lib, "a.mov")));
    assert_eq!(r.status, 200);
    assert_eq!(r.json(), serde_json::json!({ "duration": 62.5, "video": "hevc", "audio": "aac" }));
    let r = get(addr, &format!("/api/files/{}/playback/info", id_of(&lib, "mute.mts")));
    assert_eq!(r.json(), serde_json::json!({ "duration": 3.0, "video": "mpeg2video", "audio": null }));
    // The counters of /api/info, all there before anything played.
    let s = info(addr);
    for key in ["conversions", "runs", "reused", "dropped", "evicted", "refused", "fallbacks", "peak_bytes", "readers", "bytes"] {
        assert_eq!(s[key], 0, "{key}: {s}");
    }
    assert_eq!((s["running"].clone(), s["paused"].clone(), s["start"].clone(), s["encoder"].clone()), (false.into(), false.into(), Value::Null, Value::Null));
    // `info` starts no conversion; a play shows up in the next /api/info at once.
    let (_, _) = open(addr, &format!("/api/files/{}/playback", id_of(&lib, "mute.mts")), &[]).finish();
    let s = info(addr);
    assert_eq!((s["conversions"].as_u64(), s["encoder"].as_str(), s["end"].as_f64()), (Some(1), Some("libx264"), Some(4.0)));
    server.stop().unwrap();
}

#[test]
fn a_head_request_starts_no_conversion() {
    let lib = library("pb-head", &[("a.mov", "duration=10")]);
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    let a = id_of(&lib, "a.mov");
    for path in [format!("/api/files/{a}/playback"), format!("/api/files/{a}/playback?start=4")] {
        let r = request(addr, "HEAD", &path, &[], b"");
        assert_eq!(r.status, 405, "{path}");
        assert_eq!(r.header("allow"), Some("GET"));
    }
    let s = info(addr);
    assert_eq!((s["conversions"].as_u64(), s["runs"].as_u64(), s["running"].as_bool()), (Some(0), Some(0), Some(false)));
    // GET still converts.
    let (body, complete) = open(addr, &format!("/api/files/{a}/playback"), &[]).finish();
    assert!(complete && !body.is_empty());
    assert_eq!(info(addr)["conversions"], 1);
    server.stop().unwrap();
}

#[test]
fn videotoolbox_falls_back_to_libx264() {
    let lib = library(
        "pb-vt",
        &[
            ("fails.mov", "duration=6"),
            ("works.mov", "duration=6\nvt=ok"),
            ("old.avi", "duration=6\nvt=ok\nvideo=mjpeg\nsize=320x240"),
            ("small.mov", "duration=6\nvt=ok\nvideo=hevc\nsize=854x480"),
        ],
    );
    let dir = tool_dir(&lib, "vt");
    let server = serve_with(&lib, None, Settings { videotoolbox: true, ..settings(Some(dir.join(exe("ffmpeg-vt")))) });
    let addr = server.addr;

    // VideoToolbox fails before its first output: the same request gets libx264.
    let r = open(addr, &format!("/api/files/{}/playback", id_of(&lib, "fails.mov")), &[]);
    assert_eq!(r.status, 200);
    let (body, complete) = r.finish();
    assert!(complete);
    let args = echo(&body).1;
    assert_eq!(arg_after(&args, "-c:v"), Some("libx264"));
    assert!(!args.iter().any(|a| a.contains("videotoolbox")), "{args:?}");
    let s = info(addr);
    assert_eq!((s["runs"].as_u64(), s["fallbacks"].as_u64(), s["encoder"].as_str()), (Some(2), Some(1), Some("libx264")));

    let (body, _) = open(addr, &format!("/api/files/{}/playback?start=2", id_of(&lib, "works.mov")), &[]).finish();
    let args = echo(&body).1;
    assert_eq!(arg_after(&args, "-c:v"), Some("h264_videotoolbox"));
    assert_eq!(arg_after(&args, "-hwaccel"), Some("videotoolbox"));
    assert_eq!(times(&body), [0.0, 2.0]);
    let s = info(addr);
    assert_eq!((s["runs"].as_u64(), s["fallbacks"].as_u64(), s["encoder"].as_str()), (Some(3), Some(1), Some("h264_videotoolbox")));

    // An old or small video goes straight to libx264, though VideoToolbox
    // would work: one run, no fall-back.
    for name in ["old.avi", "small.mov"] {
        let (body, complete) = open(addr, &format!("/api/files/{}/playback", id_of(&lib, name)), &[]).finish();
        assert!(complete, "{name}");
        let args = echo(&body).1;
        assert_eq!(arg_after(&args, "-c:v"), Some("libx264"), "{name}");
        assert!(!args.iter().any(|a| a.contains("videotoolbox")), "{name}: {args:?}");
    }
    let s = info(addr);
    assert_eq!((s["runs"].as_u64(), s["fallbacks"].as_u64(), s["encoder"].as_str()), (Some(5), Some(1), Some("libx264")));
    server.stop().unwrap();

    // Not on this system (the setting off): libx264 only, VideoToolbox never asked.
    let server = serve_with(&lib, None, settings(Some(dir.join(exe("ffmpeg-vt")))));
    let (body, _) = open(server.addr, &format!("/api/files/{}/playback", id_of(&lib, "works.mov")), &[]).finish();
    assert_eq!(arg_after(&echo(&body).1, "-c:v"), Some("libx264"));
    assert_eq!(info(server.addr)["fallbacks"], 0);
    server.stop().unwrap();
}

type Listing = BTreeMap<PathBuf, Option<(u64, Option<std::time::SystemTime>)>>;

/// What is under `dir` (to `depth`, not into what `skip` says): files with
/// size and mtime, folders by name.
fn listing(dir: &Path, depth: usize, skip: &dyn Fn(&Path) -> bool) -> Listing {
    walkdir::WalkDir::new(dir)
        .min_depth(1)
        .max_depth(depth)
        .into_iter()
        .filter_entry(|e| !skip(e.path()))
        .filter_map(Result::ok)
        .map(|e| {
            let file = e.file_type().is_file().then(|| e.metadata().ok()).flatten();
            (e.path().to_path_buf(), file.map(|m| (m.len(), m.modified().ok())))
        })
        .collect()
}

/// What a run may not change: the temp folder (other tests' libraries
/// aside), the program's folders, the working folder, the library with its index.
fn places(lib: &Library, ffmpeg: &Path) -> Vec<Listing> {
    // Other tests' folders (they run at the same time) and the folders macOS's
    // own services make there meanwhile (`com.apple.Maps.mapssyncd`); a file
    // is never skipped.
    let other_tests = |p: &Path| {
        p.is_dir()
            && p.file_name().is_some_and(|n| {
                let n = n.to_string_lossy();
                n.starts_with("shoebox-") || (cfg!(target_os = "macos") && n.starts_with("com.apple."))
            })
    };
    let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
    vec![
        // Only which names are there: other programs write their own files
        // in the temp folder meanwhile; a file ffmpeg made would be a new name.
        listing(&std::env::temp_dir(), 1, &other_tests).into_keys().map(|k| (k, None)).collect(),
        listing(&exe_dir, 1, &|_| false),
        listing(ffmpeg.parent().unwrap(), 1, &|_| false),
        listing(&std::env::current_dir().unwrap(), 1, &|_| false),
        listing(&lib.root, usize::MAX, &|_| false),
    ]
}

fn same_places(before: &[Listing], after: &[Listing]) {
    for (b, a) in before.iter().zip(after) {
        let gone: Vec<_> = b.iter().filter(|(k, v)| a.get(*k) != Some(v)).collect();
        let new: Vec<_> = a.iter().filter(|(k, v)| b.get(*k) != Some(v)).collect();
        assert!(gone.is_empty() && new.is_empty(), "before: {gone:?}\nafter: {new:?}");
    }
}

fn play_everything(addr: SocketAddr, id: i64) {
    let (body, complete) = open(addr, &format!("/api/files/{id}/playback"), &[]).finish();
    assert!(complete && times(&body).len() > 1);
    assert_eq!(get(addr, &format!("/api/files/{id}/playback/info")).status, 200);
    let mut r = open(addr, &format!("/api/files/{id}/playback?start=4"), &[]);
    r.read_at_least(100);
    drop(r);
}

#[test]
fn nothing_is_written_anywhere() {
    let lib = library("pb-nothing", &[("a.mov", "duration=12")]);
    let server = serve_with(&lib, None, fake());
    let id = id_of(&lib, "a.mov");
    settled(server.addr);
    let before = places(&lib, Path::new(FAKE));
    play_everything(server.addr, id);
    wait_for(10, "ffmpeg to be stopped", || info(server.addr)["running"] == false);
    same_places(&before, &places(&lib, Path::new(FAKE)));
    server.stop().unwrap();
}

#[test]
fn a_video_in_a_read_only_library_plays() {
    let lib = Library::new("pb-readonly");
    lib.write("a.mov", b"shoebox-fake-video\nduration=6\n");
    libraries::add(home(), "Playback share", &lib.root).unwrap();
    lib.scan_opts(true, false, false);
    assert!(!lib.root.join(".shoebox").exists());
    let before = lib.snapshot();
    let index = shoebox::db::default_path(&lib.root);
    let conn = rusqlite::Connection::open(&index).unwrap();
    let id: i64 = conn.query_row("SELECT id FROM files WHERE path_nfc = 'a.mov'", [], |r| r.get(0)).unwrap();
    drop(conn);
    let server = serve_with(&lib, None, fake());
    let addr = server.addr;
    assert_eq!(get(addr, "/api/info").json()["read_only"], true);
    settled(addr);
    let listed = (listing(&lib.root, usize::MAX, &|_| false), listing(index.parent().unwrap(), usize::MAX, &|_| false));
    play_everything(addr, id);
    wait_for(10, "ffmpeg to be stopped", || info(addr)["running"] == false);
    let after = (listing(&lib.root, usize::MAX, &|_| false), listing(index.parent().unwrap(), usize::MAX, &|_| false));
    assert_eq!(after, listed, "nothing in its folder (not even .shoebox), nothing in its index");
    server.stop().unwrap();
    unchanged(&lib, &before);
}

// ---------------------------------------------------------------- the real ffmpeg

/// The fixtures' H.264 video (12 s, 1280x720), with the real ffmpeg.
fn real(test: &str) -> Option<(Library, PathBuf)> {
    std::env::var_os("SHOEBOX_FIXTURES").filter(|f| !f.is_empty())?;
    let Some(ffmpeg) = shoebox::media::find_ffmpeg() else {
        eprintln!("SHOEBOX_FIXTURES is set, but there is no ffmpeg: the real-ffmpeg playback tests are skipped");
        return None;
    };
    home();
    let lib = Library::new(test);
    lib.scan_opts(true, false, false);
    Some((lib, ffmpeg))
}

#[test]
fn the_real_ffmpeg_makes_a_stream_from_the_start_asked_for() {
    let Some((lib, ffmpeg)) = real("pb-real-stream") else { return };
    let before = lib.snapshot();
    let s = Settings { videotoolbox: cfg!(target_os = "macos"), first_output: Duration::from_secs(30), ..settings(Some(ffmpeg.clone())) };
    let server = serve_with(&lib, None, s);
    let addr = server.addr;
    let id = id_of(&lib, "fixtures/2020-07 Urlaub Griechenland/VID_0003.mp4");
    let r = get(addr, &format!("/api/files/{id}/playback/info"));
    let info_reply = r.json();
    assert!((info_reply["duration"].as_f64().unwrap() - 12.0).abs() < 0.2, "{info_reply}");
    assert_eq!(info_reply["video"], "h264");

    settled(addr);
    let places_before = places(&lib, &ffmpeg);
    let r = open(addr, &format!("/api/files/{id}/playback"), &[]);
    assert_eq!(r.status, 200);
    let (body, complete) = r.finish();
    assert!(complete);
    let k = kinds(&body);
    assert_eq!(&k[..2], ["ftyp", "moov"]);
    assert!(k[2..].chunks(2).all(|p| p == ["moof", "mdat"]), "{k:?}");
    let t = times(&body);
    // A keyframe at least every 2 s (`-force_key_frames`), so a fragment
    // begins at each 2 s mark. libx264 may add one at a scene cut.
    let encoder = info(addr)["encoder"].clone();
    if cfg!(target_os = "macos") {
        // A 720p H.264 video suits VideoToolbox; with `-g 60` it makes no
        // keyframes between the marks (without, one every 0.4 s).
        assert_eq!(encoder, "h264_videotoolbox", "{t:?}");
        assert!(t.windows(2).all(|w| w[1] - w[0] > 1.5), "{encoder}: {t:?}");
    }
    assert!(t.len() >= 6 && t[0] == 0.0, "{encoder}: {t:?}");
    assert!(t.windows(2).all(|w| w[1] - w[0] < 2.1), "{encoder}: {t:?}");
    for mark in [2.0, 4.0, 6.0, 8.0, 10.0] {
        assert!(t.iter().any(|x| (x - mark).abs() < 0.1), "{encoder}: no fragment at {mark} s: {t:?}");
    }

    let r = open(addr, &format!("/api/files/{id}/playback?start=6"), &[]);
    assert_eq!(r.header("x-reused"), Some("1"), "inside the buffer");
    let (from6, _) = r.finish();
    assert!((times(&from6)[0] - 6.0).abs() < 0.2, "{:?}", times(&from6));
    assert_eq!(get(addr, &format!("/api/files/{id}/playback?start=13")).status, 400, "beyond the end");
    wait_for(30, "ffmpeg to be done", || info(addr)["running"] == false);
    same_places(&places_before, &places(&lib, &ffmpeg));
    server.stop().unwrap();
    unchanged(&lib, &before);
}

#[test]
fn the_real_ffmpeg_is_killed_when_the_reader_goes() {
    let Some((lib, ffmpeg)) = real("pb-real-kill") else { return };
    let before = lib.snapshot();
    let server = serve_with(&lib, None, Settings { first_output: Duration::from_secs(30), ..settings(Some(ffmpeg)) });
    let addr = server.addr;
    let id = id_of(&lib, "fixtures/2020-07 Urlaub Griechenland/VID_0003.mp4");
    let mut r = open(addr, &format!("/api/files/{id}/playback?start=4"), &[]);
    assert_eq!(r.header("x-start"), Some("4"));
    let got = r.read_at_least(64);
    assert_eq!(&got[4..8], b"ftyp");
    drop(r);
    wait_for(30, "ffmpeg to end", || info(addr)["running"] == false);
    server.stop().unwrap();
    unchanged(&lib, &before);
}
