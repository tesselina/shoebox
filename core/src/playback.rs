//! Converted playback of videos the browser cannot play
//! (`docs/design/video-playback.md`).
//!
//! `ffmpeg` reads the original and writes a fragmented MP4 (H.264/AAC, the
//! longer side at most 1920, a keyframe every 2 s) to a pipe. Its output is cut
//! into the init segment (`ftyp` + `moov`) and fragments (`moof` + `mdat`, each
//! with the time its `tfdt` says) and kept in **one buffer in memory for the
//! whole server** (`Playback`, `App::playback`), so a seek inside what is
//! converted is served from RAM. Another video, or a start outside the buffer,
//! stops ffmpeg (SIGKILL), drops the buffer and starts again.
//!
//! Nothing is written anywhere: no temporary file, no log, no `-report`;
//! ffmpeg's stderr is kept in memory (and never shown: it holds paths). The
//! run is under the guard as every reader of originals (the semantics of
//! `fingerprint::read_unchanged`): the file matches the index before, and its
//! size, mtime and created time are the same while ffmpeg runs (looked at
//! every `GUARD_EVERY`) and after it ended or was stopped; otherwise the
//! stream is cut off with an error.
//!
//! The replies stream the fragments as they come. ffmpeg's pipe is not read
//! (so ffmpeg waits, using no CPU) while the buffer is more than `ahead`
//! seconds past what was sent to the furthest reader, while nobody reads, or
//! while the buffer is over its budget and every old fragment is still needed
//! by a reader. ffmpeg is killed `linger` after the last reader went, and when
//! the server stops (`shutdown`, which also reaps it).

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use serde::Serialize;
use tokio::sync::watch;

use crate::fingerprint::{self, Stamp};

/// The buffer's budget in bytes: several minutes of seeking back (the
/// browser keeps about 150 MB of its own; ffmpeg itself needs 400-720 MB).
pub const BUDGET: usize = 256 << 20;
/// ffmpeg waits while the buffer is this far (seconds of video) past what was
/// sent. Counted on what was sent, not played: between them are the socket's
/// and the browser's buffers (15-23 MB in the spike).
pub const AHEAD: f64 = 30.0;
/// ffmpeg is killed this long after the last reader closed.
pub const LINGER: Duration = Duration::from_secs(5);
/// A run that has given no header by then is stopped (never a hang).
pub const FIRST_OUTPUT: Duration = Duration::from_secs(30);
/// A request for another video waits this long for the reply of the one
/// being converted to be called off (the page aborts it when it moves on).
const CROSSING: Duration = Duration::from_secs(1);
/// A start this far past what is converted waits for it instead of restarting.
const REUSE_AHEAD: f64 = 10.0;
/// How often the original's stamp is looked at while ffmpeg runs.
const GUARD_EVERY: Duration = Duration::from_millis(500);
/// How much of ffmpeg's stderr is kept (in memory only).
const STDERR_KEEP: usize = 4096;
const READ_CHUNK: usize = 64 * 1024;

/// What the server is set up with (tests change all of it).
#[derive(Clone, Debug)]
pub struct Settings {
    /// `None`: no converted playback (501).
    pub ffmpeg: Option<PathBuf>,
    pub budget: usize,
    pub ahead: f64,
    pub linger: Duration,
    pub first_output: Duration,
    /// Try VideoToolbox (decode and encode) when this ffmpeg lists it: macOS.
    pub videotoolbox: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            ffmpeg: crate::media::find_ffmpeg(),
            budget: BUDGET,
            ahead: AHEAD,
            linger: LINGER,
            first_output: FIRST_OUTPUT,
            videotoolbox: cfg!(target_os = "macos"),
        }
    }
}

// ---------------------------------------------------------------- ffmpeg's arguments

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoder {
    Libx264,
    /// `h264_videotoolbox`, with `-hwaccel videotoolbox` for the decode when
    /// this ffmpeg lists it.
    VideoToolbox { hwaccel: bool },
}

impl Encoder {
    pub fn name(self) -> &'static str {
        match self {
            Encoder::Libx264 => "libx264",
            Encoder::VideoToolbox { .. } => "h264_videotoolbox",
        }
    }
}

/// Which encoder is tried first, and which one if that run fails before its
/// first output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plan {
    pub first: Encoder,
    pub fallback: Option<Encoder>,
}

/// The plan from `ffmpeg -encoders` and `ffmpeg -hwaccels` (`None` where the
/// listing could not be read). `None`: this ffmpeg cannot make H.264.
pub fn choose(encoders: Option<&str>, hwaccels: Option<&str>, videotoolbox: bool) -> Option<Plan> {
    let Some(encoders) = encoders else {
        // Nothing to go by: libx264, and its run says whether it is there.
        return Some(Plan { first: Encoder::Libx264, fallback: None });
    };
    let x264 = lists_encoder(encoders, "libx264");
    let vt = videotoolbox && lists_encoder(encoders, "h264_videotoolbox");
    let hwaccel = hwaccels.is_some_and(|h| {
        h.lines().skip_while(|l| !l.contains("acceleration methods")).skip(1).any(|l| l.trim() == "videotoolbox")
    });
    let fallback = x264.then_some(Encoder::Libx264);
    if vt {
        Some(Plan { first: Encoder::VideoToolbox { hwaccel }, fallback })
    } else {
        fallback.map(|first| Plan { first, fallback: None })
    }
}

/// VideoToolbox only for what it was made for: H.264 or HEVC of at least
/// 720 lines (a phone or camera video of today). Old and small videos
/// (MJPEG, H.263, MPEG-1/2/4, 640x480 and below, an unknown codec) go
/// straight to libx264, which is fast enough for them and decodes them all.
pub fn suits_videotoolbox(info: &MediaInfo) -> bool {
    matches!(info.video.as_deref(), Some("h264" | "hevc")) && info.height.is_some_and(|h| h >= 720)
}

impl Plan {
    /// The plan for one video: VideoToolbox only when the video suits it
    /// (`suits_videotoolbox`) or when it is the only encoder there is.
    pub fn for_video(self, info: &MediaInfo) -> Plan {
        match (self.first, self.fallback) {
            (Encoder::VideoToolbox { .. }, Some(software)) if !suits_videotoolbox(info) => {
                Plan { first: software, fallback: None }
            }
            _ => self,
        }
    }
}

/// A video encoder in `ffmpeg -encoders` (` V....D libx264  libx264 H.264 …`).
fn lists_encoder(listing: &str, name: &str) -> bool {
    listing.lines().any(|l| {
        let mut words = l.split_whitespace();
        matches!((words.next(), words.next()), (Some(flags), Some(n)) if flags.starts_with('V') && flags.len() == 6 && n == name)
    })
}

/// The scale filter: the longer side at most 1920 (a portrait 4K video
/// becomes 1080x1920, not 1920x3414), never enlarged.
pub const SCALE: &str = "scale=w='if(gte(iw,ih),min(1920,iw),-2)':h='if(gte(iw,ih),-2,min(1920,ih))'";

/// ffmpeg's arguments for converting `src` from `start` seconds on into a
/// fragmented MP4 on its stdout. Nothing else is written: no file, no report,
/// only errors on stderr.
pub fn args(src: &Path, start: f64, encoder: Encoder) -> Vec<OsString> {
    let mut a: Vec<OsString> = ["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error"].map(OsString::from).into();
    if let Encoder::VideoToolbox { hwaccel: true } = encoder {
        a.extend(["-hwaccel", "videotoolbox"].map(OsString::from));
    }
    if start > 0.0 {
        a.push("-ss".into());
        a.push(format_seconds(start).into());
    }
    a.push("-i".into());
    a.push(src.as_os_str().to_owned());
    // yadif only touches frames marked interlaced (old camcorder `.mts`).
    let vf = format!("yadif=deint=interlaced,{SCALE}");
    a.extend(["-map", "0:v:0", "-map", "0:a:0?", "-vf", &vf].map(OsString::from));
    match encoder {
        Encoder::Libx264 => a.extend(["-c:v", "libx264", "-preset", "veryfast", "-crf", "23"].map(OsString::from)),
        // `-g 60` next to the forced keyframes: without it VideoToolbox
        // makes a keyframe every 0.4 s, so every fragment is that short.
        Encoder::VideoToolbox { .. } => {
            a.extend(["-c:v", "h264_videotoolbox", "-b:v", "6M", "-g", "60"].map(OsString::from))
        }
    }
    a.extend(
        [
            "-pix_fmt",
            "yuv420p",
            // A keyframe every 2 s whatever the frame rate, so a fragment
            // (`frag_keyframe`) is about 2 s and a start waits for one.
            "-force_key_frames",
            "expr:gte(t,n_forced*2)",
            "-c:a",
            "aac",
            "-movflags",
            "frag_keyframe+empty_moov+default_base_moof",
            "-f",
            "mp4",
            "pipe:1",
        ]
        .map(OsString::from),
    );
    a
}

