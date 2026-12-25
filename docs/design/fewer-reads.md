# Fewer reads in scan and recognition (planned)

December 2026. Nothing of this is built. Linked from [open.md](../open.md).
Each step, when it is merged: its part of this file deleted; the file goes
with the last step.

Two libraries on the old Intel MacBook (i7-6700HQ, 4 cores / 8 threads,
16 GB) were slow for two different reasons: one drive could not deliver the
bytes, on the other the recognizer did not use the computer. Both point to
the same design question: every pass reads and decodes each original again.

## 1. What was measured

**Old hard disk, scan** (`/Volumes/EXMAC/Photos`, 51,269 files, 154 GB,
about 3 MB per file, HFS+, Samsung HD154UI in a USB case):

- The case was linked at **12 Mb/s (USB 1.1)**, on a bus where an iPhone got
  480 Mb/s: 0.8 to 1.0 MB/s at most (`iostat`). One read of 154 GB takes about
  43 hours. Not shoebox's fault, but shoebox did not say so.
- Indexing ran at 0.4 files/s and read **about 2.4 MB per file** (the
  process's `diskio_bytesread` from `proc_pid_rusage`, over 2 minutes). Indexing
  should read the quick hash (64 KB head and tail) and the metadata head,
  together a few hundred KB. macOS read-ahead is not it (asking for 128 KB read
  135 KB). Not yet known which call reads the rest; suspect:
  `media::read_metadata` falls back to `ImageReader::into_dimensions` when EXIF
  has no width, and `image` 0.25's `JpegDecoder::new` reads the **whole file**
  (`read_to_end`) for it. A rough sample (37 JPEGs) suggests few files take
  that path, so it may not be all of it. To measure first (step 1).
- After indexing, the thumbnail pass reads each file whole again (up to 8
  threads at once, which on one spinning disk only adds seeks), and the full
  hash pass a third time: about 3 × 154 GB, roughly 5 days at that speed.

**SSD, pets pass** (`/Volumes/Extreme SSD/Photos`, 78,591 pictures, SanDisk
Extreme on 10 Gb/s): `shoebox recognize --pets` at **1.8 pictures/s, about
12 hours**.

- Reading is not the limit: the SSD delivered 3.9 MB/s of the hundreds it can.
- The worker is the limit and uses about **2.2 of 8 threads**: its main Python
  thread about 50 %, the 8 compute threads about 10 % each. shoebox's two
  `prepare` threads mostly wait for the channel (`run_pass`, depth 4).
- The pet detector (YOLOX-S, 640 px input) runs on `cv2.dnn`; only the
  embedder (PP-ResNet50) uses onnxruntime, which is bundled anyway.
- Each photo goes over as a JPEG copy of 1600 px (`recognize::EDGE`), encoded
  by shoebox and decoded again by the worker, for a detector that looks at
  640 px.

**Reads per original today** (each a full read; the JPEG decode itself is
scaled, `decode_jpeg_scaled`, so it is cheap):

| pass | reads the original |
|---|---|
| scan: index | quick hash + metadata (should be small, see above) |
| scan: thumbnails | whole file, decoded at 384 px |
| scan: full hash | whole file |
| recognize: faces | whole file, decoded at 1600 px |
| recognize: turned faces (`--rotated`) | whole file again |
| recognize: pets | whole file again |
| recognize: text | whole file again |

Up to seven reads of each photo. On an SSD that costs time in decoding; on a
slow drive every read is hours.

## 2. Plan

### Step 1: measure (no behaviour change)

`scripts/bench-reads.py`: runs `shoebox scan` and `shoebox recognize` on a
copy of a library and prints, per pass, bytes read per file
(`proc_pid_rusage` on macOS, `/proc/<pid>/io` on Linux), files per second and
CPU per process. The worker gets a timing field per reply (decode, detect,
embed, in ms) that `recognize` sums up in its last line. Settles what reads
the 2.4 MB in indexing, and what the worker's 550 ms per picture are.

### Step 2: indexing reads only the head of a file

Whatever step 1 finds. If it is the JPEG size: read width and height from the
first SOF marker in the head shoebox already reads (a small parser in
`media.rs`), never `into_dimensions` on a JPEG. Expected: indexing reads less
than 300 KB per file.

### Step 3: one read for thumbnail and full hash

The thumbnail pass reads the file anyway: hash the bytes it reads and store
the full hash with the thumbnail, so the hash pass only takes what has no
thumbnail (videos: posters read only part of the file, those keep their own
hash read). The guard stays as it is (size, mtime and created before and
after, `read_unchanged`); the hash is now of exactly the bytes that were
decoded, which is stronger than today. Saves one full read of the library.
Needs an entry in decisions.md (the scan's passes are no longer separate).

### Step 4: one read and one decode for all recognition passes

Today each task is a pass of its own over all photos, started by its own
Control Panel button: faces (`recognize`, task `faces`), faces lying down
(`recognize_rotated`, task `faces-rot`: the same copy turned 90° and 270°),
pets (`recognize_pets`) and text (`recognize_text`). Four buttons, four
reads and decodes of every photo.

One run instead: for each photo, shoebox reads and decodes it once, makes the
1600 px copy (and the two turned copies if "lying down" is on) and sends it in
one request with the list of tasks still pending for that photo (protocol 3).
The worker answers faces, turned faces, pets and text for that photo
together; the results go to `recog.looked` per task as today, so a run can
stop anywhere and resume, and a task added later only reads the photos it
has not seen. A photo whose tasks are all done is not read. Saves up to
three reads and decodes per photo.

Open question: one worker with all models (memory: about 300 MB of models
together, plus the text models) or one worker per task fed from the same
decoded copy (uses more cores, see step 5). Decide after step 5 with the
bench.

**Control Panel** (`core/launcher-web`, `launcher.rs`): the four buttons
"Recognize", "Recognize lying down", "Recognize pets" and "Recognize text"
become one **Recognize** button with ticks for what to look for: Faces, Faces
lying down (slower), Cats and dogs, Text (slow). A tick is off and says which
add-on is missing when that add-on is not installed (as `addonMissing` does
for the buttons today). The ticks are kept like the other launcher settings
(`/api/config`), first on: Faces, and Pets where installed; lying down and
Text off as today. One job kind `recognize` with the tasks as a list
(`{kind: "recognize", tasks: ["faces", "pets"]}`); the old kinds are refused
like any unknown one. "Recognition stats" stays as it is.

The progress is one line for the run, not one per pass: "photos 2,300 of
78,591 (faces, pets; 6.1/s, about 3.5 hours left)", plus at the end one line
per task with what it found. A run still runs beside the photo app
(`runs_beside_app`).

The command line keeps its flags (`shoebox recognize --rotated --pets
--text`), now as one run. "Recognition after a scan while the photo app runs"
(open.md, section 5) starts the same run with the ticked tasks.

Tests (on top of section 3): Rust API tests of `/api/job` with
`kind: "recognize"` and a task list (each task alone, all of them, an empty
list and an unknown task refused, a task whose add-on is missing refused with
the add-on's name, the old kinds refused); a mocked launcher test that the
ticks follow the add-ons and the saved config and that the button sends the
ticked tasks. Guide: "Get started in three steps", the Control Panel button
list and "Words in photos" name the one button and its ticks instead of the
four buttons, in both languages.

### Step 5: the worker uses the computer

In order of expected gain, each measured with the bench before the next:

1. YOLOX through onnxruntime as the embedder already is (`cv2.dnn` stays the
   fallback without onnxruntime).
2. Two worker processes for a pass, each with half the threads
   (`intra_op_num_threads`, `cv2.setNumThreads`), fed from the same queue;
   `run_pass` gets more `prepare` threads to keep both busy.
3. Raw pixels instead of a JPEG copy (no encode in shoebox, no decode in the
   worker), if step 1 shows the JPEG round trip matters.

Target: the pets pass at 6+ pictures/s on the MacBook (about 3.5 hours for
78,591 instead of 12).

### Step 6: say when a drive is slow

The scan measures its read rate over the first minute; under 5 MB/s it says so
in the launcher with the time it expects ("This drive reads at 1 MB/s; the
scan will take about 2 days. A USB 1.1 link or an old hub can cause that.").
In the Control Panel that is a line of its own above the job's progress (a
warning, not an error; the scan goes on), with a key in `en.json` and
`de.json`; the job's progress lines get the time left for scan and
recognition alike.
On a spinning disk (or a rate that falls with more threads) the thumbnail pass
reads with one thread and decodes with the others.

## 3. Tests

- Step 2: a Rust test that indexing a 10 MB JPEG without an EXIF size reads
  less than 1 MB of it (a reader that counts, or `diskio` around the call) and
  still stores its width and height; a JPEG with EXIF size unchanged.
- Step 3: scan tests: after one scan every image has a thumbnail and a full
  hash; a file changed between thumbnail and hash is refused (the guard test
  that exists for the hash pass, now for the joined pass); the hash equals
  `fingerprint::full_hash` of the file.
- Step 4: with the fake worker, a photo with faces done and pets pending is
  read once and only asked for pets; a run with all tasks reads each photo
  once (count `prepare` calls); resume after interruption keeps what is done.
- Step 5: recognizer unit tests that the onnxruntime YOLOX gives the same boxes
  as `cv2.dnn` on the test pictures (within a pixel); speed only in the bench,
  not as a test.
- Step 6: the rate check as a unit test on a fake clock; the message in both
  languages (`i18n.rs`).

The guide changes with step 4 (one Recognize button with ticks instead of
four buttons) and step 6 (the slow-drive message).
