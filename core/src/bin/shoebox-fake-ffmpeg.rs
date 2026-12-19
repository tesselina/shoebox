//! A stand-in for ffmpeg in the tests of converted playback
//! (`core/tests/playback.rs`). It writes a real fragmented MP4 (`ftyp`,
//! `moov`, then `moof` + `mdat` pairs, every second `mdat` in the 64-bit form)
//! and puts its process id and arguments into the `moov` (an `echo` box in
//! `udta`, as JSON), so a test sees which run made a stream and how it was
//! asked. It reads nothing but its input and writes nothing but stdout and
//! stderr.
//!
//! The "video" is a text file of `key=value` lines after the line
//! `shoebox-fake-video`:
//!
//! | Key | Default | Meaning |
//! |---|---|---|
//! | `duration` | 10 | seconds of video (`ffmpeg -i` says so too) |
//! | `fragment` | 2 | seconds per fragment |
//! | `bytes` | 1000 | bytes of each `mdat` |
//! | `video`, `audio` | `hevc`, `aac` | codecs `ffmpeg -i` names (`audio=none`: no sound track) |
//! | `delay_ms` | 0 | wait before each fragment |
//! | `first_delay_ms` | 0 | wait before the first fragment |
//! | `mode` | `normal` | `fail` (an error naming the input, exit 1, no output), `silent` (no output, never ends), `broken` (the header, then a box of size 3, never ends), `fail-late` (exits 1 after two fragments), `hang-probe` (`-i` alone never ends) |
//! | `vt` | `fail` | `ok`: `h264_videotoolbox` works; otherwise a run asking for it fails before any output |
//!
//! `-encoders` lists libx264, and h264_videotoolbox too when the program's
//! name contains `vt`; `-hwaccels` lists videotoolbox then. A name with
//! `nox264` lists no libx264. A name with `hangenc` never ends `-encoders`,
//! one with `hanghw` never ends `-hwaccels`.

use std::io::Write;
use std::time::Duration;

fn mp4_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(body);
    b
}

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

fn trak(id: u32, timescale: u32, handler: &[u8; 4]) -> Vec<u8> {
    let tkhd = full(0, &[&[0u8; 8][..], &id.to_be_bytes(), &[0u8; 68]].concat());
    let mdhd = full(0, &[&[0u8; 8][..], &timescale.to_be_bytes(), &[0u8; 8]].concat());
    let hdlr = full(0, &[&[0u8; 4][..], handler, &[0u8; 13]].concat());
    let mdia = [mp4_box(b"mdhd", &mdhd), mp4_box(b"hdlr", &hdlr)].concat();
    mp4_box(b"trak", &[mp4_box(b"tkhd", &tkhd), mp4_box(b"mdia", &mdia)].concat())
}

fn traf(id: u32, dt: u64) -> Vec<u8> {
    mp4_box(b"traf", &[mp4_box(b"tfhd", &full(0, &id.to_be_bytes())), mp4_box(b"tfdt", &full(1, &dt.to_be_bytes()))].concat())
}

fn json_string(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

struct Video {
    duration: f64,
    fragment: f64,
    bytes: usize,
    video: String,
    audio: String,
    size: String,
    delay: Duration,
    first_delay: Duration,
    mode: String,
    vt_ok: bool,
}

fn read_video(path: &str) -> Option<Video> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut lines = text.lines();
    if lines.next()? != "shoebox-fake-video" {
        return None;
    }
    let mut v = Video {
        duration: 10.0,
        fragment: 2.0,
        bytes: 1000,
        video: "hevc".into(),
        audio: "aac".into(),
        size: "1920x1080".into(),
        delay: Duration::ZERO,
        first_delay: Duration::ZERO,
        mode: "normal".into(),
        vt_ok: false,
    };
    for l in lines {
        let Some((k, val)) = l.split_once('=') else { continue };
        match k.trim() {
            "duration" => v.duration = val.trim().parse().ok()?,
            "fragment" => v.fragment = val.trim().parse().ok()?,
            "bytes" => v.bytes = val.trim().parse().ok()?,
            "video" => v.video = val.trim().into(),
            "audio" => v.audio = val.trim().into(),
            "size" => v.size = val.trim().into(),
            "delay_ms" => v.delay = Duration::from_millis(val.trim().parse().ok()?),
            "first_delay_ms" => v.first_delay = Duration::from_millis(val.trim().parse().ok()?),
            "mode" => v.mode = val.trim().into(),
            "vt" => v.vt_ok = val.trim() == "ok",
            _ => {}
        }
    }
    Some(v)
}