fn format_seconds(s: f64) -> String {
    let t = format!("{s:.3}");
    let t = t.trim_end_matches('0').trim_end_matches('.');
    t.to_string()
}

/// `?start=`: seconds, digits with at most one point (no sign, exponent,
/// `NaN` or `inf`). Missing is 0.
pub fn parse_start(raw: Option<&str>) -> Result<f64, String> {
    let Some(s) = raw else { return Ok(0.0) };
    let digits = s.bytes().filter(u8::is_ascii_digit).count();
    let points = s.bytes().filter(|&b| b == b'.').count();
    let well_formed = digits > 0
        && digits + points == s.len()
        && points <= 1
        && !s.starts_with('.')
        && !s.ends_with('.')
        && s.len() <= 16;
    match s.parse::<f64>() {
        Ok(v) if well_formed && v.is_finite() => Ok(v),
        _ => Err("start must be a number of seconds".into()),
    }
}

// ---------------------------------------------------------------- what `ffmpeg -i` says

/// The video to convert, as the index has it.
pub struct Video {
    /// Library and file id: the same key is the same video.
    pub key: String,
    pub path: PathBuf,
    pub size: u64,
    pub mtime_ns: i64,
}

/// What the page needs to know before it plays the converted stream.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MediaInfo {
    /// Seconds, from `Duration:` (`null` when ffmpeg names none).
    pub duration: Option<f64>,
    /// The codec of the first video stream (`hevc`, `mpeg2video`, …).
    pub video: Option<String>,
    /// The codec of the first audio stream (`aac`, `ac3`, …).
    pub audio: Option<String>,
    /// The size of the first video stream (`1920x1080`), for the choice of
    /// encoder only; not in the reply.
    #[serde(skip)]
    pub width: Option<u32>,
    #[serde(skip)]
    pub height: Option<u32>,
}

/// Read `ffmpeg -i`'s stderr (no ffprobe: one program is enough).
pub fn parse_probe(stderr: &str) -> MediaInfo {
    let duration = stderr.lines().find_map(|l| {
        let rest = l.trim_start().strip_prefix("Duration:")?.trim_start();
        let hms = rest.split(',').next()?.trim();
        let mut parts = hms.split(':');
        let (h, m, s) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() {
            return None;
        }
        let v = h.parse::<f64>().ok()? * 3600.0 + m.parse::<f64>().ok()? * 60.0 + s.parse::<f64>().ok()?;
        v.is_finite().then_some(v)
    });
    let stream = |kind: &str| {
        stderr.lines().filter(|l| l.trim_start().starts_with("Stream #0:") && !l.contains("(attached pic)")).find_map(|l| {
            let rest = &l[l.find(&format!(": {kind}: "))? + kind.len() + 4..];
            Some(rest)
        })
    };
    let codec = |kind: &str| {
        let name = stream(kind)?.split([' ', ',']).next()?.trim();
        (!name.is_empty()).then(|| name.to_string())
    };
    // `h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709), 1920x1080 [SAR 1:1 DAR 16:9], …`:
    // the first comma-separated part whose first word is digits, `x`, digits
    // (the tag `0x31637661` is never a part's first word).
    let size = stream("Video").and_then(|rest| {
        rest.split(',').find_map(|part| {
            let word = part.trim().split(' ').next()?;
            let (w, h) = word.split_once('x')?;
            let ok = |d: &str| !d.is_empty() && d.len() <= 5 && d.bytes().all(|b| b.is_ascii_digit());
            if !(ok(w) && ok(h)) {
                return None;
            }
            Some((w.parse().ok()?, h.parse().ok()?))
        })
    });
    MediaInfo {
        duration,
        video: codec("Video"),
        audio: codec("Audio"),
        width: size.map(|(w, _)| w),
        height: size.map(|(_, h)| h),
    }
}

// ---------------------------------------------------------------- MP4 boxes

/// One top-level box as it came (header included).
#[derive(Debug, PartialEq, Eq)]
pub struct RawBox {
    pub kind: [u8; 4],
    pub data: Vec<u8>,
}

/// Cuts a byte stream into top-level boxes, whatever the chunks' boundaries.
pub struct Splitter {
    pending: Vec<u8>,
    max: usize,
}

impl Splitter {
    /// `max`: the largest box accepted (one that does not fit the budget is broken).
    pub fn new(max: usize) -> Splitter {
        Splitter { pending: Vec::new(), max }
    }

    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<RawBox>) -> Result<(), String> {
        self.pending.extend_from_slice(chunk);
        let mut at = 0;
        while let Some((size, _)) = box_header(&self.pending[at..], self.max)? {
            if self.pending.len() - at < size {
                break;
            }
            let data = self.pending[at..at + size].to_vec();
            let kind = [data[4], data[5], data[6], data[7]];
            out.push(RawBox { kind, data });
            at += size;
        }
        self.pending.drain(..at);
        Ok(())
    }

    /// Bytes of a box not complete yet.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }
}

/// Size and header length of the box at the start of `b`, `None` when its
/// header has not all come yet.
fn box_header(b: &[u8], max: usize) -> Result<Option<(usize, usize)>, String> {
    if b.len() < 8 {
        return Ok(None);
    }
    let size32 = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let (size, header) = match size32 {
        // "To the end of the file": not on a pipe that is streamed.
        0 => return Err("a box without a size".into()),
        1 => {
            if b.len() < 16 {
                return Ok(None);
            }
            (u64::from_be_bytes(b[8..16].try_into().unwrap()), 16)
        }
        n => (n as u64, 8),
    };
    if size < header as u64 {
        return Err("a box smaller than its header".into());
    }
    if size > max as u64 {
        return Err("a box larger than the buffer".into());
    }
    Ok(Some((size as usize, header)))
}

/// The child boxes in a box's body: (type, body). Stops at a broken one.
fn children(body: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Ok(Some((size, header))) = box_header(&body[at..], body.len()) {
        if at + size > body.len() {
            break;
        }
        let b = &body[at..at + size];
        out.push(([b[4], b[5], b[6], b[7]], &b[header..]));
        at += size;
    }
    out
}

fn child<'a>(body: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(body).into_iter().find(|(k, _)| k == kind).map(|(_, b)| b)
}

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// A track of the init segment: its time scale and handler (`vide`, `soun`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Track {
    pub timescale: u32,
    pub handler: [u8; 4],
}

/// The tracks named in a `moov`'s body, by track id.
pub fn tracks(moov: &[u8]) -> HashMap<u32, Track> {
    let mut out = HashMap::new();
    for (kind, trak) in children(moov) {
        if &kind != b"trak" {
            continue;
        }
        let found = (|| {
            let tkhd = child(trak, b"tkhd")?;
            let id = be32(tkhd, if tkhd.first()? == &1 { 20 } else { 12 })?;
            let mdia = child(trak, b"mdia")?;
            let mdhd = child(mdia, b"mdhd")?;
            let timescale = be32(mdhd, if mdhd.first()? == &1 { 20 } else { 12 })?;
            let hdlr = child(mdia, b"hdlr")?;
            let handler: [u8; 4] = hdlr.get(8..12)?.try_into().ok()?;
            (timescale > 0).then_some((id, Track { timescale, handler }))
        })();
        if let Some((id, track)) = found {
            out.insert(id, track);
        }
    }
    out
}

/// Seconds from the stream's start at which a `moof` (its body) begins: the
/// video track's `tfdt`, else the earliest of the others.
pub fn moof_time(moof: &[u8], tracks: &HashMap<u32, Track>) -> Option<f64> {
    let mut other: Option<f64> = None;
    for (kind, traf) in children(moof) {
        if &kind != b"traf" {
            continue;
        }
        let Some(t) = (|| {
            let track = tracks.get(&be32(child(traf, b"tfhd")?, 4)?)?;
            let tfdt = child(traf, b"tfdt")?;
            let dt = if tfdt.first()? == &1 { be64(tfdt, 4)? } else { be32(tfdt, 4)? as u64 };
            Some((track.handler, dt as f64 / track.timescale as f64))
        })() else {
            continue;
        };
        if &t.0 == b"vide" {
            return Some(t.1);
        }
        other = Some(other.map_or(t.1, |o: f64| o.min(t.1)));
    }
    other
}

/// What the stream is cut into.
#[derive(Debug, PartialEq)]
pub enum Piece {
    /// `ftyp` + `moov`: what a player needs first.
    Init(Bytes),
    /// `moof` + `mdat`, from `time` seconds of the stream (its own clock).
    Fragment { time: f64, data: Bytes },
}

/// Puts boxes together into the init segment and fragments.
pub struct Assembler {
    splitter: Splitter,
    ftyp: Option<Vec<u8>>,
    tracks: Option<HashMap<u32, Track>>,
    moof: Option<Vec<u8>>,
    last_time: f64,
}

impl Assembler {
    pub fn new(max_box: usize) -> Assembler {
        Assembler { splitter: Splitter::new(max_box), ftyp: None, tracks: None, moof: None, last_time: 0.0 }
    }

