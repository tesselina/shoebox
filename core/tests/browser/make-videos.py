#!/usr/bin/env python3
"""Videos for playback-e2e.mjs: a 60 s HEVC video with sound (Chromium on
Linux plays no HEVC, so the lightbox falls back to the converted stream) and a
Live Photo (a JPEG and a 3 s HEVC .MOV of the same name and moment).

    make-videos.py <folder>

Needs Pillow and an ffmpeg with libx265 on PATH; exits 2 without them.
"""
import datetime
import os
import shutil
import subprocess
import sys

from PIL import Image

out = sys.argv[1]
ffmpeg = shutil.which("ffmpeg")
if not ffmpeg or "libx265" not in subprocess.run([ffmpeg, "-hide_banner", "-encoders"], capture_output=True, text=True).stdout:
    sys.exit(2)
os.makedirs(out, exist_ok=True)


def video(path, seconds, size, when, sound):
    cmd = [ffmpeg, "-v", "error", "-f", "lavfi", "-i", f"testsrc2=size={size}:rate=25:duration={seconds}"]
    if sound:
        cmd += ["-f", "lavfi", "-i", f"sine=frequency=440:duration={seconds}", "-c:a", "aac"]
    cmd += ["-c:v", "libx265", "-preset", "ultrafast", "-x265-params", "log-level=error", "-tag:v", "hvc1",
            "-pix_fmt", "yuv420p", "-metadata", "creation_time=" + when.strftime("%Y-%m-%dT%H:%M:%SZ"), "-y", path]
    subprocess.run(cmd, check=True)
    t = when.replace(tzinfo=datetime.timezone.utc).timestamp()
    os.utime(path, (t, t))


video(os.path.join(out, "CLIP_0001.MOV"), 60, "640x360", datetime.datetime(2024, 5, 2, 12, 0), True)
when = datetime.datetime(2024, 5, 1, 12, 0)
still = os.path.join(out, "IMG_0002.JPG")
ex = Image.Exif()
ex.get_ifd(0x8769)[0x9003] = when.strftime("%Y:%m:%d %H:%M:%S")
ex.get_ifd(0x8769)[0x9010] = "+00:00"
Image.new("RGB", (480, 360), (200, 120, 60)).save(still, quality=85, exif=ex)
video(os.path.join(out, "IMG_0002.MOV"), 3, "480x360", when, True)
