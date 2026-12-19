# shoebox

A small, portable photo library that lives on the external drive next to the
photos. Originals are never modified or copied; shoebox only keeps an index
(SQLite) and a preview cache in `.shoebox/` on the same drive.

```
shoebox/
  core/         Rust: scanner, database, web UI (single binary per platform)
  recognizer/   Python: face recognition worker (optional)
  scripts/      build and fixture scripts
  docker/       development container
  docs/         plan, decisions, open items, the user guide
```

## Status

Every planned feature is built; some still wait for their check on the real
drives. Overview and status: [docs/plan.md](docs/plan.md); open items:
[docs/open.md](docs/open.md); how to use it: the guide in `docs/guide/`.

## Install and set up

Unpack `shoebox-macos.tar.gz` (one folder, `shoebox-macos/`, with three
things on top: `Start shoebox.command`, `guide/`, and `program/` with the
program `shoebox`, its two libraries, `recognizer/`, `sources/` and the
licences; keep the folder together). Always start it with
`Start shoebox.command`: it takes the browser's quarantine mark off the files
in `program/`, without which macOS blocks the program when it loads
`libheif.1.dylib`. Then one of two ways:

- **On the drive.** Copy the whole `shoebox-macos` folder into the top folder
  of the photo drive (`/Volumes/MyDrive/shoebox-macos/`, next to the photo
  folders) and double-click `Start shoebox.command` in it. Do not create
  `.shoebox` yourself; the first scan makes it. Add-ons go into
  `shoebox-macos/program/recognizer/` on the drive and travel with it. Other systems
  get their own folder beside it (`shoebox-windows/`, each with its own add-ons).
- **On the computer.** Move the whole unpacked folder somewhere permanent
  (Documents, not Downloads), double-click `Start shoebox.command`, and add
  the drives by path in the Control Panel. Add-ons go into its
  `program/recognizer/` and serve every drive.

The Control Panel's step 1, **Add-ons**, installs Faces (~40 MB) and/or Pets
(~140 MB), independent of each other, on top of Python and OpenCV (~200 MB per
kind of computer, always installed with the first add-on). Where shoebox looks
for them: only `recognizer/` next to the program, `program/recognizer/` (never a drive's own
`.shoebox/`, which a drive from somebody else could fill). The models are the same on every computer; Python
and OpenCV is per kind (`recognizer/runtime/<os>-<arch>/`), so a drive moved
to another kind of Mac needs one more install there (the models are kept).
Terminal users: `recognizer/install.sh [--faces] [--pets]`, on
Windows `recognizer\install.ps1 [-Faces] [-Pets]`
([recognizer/README.md](recognizer/README.md)).

## Guide

A landing page and handbook as plain HTML and text, one per language (English
and German). They come in the `guide/` folder of `shoebox-macos.tar.gz` from
every release: open `guide/shoebox-en.html` or `guide/shoebox-de.html` in a
browser (`shoebox-en.txt` / `shoebox-de.txt` hold the same text). Sources and
how to edit them: [docs/guide/](docs/guide/README.md). The screenshots and the
text copies are made by CI from the code of each release, not kept in git.

## License

shoebox is not open source (yet): `LICENSE.txt` (English and German) allows
private, non-commercial use and keeps all other rights with the author. It sits
next to the program in every release archive.

## Third-party licenses

`THIRD-PARTY-LICENSES.txt` lists the libraries inside the binary (Rust crates,
libheif and libde265, Leaflet) with their licence texts. It sits next to the
program in every release archive. After a change to `Cargo.lock` or to
`core/web/vendor/`, regenerate it with `python3 scripts/third-party-licenses.py`
(the release job checks it).

## Video previews (optional)

On macOS, `shoebox scan` (and the server) make video previews with
AVFoundation, the system's own video framework: every video QuickTime can play
(H.264, HEVC, ProRes in `.mov`, `.mp4`, `.m4v`, `.3gp`), turned upright, no
ffmpeg needed (`core/src/avposter.rs`). Without anything extra, a video the
server has no preview for still gets one from the browser: the web UI grabs a frame the first time the video is on screen
and sends it back; the server decodes it, encodes a preview of its own and
keeps it in `thumbs.db` (only while that video has no preview). `ffmpeg` is
optional: it comes after AVFoundation; with it, `shoebox scan` makes every
video preview up front, also for videos neither the Mac nor the browser can
read (`.avi`, `.mkv`, `.mts`, `.mpg`; HEVC on a Windows PC without Microsoft's
HEVC add-on), and replaces the browser's ones. On Linux it is the only way to
get previews at scan time. It
is not bundled; put a static build next to the shoebox binary on the drive (or
have one on PATH):