fn forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let name = std::path::Path::new(&args[0]).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let vt = name.contains("vt");
    if args.iter().any(|a| a == "-encoders") {
        if name.contains("hangenc") {
            forever();
        }
        println!("Encoders:\n V..... = Video\n ------");
        if !name.contains("nox264") {
            println!(" V....D libx264              libx264 H.264 / AVC / MPEG-4 AVC / MPEG-4 part 10 (codec h264)");
        }
        if vt {
            println!(" V....D h264_videotoolbox    VideoToolbox H.264 Encoder (codec h264)");
        }
        println!(" A....D aac                  AAC (Advanced Audio Coding)");
        return;
    }
    if args.iter().any(|a| a == "-hwaccels") {
        if name.contains("hanghw") {
            forever();
        }
        println!("Hardware acceleration methods:");
        if vt {
            println!("videotoolbox");
        }
        return;
    }
    let Some(src) = args.iter().position(|a| a == "-i").and_then(|i| args.get(i + 1)) else {
        eprintln!("no input");
        std::process::exit(1);
    };
    let Some(v) = read_video(src) else {
        eprintln!("{src}: Invalid data found when processing input");
        std::process::exit(1);
    };
    if args.last().map(String::as_str) != Some("pipe:1") {
        // `ffmpeg -i <src>`: describe it, as ffmpeg does, on stderr.
        if v.mode == "hang-probe" {
            forever();
        }
        let d = v.duration;
        eprintln!("Input #0, mov,mp4,m4a,3gp,3g2,mj2, from '{src}':");
        eprintln!("  Duration: {:02}:{:02}:{:05.2}, start: 0.000000, bitrate: 1000 kb/s", (d / 3600.0) as u64, ((d % 3600.0) / 60.0) as u64, d % 60.0);
        eprintln!("  Stream #0:0[0x1](und): Video: {} (Main) (tag / 0x31637668), yuv420p(tv), {}, 25 fps", v.video, v.size);
        if v.audio != "none" {
            eprintln!("  Stream #0:1[0x2](und): Audio: {} (LC), 48000 Hz, stereo, fltp", v.audio);
        }
        eprintln!("At least one output file must be specified");
        std::process::exit(1);
    }
    if args.iter().any(|a| a == "h264_videotoolbox") && !v.vt_ok {
        eprintln!("[h264_videotoolbox @ 0x1] Error: cannot create compression session for {src}");
        std::process::exit(1);
    }
    match v.mode.as_str() {
        "fail" => {
            eprintln!("{src}: Error while decoding stream #0:0: Invalid data found when processing input");
            std::process::exit(1);
        }
        "silent" => forever(),
        _ => {}
    }
    let ss: f64 = args.iter().position(|a| a == "-ss").and_then(|i| args.get(i + 1)).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    let echo = format!(
        "{{\"pid\":{},\"args\":[{}]}}",
        std::process::id(),
        args[1..].iter().map(|a| json_string(a)).collect::<Vec<_>>().join(",")
    );
    let mut tracks = trak(1, 1000, b"vide");
    if v.audio != "none" {
        tracks.extend(trak(2, 48000, b"soun"));
    }
    tracks.extend(mp4_box(b"udta", &mp4_box(b"echo", echo.as_bytes())));
    let mut out = std::io::stdout().lock();
    let mut write = |b: &[u8]| {
        if out.write_all(b).and_then(|()| out.flush()).is_err() {
            // The reader went (or killed us): as ffmpeg, stop.
            std::process::exit(1);
        }
    };
    write(&[mp4_box(b"ftyp", b"isom\0\0\x02\0isomiso6"), mp4_box(b"moov", &tracks)].concat());
    if v.mode == "broken" {
        write(&[0, 0, 0, 3, b'm', b'o', b'o', b'f']);
        forever();
    }
    std::thread::sleep(v.first_delay);
    let mut i = 0u64;
    loop {
        let t = i as f64 * v.fragment;
        if ss + t >= v.duration - 1e-9 {
            break;
        }
        if v.mode == "fail-late" && i == 2 {
            eprintln!("{src}: Error while decoding");
            std::process::exit(1);
        }
        std::thread::sleep(v.delay);
        let mut trafs = traf(1, (t * 1000.0).round() as u64);
        if v.audio != "none" {
            trafs.extend(traf(2, (t * 48000.0).round() as u64 + 7));
        }
        let moof = mp4_box(b"moof", &[mp4_box(b"mfhd", &full(0, &(i as u32 + 1).to_be_bytes())), trafs].concat());
        let data = vec![(i % 251) as u8; v.bytes];
        let mdat = if i % 2 == 1 { large_box(b"mdat", &data) } else { mp4_box(b"mdat", &data) };
        write(&[moof, mdat].concat());
        i += 1;
    }
}