    pub fn push(&mut self, chunk: &[u8], out: &mut Vec<Piece>) -> Result<(), String> {
        let mut boxes = Vec::new();
        // The boxes before a broken one are handed on, then the error.
        let split = self.splitter.push(chunk, &mut boxes);
        for b in boxes {
            match &b.kind {
                b"ftyp" => self.ftyp = Some(b.data),
                b"moov" => {
                    if self.tracks.is_some() {
                        return Err("a second header".into());
                    }
                    let header = if b.data.len() >= 16 && b.data[..4] == [0, 0, 0, 1] { 16 } else { 8 };
                    self.tracks = Some(tracks(&b.data[header..]));
                    let mut init = self.ftyp.take().unwrap_or_default();
                    init.extend_from_slice(&b.data);
                    out.push(Piece::Init(Bytes::from(init)));
                }
                b"moof" => {
                    if self.tracks.is_none() {
                        return Err("a fragment before the header".into());
                    }
                    if self.moof.is_some() {
                        return Err("a fragment without data".into());
                    }
                    self.moof = Some(b.data);
                }
                b"mdat" => {
                    // Data that belongs to no fragment is not ours to send.
                    let Some(mut moof) = self.moof.take() else { continue };
                    let time = moof_time(&moof[8..], self.tracks.as_ref().unwrap()).unwrap_or(self.last_time);
                    self.last_time = time;
                    moof.extend_from_slice(&b.data);
                    out.push(Piece::Fragment { time, data: Bytes::from(moof) });
                }
                _ => {}
            }
        }
        split
    }

    pub fn pending(&self) -> usize {
        self.splitter.pending() + self.moof.as_ref().map_or(0, Vec::len)
    }
}

// ---------------------------------------------------------------- the buffer

struct Frag {
    /// Seconds of the video (the start of the conversion plus the stream's time).
    t: f64,
    data: Bytes,
}

struct Cursor {
    /// The next fragment to send (counted from the first one ever kept).
    idx: usize,
    /// Time of the last fragment sent.
    sent: f64,
    init_sent: bool,
}

/// What a reader does next.
#[derive(Debug, PartialEq)]
pub enum Next {
    Data(Bytes),
    /// Nothing new yet.
    Wait,
    /// All of the conversion was sent.
    End,
    /// The reader is not known (the buffer was dropped).
    Gone,
}

/// The fragments of one conversion and where each reader is: pure
/// bookkeeping, no threads (unit-tested on its own).
pub struct Buffer {
    start: f64,
    budget: usize,
    ahead: f64,
    init: Option<Bytes>,
    frags: VecDeque<Frag>,
    /// Fragments dropped from the front (over the budget).
    dropped: usize,
    bytes: usize,
    cursors: HashMap<u64, Cursor>,
    next_id: u64,
    /// Where the conversion has got to, in seconds of the video.
    end: f64,
    done: bool,
}

impl Buffer {
    pub fn new(start: f64, budget: usize, ahead: f64) -> Buffer {
        Buffer {
            start,
            budget,
            ahead,
            init: None,
            frags: VecDeque::new(),
            dropped: 0,
            bytes: 0,
            cursors: HashMap::new(),
            next_id: 0,
            end: start,
            done: false,
        }
    }

    pub fn start(&self) -> f64 {
        self.start
    }

    pub fn end(&self) -> f64 {
        self.end
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn readers(&self) -> usize {
        self.cursors.len()
    }

    pub fn has_init(&self) -> bool {
        self.init.is_some()
    }

    pub fn fragments(&self) -> usize {
        self.frags.len()
    }

    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Add what ffmpeg gave; returns how many old fragments were dropped.
    pub fn add(&mut self, piece: Piece) -> usize {
        match piece {
            Piece::Init(b) => {
                self.bytes += b.len();
                self.init = Some(b);
            }
            Piece::Fragment { time, data } => {
                let t = self.start + time;
                self.bytes += data.len();
                self.frags.push_back(Frag { t, data });
                self.end = self.end.max(t);
            }
        }
        self.evict()
    }

    /// The conversion reached the end of the video.
    pub fn finish(&mut self) {
        self.done = true;
        let n = self.frags.len();
        if n >= 2 {
            let (a, b) = (self.frags[n - 2].t, self.frags[n - 1].t);
            self.end = self.end.max(b + (b - a));
        }
    }

    /// Drop everything; readers are `Gone`.
    pub fn clear(&mut self) {
        self.init = None;
        self.frags.clear();
        self.cursors.clear();
        self.bytes = 0;
    }

    /// The oldest fragment a reader still has to send (or the end).
    fn needed_from(&self) -> usize {
        self.cursors.values().map(|c| c.idx).min().unwrap_or(self.dropped + self.frags.len())
    }

    fn can_evict(&self) -> bool {
        self.frags.len() > 1 && self.dropped < self.needed_from()
    }

    /// Over the budget: drop the oldest fragments nobody still has to send.
    fn evict(&mut self) -> usize {
        let mut n = 0;
        while self.bytes > self.budget && self.can_evict() {
            let f = self.frags.pop_front().unwrap();
            self.bytes -= f.data.len();
            self.dropped += 1;
            n += 1;
        }
        n
    }

    /// The fragment a start at `t` seconds begins with, if this buffer holds
    /// it (or will soon: up to `REUSE_AHEAD` past what is converted).
    pub fn find(&self, t: f64) -> Option<usize> {
        let first = match self.frags.front() {
            _ if self.dropped == 0 => self.start,
            Some(f) => f.t,
            None => return None,
        };
        let limit = self.end + if self.done { 0.5 } else { REUSE_AHEAD };
        if t < first || t > limit {
            return None;
        }
        let before = self.frags.iter().take_while(|f| f.t <= t).count();
        Some(self.dropped + before.saturating_sub(1))
    }

    /// A reader from fragment `idx` on (from `find`).
    pub fn attach(&mut self, idx: usize) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let sent = self.frags.get(idx.saturating_sub(self.dropped)).map_or(self.start, |f| f.t);
        self.cursors.insert(id, Cursor { idx, sent, init_sent: false });
        id
    }

    pub fn detach(&mut self, id: u64) {
        self.cursors.remove(&id);
        self.evict();
    }

    pub fn next(&mut self, id: u64) -> Next {
        let Some(c) = self.cursors.get_mut(&id) else { return Next::Gone };
        if !c.init_sent {
            return match &self.init {
                Some(init) => {
                    c.init_sent = true;
                    Next::Data(init.clone())
                }
                None => Next::Wait,
            };
        }
        let Some(i) = c.idx.checked_sub(self.dropped) else { return Next::Gone };
        match self.frags.get(i) {
            Some(f) => {
                c.idx += 1;
                c.sent = c.sent.max(f.t);
                Next::Data(f.data.clone())
            }
            None if self.done => Next::End,
            None => Next::Wait,
        }
    }

    /// Stop reading ffmpeg: nobody reads, the furthest reader is `ahead`
    /// behind, or the budget is full of fragments a reader still needs.
    pub fn should_pause(&self) -> bool {
        let Some(sent) = self.cursors.values().map(|c| c.sent).reduce(f64::max) else { return true };
        self.end - sent > self.ahead || (self.bytes > self.budget && !self.can_evict())
    }
}

// ---------------------------------------------------------------- one conversion

/// Why a conversion failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The original is not what the index says, or changed while it was read.
    Changed,
    /// ffmpeg ended with an error, or could not be started.
    Ffmpeg,
    /// ffmpeg wrote what is not a fragmented MP4.
    Broken,
    /// ffmpeg gave no header in time.
    NoOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Run {
    Running,
    Done,
    /// Stopped by us (another start, nobody reading, the server stops): the
    /// buffer is dropped.
    Stopped,
    Failed(Failure),
}

struct Inner {
    buffer: Buffer,
    run: Run,
    paused: bool,
    started: Instant,
    /// When the last reader went (for `linger`).
    left: Option<Instant>,
    encoder: Encoder,
}

impl Inner {
    fn running(&self) -> bool {
        self.run == Run::Running
    }

    fn fail(&mut self, why: Failure) {
        if self.running() {
            self.run = Run::Failed(why);
        }
    }
}

struct Conv {
    key: String,
    path: PathBuf,
    before: Stamp,
    inner: Mutex<Inner>,
    /// For ffmpeg's reader and the watchdog (std threads).
    changed: Condvar,
    /// For the replies (async).
    wake: watch::Sender<u64>,
    child: Mutex<Option<Child>>,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

impl Conv {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap()
    }

    fn notify(&self) {
        self.changed.notify_all();
        self.wake.send_modify(|n| *n = n.wrapping_add(1));
    }

    fn kill(&self) {
        if let Some(child) = self.child.lock().unwrap().as_mut() {
            // SIGKILL on Unix: ffmpeg keeps nothing we would want to flush.
            let _ = child.kill();
        }
    }