1. Download a static `ffmpeg` for the computer that runs shoebox:
   - macOS on Intel: [evermeet.cx/ffmpeg](https://evermeet.cx/ffmpeg/)
     (the zip with the `ffmpeg` binary). It also runs on Apple Silicon
     through Rosetta, so one copy serves both Macs.
   - macOS on Apple Silicon only: [osxexperts.net](https://www.osxexperts.net/)
     has native arm64 builds.
   - Linux: [johnvansickle.com/ffmpeg](https://johnvansickle.com/ffmpeg/)
     (`ffmpeg-release-amd64-static.tar.xz`).
2. Copy the `ffmpeg` binary next to the shoebox program (the folder
   `program/` in the unpacked `shoebox-macos/`). The name must be exactly
   `ffmpeg`.
3. On macOS, in Terminal:

   ```sh
   cd "<the folder you put ffmpeg in>"
   xattr -d com.apple.quarantine ffmpeg   # only if downloaded via a browser
   chmod +x ffmpeg
   ./ffmpeg -version                      # must print a version, not an error
   ```

4. Restart `shoebox serve` (it looks for ffmpeg when it starts) or run
   `shoebox scan` again: videos that had no preview get one, and the "no
   ffmpeg" note disappears from the status line in the web UI.

With ffmpeg the photo app also plays the videos the browser cannot (an
`.avi`, `.mts`, HEVC in Chrome or Firefox): the lightbox tries the original
first and, when it does not play, has ffmpeg convert it to H.264/AAC while you
watch (`core/src/playback.rs`, `core/web/playback.js`). Only for the browser on
the computer that runs shoebox, one video at a time; the converted video lives
in memory only and is never saved.

shoebox only ever runs ffmpeg to read a video and pipe one frame, or the
converted video, to itself; it never writes next to the original. Order and reasons: "Decoders" in
docs/decisions.md (Media Foundation on Windows is planned).
Static ffmpeg builds are GPL; fine for your own drive, check the terms
before passing the drive's binaries on.

## Building

Development happens in Docker (Linux build):

```sh
docker build -t shoebox-dev -f docker/Dockerfile.dev docker
docker/dev.sh sh -c 'DEPS_DIR=/target/deps scripts/build.sh'
docker/dev.sh sh -c 'scripts/make-fixtures.sh /target/fixtures && SHOEBOX_FIXTURES=/target/fixtures DEPS_DIR=/target/deps scripts/build.sh "" test'
docker/dev.sh sh -c 'scripts/make-fixtures.sh /target/fixtures && /target/*/release/shoebox probe /target/fixtures'
```

Windows (`x86_64-pc-windows-msvc`): from Git Bash with Visual Studio and CMake,
`scripts/build.sh x86_64-pc-windows-msvc` builds `shoebox.exe` and copies
`heif.dll` and `libde265.dll` next to it (CI: `release-by-hand.yml`, started
by hand with system `windows`, which can also add it to a release). The C runtime is linked in, so nothing needs to be installed on the PC.

macOS binaries (universal: Intel macOS 10.13+ and Apple Silicon) are built by
GitHub Actions (`.github/workflows/build.yml`), or locally with rustup:

```sh
export PATH=/opt/homebrew/opt/rustup/bin:$PATH   # Homebrew's rustup is keg-only
rustup target add x86_64-apple-darwin aarch64-apple-darwin
scripts/build.sh x86_64-apple-darwin
scripts/build.sh aarch64-apple-darwin
mkdir -p dist && for f in shoebox libheif.1.dylib libde265.0.dylib; do
    lipo -create -output "dist/$f" \
        "core/target/x86_64-apple-darwin/release/$f" \
        "core/target/aarch64-apple-darwin/release/$f"
done
```

Building needs CMake and Xcode's clang. The build never uses Homebrew's
libheif: `scripts/build.sh` points the linker straight at the libraries from
`scripts/build-deps.sh`.

HEIC support comes from libheif + libde265, built by `scripts/build-deps.sh`
as shared, decoder-only libraries. Both are LGPL, so they ship as separate
files next to the program (`libheif.1.dylib`, `libde265.0.dylib`; on Linux
`libheif.so.1`, `libde265.so.0`), where the program looks for them (rpath
`@executable_path` / `$ORIGIN`) and where anyone can put a build of their own.
`scripts/build.sh` copies them next to the release binary; debug builds and
tests find them in the deps folder. The release archive also carries their
source archives (`sources/`). Keep the program and the two libraries together:
a program copied on its own does not start.