    /// Stop it and drop the buffer; its replies are cut off. True when
    /// there was a buffer to drop.
    fn stop(&self) -> bool {
        let mut inner = self.lock();
        let dropped = inner.run != Run::Stopped;
        inner.run = Run::Stopped;
        inner.buffer.clear();
        drop(inner);
        self.notify();
        self.kill();
        dropped
    }

    fn fail(&self, why: Failure) {
        self.lock().fail(why);
        self.notify();
        self.kill();
    }

    fn join(&self) {
        let threads: Vec<_> = self.threads.lock().unwrap().drain(..).collect();
        for t in threads {
            let _ = t.join();
        }
    }

    fn unchanged(&self) -> bool {
        fingerprint::stamp(&self.path).is_ok_and(|s| s == self.before)
    }
}

// ---------------------------------------------------------------- the server's one buffer

#[derive(Default)]
struct Counters {
    /// Buffers started (a conversion from a start time).
    conversions: AtomicU64,
    /// ffmpeg processes started (a fall-back is a second run).
    runs: AtomicU64,
    /// Replies served from the buffer that was there.
    reused: AtomicU64,
    /// Buffers dropped (another video, a start outside, nobody reading).
    dropped: AtomicU64,
    /// Fragments dropped over the budget.
    evicted: AtomicU64,
    /// Requests refused with 503 (another video is playing).
    refused: AtomicU64,
    /// VideoToolbox runs that failed and were done again with libx264.
    fallbacks: AtomicU64,
    peak_bytes: AtomicUsize,
}

/// The state of converted playback, for `/api/info`.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    /// ffmpeg is there and the request comes from this computer.
    pub available: bool,
    pub conversions: u64,
    pub runs: u64,
    pub reused: u64,
    pub dropped: u64,
    pub evicted: u64,
    pub refused: u64,
    pub fallbacks: u64,
    pub peak_bytes: usize,
    /// ffmpeg is running now.
    pub running: bool,
    /// … and waits, its pipe not read.
    pub paused: bool,
    pub readers: usize,
    pub bytes: usize,
    /// Seconds of the video the buffer covers.
    pub start: Option<f64>,
    pub end: Option<f64>,
    pub encoder: Option<&'static str>,
}

/// Why a request gets no stream.
#[derive(Debug, PartialEq, Eq)]
pub enum PlayError {
    /// No ffmpeg (501).
    NoFfmpeg,
    /// This ffmpeg cannot make H.264 (501).
    NoEncoder,
    /// The original is not what the index says (409).
    Changed,
    /// Another video is converted for an open player (503).
    Busy,
    /// A newer request took the conversion over before this one began (409).
    Replaced,
    /// The server is stopping (503).
    Stopping,
    /// ffmpeg failed (500).
    Failed,
}

impl std::fmt::Display for PlayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never ffmpeg's own words: they name paths.
        f.write_str(match self {
            PlayError::NoFfmpeg => "no ffmpeg next to the program, so this video cannot be converted",
            PlayError::NoEncoder => "this ffmpeg has no H.264 encoder (libx264 or VideoToolbox)",
            PlayError::Changed => "the video changed since the last scan",
            PlayError::Busy => "another video is being converted for a player that is still open",
            PlayError::Replaced => "a newer request for this video took over",
            PlayError::Stopping => "the server is stopping",
            PlayError::Failed => "ffmpeg could not convert this video",
        })
    }
}

pub struct Playback {
    settings: Settings,
    current: Mutex<Option<Arc<Conv>>>,
    /// One `open` at a time (a stopped conversion is reaped before the next starts).
    turn: tokio::sync::Mutex<()>,
    plan: OnceLock<Option<Plan>>,
    /// What `ffmpeg -i` said about the last videos, by key and stamp.
    probes: Mutex<VecDeque<(String, Stamp, MediaInfo)>>,
    counters: Arc<Counters>,
    closing: AtomicBool,
}

impl Playback {
    pub fn new(settings: Settings) -> Playback {
        Playback {
            settings,
            current: Mutex::new(None),
            turn: tokio::sync::Mutex::new(()),
            plan: OnceLock::new(),
            probes: Mutex::new(VecDeque::new()),
            counters: Arc::default(),
            closing: AtomicBool::new(false),
        }
    }

    pub fn available(&self) -> bool {
        self.settings.ffmpeg.is_some()
    }

    pub fn status(&self, local: bool) -> Status {
        let c = &self.counters;
        let mut s = Status {
            available: local && self.available(),
            conversions: c.conversions.load(Ordering::SeqCst),
            runs: c.runs.load(Ordering::SeqCst),
            reused: c.reused.load(Ordering::SeqCst),
            dropped: c.dropped.load(Ordering::SeqCst),
            evicted: c.evicted.load(Ordering::SeqCst),
            refused: c.refused.load(Ordering::SeqCst),
            fallbacks: c.fallbacks.load(Ordering::SeqCst),
            peak_bytes: c.peak_bytes.load(Ordering::SeqCst),
            ..Status::default()
        };
        if let Some(conv) = self.current.lock().unwrap().clone() {
            let inner = conv.lock();
            if inner.run != Run::Stopped {
                s.running = inner.running();
                s.paused = inner.running() && inner.paused;
                s.readers = inner.buffer.readers();
                s.bytes = inner.buffer.bytes();
                s.start = Some(inner.buffer.start());
                s.end = Some(inner.buffer.end());
                s.encoder = Some(inner.encoder.name());
            }
        }
        s
    }

    /// Which encoder, from this ffmpeg's listings (asked once).
    fn plan(&self, ffmpeg: &Path) -> Option<Plan> {
        *self.plan.get_or_init(|| {
            // An ffmpeg that hangs here is killed like a run without output;
            // the plan then goes by nothing (libx264).
            let listing = |what: &str| {
                let mut child = Command::new(ffmpeg)
                    .args(["-hide_banner", "-nostdin", what])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .ok()?;
                let stdout = child.stdout.take().map(|o| std::thread::spawn(move || read_capped(o, 1 << 20)));
                let success = wait_or_kill(&mut child, self.settings.first_output);
                let text = stdout.and_then(|t| t.join().ok()).unwrap_or_default();
                (success == Some(true)).then(|| String::from_utf8_lossy(&text).into_owned())
            };
            let encoders = listing("-encoders");
            let hwaccels = if self.settings.videotoolbox && encoders.is_some() { listing("-hwaccels") } else { None };
            choose(encoders.as_deref(), hwaccels.as_deref(), self.settings.videotoolbox)
        })
    }

    /// Duration and codecs of a video (`ffmpeg -i`), under the guard. Blocks.
    pub fn media_info(&self, key: &str, path: &Path, size: u64, mtime_ns: i64) -> Result<MediaInfo, PlayError> {
        let ffmpeg = self.settings.ffmpeg.clone().ok_or(PlayError::NoFfmpeg)?;
        let stamp = fingerprint::stamp(path).map_err(|_| PlayError::Changed)?;
        if let Some((_, _, info)) = self.probes.lock().unwrap().iter().find(|(k, s, _)| k == key && *s == stamp) {
            return Ok(info.clone());
        }
        let timeout = self.settings.first_output;
        let info = fingerprint::read_unchanged(path, size, mtime_ns, || probe(&ffmpeg, path, timeout).ok_or_else(String::new))
            .map_err(|e| if e.is_empty() { PlayError::Failed } else { PlayError::Changed })?;
        let mut probes = self.probes.lock().unwrap();
        probes.push_back((key.to_string(), stamp, info.clone()));
        if probes.len() > 8 {
            probes.pop_front();
        }
        Ok(info)
    }

    /// A stream of `video` from `start` seconds (`info` from `media_info`
    /// picks the encoder): from the buffer when it holds that
    /// start, else from a new conversion. The reply ends when `closing` is set.
    pub async fn open(
        &self,
        video: Video,
        start: f64,
        info: &MediaInfo,
        closing: watch::Receiver<bool>,
    ) -> Result<Reply, PlayError> {
        let Video { key, path, size, mtime_ns } = video;
        let ffmpeg = self.settings.ffmpeg.clone().ok_or(PlayError::NoFfmpeg)?;
        let _turn = self.turn.lock().await;
        // Blocking, but short: two listings once per server, one `stat`.
        let plan = tokio::task::block_in_place(|| self.plan(&ffmpeg)).ok_or(PlayError::NoEncoder)?.for_video(info);
        let before = tokio::task::block_in_place(|| fingerprint::stamp(&path)).map_err(|_| PlayError::Changed)?;
        // `read_unchanged`'s first half: the file is what the index says.
        if before.size != size || before.mtime_ns != mtime_ns as i128 {
            return Err(PlayError::Changed);
        }
        let deadline = tokio::time::Instant::now() + CROSSING;
        loop {
            if self.closing.load(Ordering::SeqCst) {
                return Err(PlayError::Stopping);
            }
            let old = self.current.lock().unwrap().clone();
            let Some(old) = old else { break };
            let mut wake = old.wake.subscribe();
            enum Then {
                Reuse(u64, f64),
                Wait,
                Replace,
            }
            let then = {
                let mut inner = old.lock();
                let usable = matches!(inner.run, Run::Running | Run::Done) && old.key == key && old.before == before;
                match inner.buffer.find(start) {
                    Some(idx) if usable => {
                        inner.left = None;
                        Then::Reuse(inner.buffer.attach(idx), inner.buffer.start())
                    }
                    // Another video while this one plays in an open player.
                    _ if old.key != key && inner.buffer.readers() > 0 && inner.run != Run::Stopped => Then::Wait,
                    _ => Then::Replace,
                }
            };
            match then {
                Then::Reuse(id, start) => {
                    old.notify();
                    self.counters.reused.fetch_add(1, Ordering::SeqCst);
                    return Ok(Reply { attached: Attached { conv: old, id }, start, reused: true, closing });
                }
                // Wait a little for that player to let go, then refuse.
                Then::Wait => {
                    let left = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if left.is_zero() {
                        self.counters.refused.fetch_add(1, Ordering::SeqCst);
                        return Err(PlayError::Busy);
                    }
                    let _ = tokio::time::timeout(left, wake.changed()).await;
                    continue;
                }
                Then::Replace => {}
            }
            // Another video, a start outside the buffer, nobody reading:
            // stop it (its replies are cut off) and reap it first.
            if old.stop() {
                self.counters.dropped.fetch_add(1, Ordering::SeqCst);
            }
            tokio::task::block_in_place(|| old.join());
            *self.current.lock().unwrap() = None;
            break;
        }
        let mut buffer = Buffer::new(start, self.settings.budget, self.settings.ahead);
        let id = buffer.attach(0);
        let conv = Arc::new(Conv {
            key,
            path,
            before,
            inner: Mutex::new(Inner {
                buffer,
                run: Run::Running,
                paused: false,
                started: Instant::now(),
                left: None,
                encoder: plan.first,
            }),
            changed: Condvar::new(),
            wake: watch::channel(0).0,
            child: Mutex::new(None),
            threads: Mutex::new(Vec::new()),
        });
        self.counters.conversions.fetch_add(1, Ordering::SeqCst);
        let reader = {
            let (conv, counters, settings) = (conv.clone(), self.counters.clone(), self.settings.clone());
            std::thread::Builder::new()
                .name("shoebox-playback".into())
                .spawn(move || convert(&conv, &ffmpeg, plan, &settings, &counters))
        };
        let watchdog = {
            let (conv, counters, settings) = (conv.clone(), self.counters.clone(), self.settings.clone());
            std::thread::Builder::new().name("shoebox-playback-watch".into()).spawn(move || watch(&conv, &settings, &counters))
        };
        match (reader, watchdog) {
            (Ok(r), Ok(w)) => conv.threads.lock().unwrap().extend([r, w]),
            (r, w) => {
                conv.fail(Failure::Ffmpeg);
                conv.threads.lock().unwrap().extend(r.into_iter().chain(w));
                return Err(PlayError::Failed);
            }
        }
        *self.current.lock().unwrap() = Some(conv.clone());
        if self.closing.load(Ordering::SeqCst) {
            conv.stop();
        }
        Ok(Reply { attached: Attached { conv, id }, start, reused: false, closing })
    }

    /// The server begins to stop: kill ffmpeg (does not wait).
    pub fn stop_all(&self) {
        self.closing.store(true, Ordering::SeqCst);
        if let Some(conv) = self.current.lock().unwrap().clone() {
            conv.stop();
        }
    }

    /// Kill ffmpeg and reap it, and its threads.
    pub fn shutdown(&self) {
        self.stop_all();
        if let Some(conv) = self.current.lock().unwrap().take() {
            conv.join();
        }
    }
}

/// `ffmpeg -i <path>`: what it says on stderr, read in memory; killed after
/// `timeout`. `None` when it hung or could not start.
fn probe(ffmpeg: &Path, path: &Path, timeout: Duration) -> Option<MediaInfo> {
    let mut child = Command::new(ffmpeg)
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stderr = child.stderr.take().map(|e| std::thread::spawn(move || read_capped(e, 1 << 16)));
    let finished = wait_or_kill(&mut child, timeout).is_some();
    let text = stderr.and_then(|t| t.join().ok()).unwrap_or_default();
    // ffmpeg -i always exits 1 ("At least one output file must be specified").
    finished.then(|| parse_probe(&String::from_utf8_lossy(&text)))
}

/// Wait at most `timeout` for a short ffmpeg run, else kill it; reaped
/// either way. `Some(success)` when it ended by itself.
fn wait_or_kill(child: &mut std::process::Child, timeout: Duration) -> Option<bool> {
    let deadline = Instant::now() + timeout;
    let ended = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status.success()),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => break None,
        }
    };
    if ended.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    ended
}

/// Read all of `r`, keeping the last `keep` bytes.
fn read_capped(mut r: impl Read, keep: usize) -> Vec<u8> {
    let mut kept = Vec::new();
    let mut buf = [0u8; 4096];
    while let Ok(n) = r.read(&mut buf) {
        if n == 0 {
            break;
        }
        kept.extend_from_slice(&buf[..n]);
        if kept.len() > keep {
            kept.drain(..kept.len() - keep);
        }
    }
    kept
}

/// ffmpeg's runs for one conversion (a second with libx264 when VideoToolbox
/// failed before its first output), on a thread of its own.
fn convert(conv: &Arc<Conv>, ffmpeg: &Path, plan: Plan, settings: &Settings, counters: &Counters) {
    let mut encoder = plan.first;
    loop {
        let spawned = Command::new(ffmpeg)
            .args(args(&conv.path, conv.lock().buffer.start(), encoder))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(c) => c,
            Err(_) => {
                conv.fail(Failure::Ffmpeg);
                return;
            }
        };
        counters.runs.fetch_add(1, Ordering::SeqCst);
        let mut stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().map(|e| std::thread::spawn(move || read_capped(e, STDERR_KEEP)));
        *conv.child.lock().unwrap() = Some(child);
        if !conv.lock().running() {
            conv.kill();
        }
        let got = read_output(conv, &mut stdout, settings, counters);
        drop(stdout);
        let status = reap(conv);
        // Kept in memory only, and dropped here: it names paths.
        let _stderr = stderr.and_then(|t| t.join().ok());
        // The guard's second half: the same size, mtime and created time
        // after ffmpeg ended or was stopped.
        let unchanged = conv.unchanged();
        let mut inner = conv.lock();
        if !unchanged {
            inner.fail(Failure::Changed);
        } else if inner.running() {
            match status {
                Some(s) if s.success() => {
                    inner.buffer.finish();
                    inner.run = Run::Done;
                }
                _ if got == 0 && plan.fallback.is_some_and(|f| f != encoder) => {
                    encoder = plan.fallback.unwrap();
                    inner.encoder = encoder;
                    counters.fallbacks.fetch_add(1, Ordering::SeqCst);
                    drop(inner);
                    continue;
                }
                _ => inner.fail(Failure::Ffmpeg),
            }
        }
        drop(inner);
        conv.notify();
        return;
    }
}

/// Read ffmpeg's stdout into the buffer, pausing as `Buffer::should_pause`
/// says. Returns the bytes read.
fn read_output(conv: &Conv, stdout: &mut impl Read, settings: &Settings, counters: &Counters) -> usize {
    let mut assembler = Assembler::new(settings.budget.max(1 << 20));
    let mut chunk = vec![0u8; READ_CHUNK];
    let mut got = 0;
    let mut pieces = Vec::new();
    loop {
        {
            let mut inner = conv.lock();
            while inner.running() && inner.buffer.should_pause() {
                inner.paused = true;
                inner = conv.changed.wait_timeout(inner, GUARD_EVERY).unwrap().0;
            }
            inner.paused = false;
            if !inner.running() {
                return got;
            }
        }
        let n = match stdout.read(&mut chunk) {
            Ok(0) | Err(_) => return got,
            Ok(n) => n,
        };
        got += n;
        // What came before a broken box is kept (and sent), then it fails.
        let broken = assembler.push(&chunk[..n], &mut pieces).is_err();
        if !pieces.is_empty() {
            let mut inner = conv.lock();
            if !inner.running() {
                return got;
            }
            for p in pieces.drain(..) {
                let evicted = inner.buffer.add(p);
                counters.evicted.fetch_add(evicted as u64, Ordering::SeqCst);
            }
            counters.peak_bytes.fetch_max(inner.buffer.bytes() + assembler.pending(), Ordering::SeqCst);
            drop(inner);
            conv.notify();
        }
        if broken {
            conv.fail(Failure::Broken);
            return got;
        }
    }
}

/// Wait for ffmpeg to end (it closed its output; kill it if it lingers).
fn reap(conv: &Conv) -> Option<ExitStatus> {
    let mut child = conv.child.lock().unwrap().take()?;
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                return child.wait().ok().filter(|_| false);
            }
        }
    }
}

/// The conversion's timers: no header in time, nobody reading for `linger`,
/// the original changing while ffmpeg runs.
fn watch(conv: &Conv, settings: &Settings, counters: &Counters) {
    let mut guarded = Instant::now();
    let mut inner = conv.lock();
    loop {
        if !inner.running() {
            return;
        }
        if !inner.buffer.has_init() && inner.started.elapsed() >= settings.first_output {
            drop(inner);
            conv.fail(Failure::NoOutput);
            return;
        }
        if inner.buffer.readers() == 0 {
            let left = *inner.left.get_or_insert_with(Instant::now);
            if left.elapsed() >= settings.linger {
                drop(inner);
                if conv.stop() {
                    counters.dropped.fetch_add(1, Ordering::SeqCst);
                }
                return;
            }
        } else {
            inner.left = None;
        }
        if guarded.elapsed() >= GUARD_EVERY {
            drop(inner);
            let unchanged = conv.unchanged();
            guarded = Instant::now();
            if !unchanged {
                conv.fail(Failure::Changed);
                return;
            }
            inner = conv.lock();
            continue;
        }
        inner = conv.changed.wait_timeout(inner, Duration::from_millis(100)).unwrap().0;
    }
}

// ---------------------------------------------------------------- the reply

/// A reader of the buffer; leaving it detaches it.
struct Attached {
    conv: Arc<Conv>,
    id: u64,
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut inner = self.conv.lock();
        inner.buffer.detach(self.id);
        if inner.buffer.readers() == 0 {
            inner.left = Some(Instant::now());
        }
        drop(inner);
        self.conv.notify();
    }
}

/// An open stream for one request.
pub struct Reply {
    attached: Attached,
    start: f64,
    reused: bool,
    closing: watch::Receiver<bool>,
}

impl Reply {
    /// The time (seconds of the video) the stream's timestamps start from.
    pub fn start(&self) -> f64 {
        self.start
    }

    /// Served from the buffer that was there (no new ffmpeg).
    pub fn reused(&self) -> bool {
        self.reused
    }

    /// Wait for the init segment (or the reason there is none).
    pub async fn ready(&mut self) -> Result<(), PlayError> {
        let mut wake = self.attached.conv.wake.subscribe();
        loop {
            wake.borrow_and_update();
            {
                let inner = self.attached.conv.lock();
                match inner.run {
                    Run::Failed(Failure::Changed) => return Err(PlayError::Changed),
                    Run::Stopped => {
                        return Err(if *self.closing.borrow() { PlayError::Stopping } else { PlayError::Replaced });
                    }
                    // A run that failed after its header: what it made is
                    // sent, then the reply is cut off.
                    _ if inner.buffer.has_init() => return Ok(()),
                    Run::Failed(_) | Run::Done => return Err(PlayError::Failed),
                    Run::Running => {}
                }
            }
            tokio::select! {
                _ = wake.changed() => {}
                _ = self.closing.wait_for(|c| *c) => return Err(PlayError::Stopping),
            }
        }
    }

    /// The bytes of the stream as they come: the init segment, then the
    /// fragments. Cut off with an error when the conversion fails, is
    /// replaced, or the server stops.
    pub fn into_stream(self) -> impl futures_util::Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static {
        let wake = self.attached.conv.wake.subscribe();
        futures_util::stream::unfold(Some((self.attached, wake, self.closing)), |state| async move {
            let (att, mut wake, mut closing) = state?;
            loop {
                wake.borrow_and_update();
                let next = {
                    let mut inner = att.conv.lock();
                    match inner.run {
                        Run::Stopped => Err("stopped"),
                        Run::Failed(Failure::Changed) => Err("the video changed while it was converted"),
                        run => match inner.buffer.next(att.id) {
                            Next::Data(b) => Ok(Some(b)),
                            Next::End => Ok(None),
                            Next::Gone => Err("stopped"),
                            Next::Wait if matches!(run, Run::Failed(_)) => Err("ffmpeg failed"),
                            Next::Wait => Err(""),
                        },
                    }
                };
                match next {
                    Ok(Some(b)) => {
                        // What was sent moved: ffmpeg may go on.
                        att.conv.changed.notify_all();
                        return Some((Ok(b), Some((att, wake, closing))));
                    }
                    Ok(None) => return None,
                    Err(why) if !why.is_empty() => return Some((Err(std::io::Error::other(why)), None)),
                    Err(_) => {}
                }
                if *closing.borrow() {
                    return Some((Err(std::io::Error::other("the server is stopping")), None));
                }
                tokio::select! {
                    _ = wake.changed() => {}
                    _ = closing.wait_for(|c| *c) => {}
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// The 64-bit form (size 1, then the size in 8 bytes).
    fn large_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = 1u32.to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(&((body.len() + 16) as u64).to_be_bytes());
        b.extend_from_slice(body);
        b
    }

    fn full(version: u8, rest: &[u8]) -> Vec<u8> {
        let mut b = vec![version, 0, 0, 0];
        b.extend_from_slice(rest);
        b
    }

    fn trak(id: u32, timescale: u32, handler: &[u8; 4], v1: bool) -> Vec<u8> {
        let tkhd = if v1 {
            full(1, &[&[0u8; 16][..], &id.to_be_bytes(), &[0u8; 64]].concat())
        } else {
            full(0, &[&[0u8; 8][..], &id.to_be_bytes(), &[0u8; 64]].concat())
        };
        let mdhd = if v1 {
            full(1, &[&[0u8; 16][..], &timescale.to_be_bytes(), &[0u8; 12]].concat())
        } else {
            full(0, &[&[0u8; 8][..], &timescale.to_be_bytes(), &[0u8; 8]].concat())
        };
        let hdlr = full(0, &[&[0u8; 4][..], handler, &[0u8; 13]].concat());
        let mdia = [mp4_box(b"mdhd", &mdhd), mp4_box(b"hdlr", &hdlr)].concat();
        mp4_box(b"trak", &[mp4_box(b"tkhd", &tkhd), mp4_box(b"mdia", &mdia)].concat())
    }

    fn moov() -> Vec<u8> {
        // Sound first, so the video track is not simply the first one.
        mp4_box(b"moov", &[trak(2, 48000, b"soun", false), trak(1, 90000, b"vide", true)].concat())
    }

    fn traf(id: u32, dt: u64, v1: bool) -> Vec<u8> {
        let tfdt = if v1 { full(1, &dt.to_be_bytes()) } else { full(0, &(dt as u32).to_be_bytes()) };
        mp4_box(b"traf", &[mp4_box(b"tfhd", &full(0, &id.to_be_bytes())), mp4_box(b"tfdt", &tfdt)].concat())
    }

    fn fragment(seconds: f64, payload: usize, large: bool) -> Vec<u8> {
        let moof = mp4_box(
            b"moof",
            &[
                mp4_box(b"mfhd", &full(0, &1u32.to_be_bytes())),
                // The sound starts a little earlier: the video's time is the fragment's.
                traf(2, (seconds * 48000.0) as u64, false),
                traf(1, (seconds * 90000.0) as u64 + 9000, true),
            ]
            .concat(),
        );
        let data = vec![7u8; payload];
        let mdat = if large { large_box(b"mdat", &data) } else { mp4_box(b"mdat", &data) };
        [moof, mdat].concat()
    }

    fn stream() -> Vec<u8> {
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso6");
        let mut s = [ftyp, moov()].concat();
        for i in 0..4 {
            s.extend(fragment(i as f64 * 2.0, 50 + i, i % 2 == 1));
        }
        s
    }

    fn assemble(s: &[u8], cuts: &[usize]) -> Vec<Piece> {
        let mut a = Assembler::new(1 << 20);
        let mut out = Vec::new();
        let mut at = 0;
        for &c in cuts.iter().chain([s.len()].iter()) {
            a.push(&s[at..c], &mut out).unwrap();
            at = c;
        }
        assert_eq!(a.pending(), 0);
        out
    }

    #[test]
    fn boxes_come_out_the_same_whatever_the_chunks() {
        let s = stream();
        let whole = assemble(&s, &[]);
        assert_eq!(whole.len(), 5);
        assert!(matches!(&whole[0], Piece::Init(b) if b.starts_with(&s[..8]) && &b[28..32] == b"moov"));
        // Cut at every position, and byte by byte.
        for cut in 1..s.len() {
            assert_eq!(assemble(&s, &[cut]), whole, "cut at {cut}");
        }
        let every: Vec<usize> = (1..s.len()).collect();
        assert_eq!(assemble(&s, &every), whole);
        let total: usize = whole.iter().map(|p| match p { Piece::Init(b) | Piece::Fragment { data: b, .. } => b.len() }).sum();
        assert_eq!(total, s.len(), "every byte is sent on");
    }

    #[test]
    fn fragments_get_the_video_tracks_time() {
        let times: Vec<f64> = assemble(&stream(), &[])
            .into_iter()
            .filter_map(|p| match p {
                Piece::Fragment { time, .. } => Some(time),
                _ => None,
            })
            .collect();
        assert_eq!(times, [0.1, 2.1, 4.1, 6.1]);
        // tfdt version 0 (32 bits) and 1 (64 bits, beyond 2^32 ticks).
        let tracks = tracks(&moov()[8..]);
        assert_eq!(tracks[&1], Track { timescale: 90000, handler: *b"vide" });
        assert_eq!(tracks[&2], Track { timescale: 48000, handler: *b"soun" });
        let late = mp4_box(b"moof", &traf(1, 90000 * 50_000, true));
        assert_eq!(moof_time(&late[8..], &tracks), Some(50_000.0));
        // Sound only: its time.
        let sound = mp4_box(b"moof", &traf(2, 48000 * 3, false));
        assert_eq!(moof_time(&sound[8..], &tracks), Some(3.0));
        // A track the header does not name: no time.
        let stray = mp4_box(b"moof", &traf(9, 5, false));
        assert_eq!(moof_time(&stray[8..], &tracks), None);
    }

    #[test]
    fn broken_sizes_are_refused() {
        let mut out = Vec::new();
        for bad in [
            [0u8, 0, 0, 4, b'm', b'o', b'o', b'f'].to_vec(),                            // smaller than its header
            [0u8, 0, 0, 0, b'm', b'd', b'a', b't'].to_vec(),                            // to the end of the stream
            [[0u8, 0, 0, 1].as_slice(), b"mdat", &8u64.to_be_bytes()].concat(),       // 64-bit, smaller than 16
            [[0u8, 0, 0, 1].as_slice(), b"mdat", &(1u64 << 40).to_be_bytes()].concat(), // larger than the budget
            [0x7fu8, 0, 0, 0, b'm', b'd', b'a', b't'].to_vec(),                         // larger than the budget
        ] {
            assert!(Splitter::new(1 << 20).push(&bad, &mut out).is_err(), "{bad:?}");
        }
        // Order: a fragment before the header, two headers, moof without mdat.
        let ftyp = mp4_box(b"ftyp", b"isom");
        let frag = fragment(0.0, 4, false);
        assert!(Assembler::new(1 << 20).push(&frag, &mut Vec::new()).is_err());
        let twice = [ftyp.clone(), moov(), moov()].concat();
        assert!(Assembler::new(1 << 20).push(&twice, &mut Vec::new()).is_err());
        let moof_only = mp4_box(b"moof", &traf(1, 0, true));
        let no_data = [ftyp, moov(), moof_only.clone(), moof_only].concat();
        assert!(Assembler::new(1 << 20).push(&no_data, &mut Vec::new()).is_err());
        // What came before a broken box in the same chunk is handed on.
        let mut out = Vec::new();
        let head_then_broken = [mp4_box(b"ftyp", b"isom"), moov(), vec![0, 0, 0, 3, b'm', b'o', b'o', b'f']].concat();
        assert!(Assembler::new(1 << 20).push(&head_then_broken, &mut out).is_err());
        assert!(matches!(out.as_slice(), [Piece::Init(_)]), "{out:?}");
        let mut out = Vec::new();
        // An incomplete header is waited for, not refused.
        let mut s = Splitter::new(1 << 20);
        s.push(&[0, 0, 0, 1, b'm', b'd'], &mut out).unwrap();
        assert!(out.is_empty());
    }

    #[test]
    fn arguments() {
        let a = |start, enc| args(Path::new("/Vol/My Photos/clip one.MOV"), start, enc)
            .into_iter()
            .map(|s| s.into_string().unwrap())
            .collect::<Vec<_>>();
        let x = a(0.0, Encoder::Libx264);
        assert_eq!(
            x.join(" "),
            "-hide_banner -nostdin -nostats -loglevel error -i /Vol/My Photos/clip one.MOV -map 0:v:0 -map 0:a:0? \
             -vf yadif=deint=interlaced,scale=w='if(gte(iw,ih),min(1920,iw),-2)':h='if(gte(iw,ih),-2,min(1920,ih))' \
             -c:v libx264 -preset veryfast -crf 23 -pix_fmt yuv420p -force_key_frames expr:gte(t,n_forced*2) \
             -c:a aac -movflags frag_keyframe+empty_moov+default_base_moof -f mp4 pipe:1"
        );
        assert!(x.contains(&"/Vol/My Photos/clip one.MOV".to_string()), "the path is one argument");
        assert!(!x.iter().any(|s| s.contains("report") || s.contains("-y") || s.contains("passlogfile")));
        let s = a(12.5, Encoder::Libx264);
        let i = s.iter().position(|v| v == "-ss").unwrap();
        assert_eq!(s[i + 1], "12.5");
        assert!(i < s.iter().position(|v| v == "-i").unwrap(), "-ss before -i: a fast seek");
        assert_eq!(a(3.0, Encoder::Libx264)[6], "3");
        let vt = a(4.0, Encoder::VideoToolbox { hwaccel: true }).join(" ");
        assert!(vt.contains("-hwaccel videotoolbox -ss 4 -i "), "{vt}");
        assert!(vt.contains("-c:v h264_videotoolbox -b:v 6M -g 60 -pix_fmt"), "{vt}");
        assert!(!vt.contains("libx264"));
        let vt = a(0.0, Encoder::VideoToolbox { hwaccel: false }).join(" ");
        assert!(!vt.contains("-hwaccel") && vt.contains("h264_videotoolbox"));
    }

    #[test]
    fn start_is_seconds_or_refused() {
        assert_eq!(parse_start(None), Ok(0.0));
        assert_eq!(parse_start(Some("0")), Ok(0.0));
        assert_eq!(parse_start(Some("12.25")), Ok(12.25));
        for bad in ["", "-1", "+1", "1e3", "NaN", "nan", "inf", "abc", "1.2.3", ".5", "5.", "0x10", " 1", "1 ", "99999999999999999"] {
            assert!(parse_start(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn what_ffmpeg_i_says() {
        let text = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from '/Volumes/My Drive/IMG_1.MOV':\n  Metadata:\n    major_brand     : qt\n  \
            Duration: 00:01:02.50, start: 0.000000, bitrate: 7894 kb/s\n  \
            Stream #0:0[0x1](und): Video: hevc (Main) (hvc1 / 0x31637668), yuv420p(tv, bt709), 1920x1080, 7600 kb/s, 29.97 fps\n  \
            Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz, stereo, fltp, 160 kb/s (default)\n  \
            Stream #0:2[0x3](und): Data: none (mebx / 0x7862656D)\n\
            At least one output file must be specified\n";
        assert_eq!(
            parse_probe(text),
            MediaInfo { duration: Some(62.5), video: Some("hevc".into()), audio: Some("aac".into()), width: Some(1920), height: Some(1080) }
        );
        let mts = "Input #0, mpegts, from 'x.mts':\n  Duration: 01:00:00.04, start: 1.428000, bitrate: 1 kb/s\n  \
            Stream #0:0[0x1011]: Video: mpeg2video (Main) ([2][0][0][0] / 0x0002), yuv420p(tv, top first), 1920x1080 [SAR 1:1 DAR 16:9]\n  \
            Stream #0:1[0x1100]: Audio: ac3 ([129][0][0][0] / 0x0081), 48000 Hz, stereo, fltp, 256 kb/s\n";
        assert_eq!(parse_probe(mts), MediaInfo { duration: Some(3600.04), video: Some("mpeg2video".into()), audio: Some("ac3".into()), width: Some(1920), height: Some(1080) });
        // Cover art is no video; no duration, no streams.
        let art = "  Duration: N/A, bitrate: N/A\n    Stream #0:1: Video: mjpeg (Baseline), yuvj420p, 600x600, 90k tbr (attached pic)\n";
        let none = MediaInfo { duration: None, video: None, audio: None, width: None, height: None };
        assert_eq!(parse_probe(art), none);
        assert_eq!(parse_probe("garbage"), none);
        // The size is the WxH part, not the codec tag, wherever it sits.
        let old = "  Duration: 00:00:10.00\n  Stream #0:0: Video: mjpeg (MJPG / 0x47504A4D), yuvj422p(pc, bt470bg/unknown/unknown), 320x240, 15 fps\n";
        assert_eq!((parse_probe(old).width, parse_probe(old).height), (Some(320), Some(240)));
        let portrait = "  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1080x1920 [SAR 1:1 DAR 9:16], 30 fps\n";
        assert_eq!((parse_probe(portrait).width, parse_probe(portrait).height), (Some(1080), Some(1920)));
        // The reply leaves the size out.
        assert_eq!(serde_json::to_value(parse_probe(text)).unwrap(), serde_json::json!({"duration": 62.5, "video": "hevc", "audio": "aac"}));
    }

    #[test]
    fn codec_choice() {
        let x264 = " V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)\n";
        let vt = " V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)\n";
        let both = format!("Encoders:\n ------\n{x264}{vt}");
        let hw = "Hardware acceleration methods:\nvideotoolbox\n";
        let x = Encoder::Libx264;
        assert_eq!(choose(Some(&both), Some(hw), true), Some(Plan { first: Encoder::VideoToolbox { hwaccel: true }, fallback: Some(x) }));
        assert_eq!(choose(Some(&both), Some("Hardware acceleration methods:\n"), true), Some(Plan { first: Encoder::VideoToolbox { hwaccel: false }, fallback: Some(x) }));
        assert_eq!(choose(Some(&both), Some(hw), false), Some(Plan { first: x, fallback: None }), "VideoToolbox only on macOS");
        assert_eq!(choose(Some(vt), Some(hw), true), Some(Plan { first: Encoder::VideoToolbox { hwaccel: true }, fallback: None }));
        assert_eq!(choose(Some(x264), None, true), Some(Plan { first: x, fallback: None }));
        // An LGPL build without x264 and no VideoToolbox: nothing to make H.264 with.
        assert_eq!(choose(Some(" V....D libx264rgb  libx264 RGB\n A....D aac  AAC\n"), Some(hw), true), None);
        // A listing that could not be read: try libx264.
        assert_eq!(choose(None, None, true), Some(Plan { first: x, fallback: None }));
    }

    #[test]
    fn videotoolbox_only_for_large_h264_and_hevc() {
        let both = " V....D libx264  libx264 H.264\n V....D h264_videotoolbox  VideoToolbox H.264 Encoder\n";
        let hw = "Hardware acceleration methods:\nvideotoolbox\n";
        let plan = choose(Some(both), Some(hw), true).unwrap();
        let video = |codec: Option<&str>, w: u32, h: u32| MediaInfo {
            duration: Some(10.0),
            video: codec.map(String::from),
            audio: None,
            width: Some(w),
            height: Some(h),
        };
        // What runs: the first encoder's arguments for that video.
        let runs = |info: &MediaInfo| {
            let p = plan.for_video(info);
            let a = args(Path::new("/v.mov"), 0.0, p.first).into_iter().map(|s| s.into_string().unwrap()).collect::<Vec<_>>();
            (p, a.join(" "))
        };
        let hardware = |info: MediaInfo, what: &str| {
            let (p, a) = runs(&info);
            assert_eq!(p, plan, "{what}: VideoToolbox, libx264 if it fails");
            assert!(a.contains("-hwaccel videotoolbox") && a.contains("h264_videotoolbox"), "{what}: {a}");
        };
        let software = |info: MediaInfo, what: &str| {
            let (p, a) = runs(&info);
            assert_eq!(p, Plan { first: Encoder::Libx264, fallback: None }, "{what}: straight to libx264");
            assert!(!a.contains("videotoolbox") && a.contains("libx264"), "{what}: {a}");
        };
        hardware(video(Some("hevc"), 1920, 1080), "hevc 1080p");
        hardware(video(Some("h264"), 1280, 720), "h264 720p");
        hardware(video(Some("h264"), 1080, 1920), "h264 portrait 1080x1920");
        software(video(Some("hevc"), 854, 480), "hevc 480p");
        software(video(Some("h264"), 1280, 719), "h264 below 720 lines");
        software(video(Some("mjpeg"), 320, 240), "mjpeg 320x240");
        software(video(Some("h263"), 352, 288), "h263 352x288");
        software(video(Some("mjpeg"), 1920, 1080), "mjpeg 1080p");
        software(video(Some("h263"), 1408, 1152), "h263 at its largest");
        software(video(Some("mpeg4"), 1920, 1080), "mpeg4 1080p");
        software(video(Some("mpeg2video"), 1920, 1080), "mpeg2 1080i");
        software(video(None, 1920, 1080), "unknown codec");
        software(MediaInfo { height: None, width: None, ..video(Some("hevc"), 0, 0) }, "unknown size");
        // VideoToolbox listed, the video does not suit it: the same as a
        // computer without it.
        let x264_only = choose(Some(" V....D libx264  libx264 H.264\n"), Some(hw), true).unwrap();
        let small = video(Some("mjpeg"), 320, 240);
        assert_eq!(plan.for_video(&small), x264_only.for_video(&small));
        // Without libx264 VideoToolbox is all there is: it is tried anyway.
        let vt_only = choose(Some(" V....D h264_videotoolbox  VideoToolbox\n"), Some(hw), true).unwrap();
        assert_eq!(vt_only.for_video(&small), vt_only);
        // Not on macOS: libx264 whatever the video.
        let off = choose(Some(both), Some(hw), false).unwrap();
        assert_eq!(off.for_video(&video(Some("hevc"), 3840, 2160)).first, Encoder::Libx264);
    }

    fn frag(t: f64, size: usize) -> Piece {
        Piece::Fragment { time: t, data: Bytes::from(vec![0u8; size]) }
    }

    fn drain(b: &mut Buffer, id: u64) -> usize {
        let mut n = 0;
        while let Next::Data(_) = b.next(id) {
            n += 1;
        }
        n
    }

    #[test]
    fn buffer_positions() {
        let mut b = Buffer::new(10.0, 1 << 20, 30.0);
        // Before anything came: the start itself waits for it.
        assert_eq!(b.find(10.0), Some(0));
        assert_eq!(b.find(9.9), None);
        let r = b.attach(0);
        assert_eq!(b.next(r), Next::Wait, "nothing before the header");
        b.add(Piece::Init(Bytes::from_static(b"init")));
        assert_eq!(b.next(r), Next::Data(Bytes::from_static(b"init")));
        for i in 0..5 {
            b.add(frag(i as f64 * 2.0, 10));
        }
        assert_eq!(b.end(), 18.0);
        assert_eq!(b.find(10.0), Some(0));
        assert_eq!(b.find(13.9), Some(1));
        assert_eq!(b.find(14.0), Some(2));
        assert_eq!(b.find(28.0), Some(4), "a little ahead waits for what comes");
        assert_eq!(b.find(28.1), None, "too far ahead");
        assert_eq!(drain(&mut b, r), 5);
        assert_eq!(b.next(r), Next::Wait);
        b.finish();
        assert_eq!(b.end(), 20.0);
        assert_eq!(b.next(r), Next::End);
        assert_eq!(b.find(20.4), Some(4));
        assert_eq!(b.find(20.6), None, "a finished buffer ends where the video does");
        // A second reader from the middle: the header, then its fragment on.
        let s = b.attach(b.find(15.0).unwrap());
        assert!(matches!(b.next(s), Next::Data(d) if &d[..] == b"init"));
        assert_eq!(drain(&mut b, s), 3);
        b.clear();
        assert_eq!(b.next(s), Next::Gone);
        assert_eq!(b.readers(), 0);
    }

    #[test]
    fn eviction_keeps_what_a_reader_needs() {
        let mut b = Buffer::new(0.0, 100, 30.0);
        b.add(Piece::Init(Bytes::from_static(b"i")));
        let slow = b.attach(0);
        let fast = b.attach(0);
        for i in 0..10 {
            assert_eq!(b.add(frag(i as f64 * 2.0, 30)), 0, "the slow reader needs them all");
        }
        assert_eq!(b.bytes(), 301);
        assert!(b.should_pause(), "over the budget and nothing can go: ffmpeg waits");
        drain(&mut b, fast);
        // The slow reader sends three: those three can go.
        b.next(slow);
        for _ in 0..3 {
            b.next(slow);
        }
        b.add(frag(20.0, 30));
        assert_eq!(b.dropped(), 3);
        assert_eq!(b.bytes(), 1 + 8 * 30);
        // Once it has gone, down to the budget (always one fragment kept).
        b.detach(slow);
        assert!(b.bytes() <= 100, "{}", b.bytes());
        assert_eq!(b.dropped(), 8);
        b.detach(fast);
        assert!(b.find(0.0).is_none(), "dropped fragments are not offered again");
        assert_eq!(b.find(17.0), Some(8));
        // Without readers it drops to one fragment over the budget.
        let mut c = Buffer::new(0.0, 10, 30.0);
        for i in 0..5 {
            c.add(frag(i as f64, 30));
        }
        assert_eq!((c.fragments(), c.dropped()), (1, 4));
    }

    #[test]
    fn pausing_follows_what_was_sent() {
        let mut b = Buffer::new(0.0, 1 << 20, 30.0);
        assert!(b.should_pause(), "nobody reads");
        let r = b.attach(0);
        b.add(Piece::Init(Bytes::from_static(b"i")));
        for i in 0..=15 {
            b.add(frag(i as f64 * 2.0, 1));
        }
        assert!(!b.should_pause(), "30 s ahead is not more than 30 s");
        b.add(frag(32.0, 1));
        assert!(b.should_pause(), "32 s ahead of what was sent");
        b.next(r);
        b.next(r);
        assert!(b.should_pause(), "sent up to 0 s");
        b.next(r);
        assert!(!b.should_pause(), "sent up to 2 s: 30 s ahead");
        // The furthest reader counts; a new one from the start does not hold ffmpeg.
        let late = b.attach(0);
        assert!(!b.should_pause());
        b.detach(r);
        assert!(b.should_pause(), "only the one at 0 s is left");
        b.detach(late);
        assert!(b.should_pause());
    }
}
