// Converted playback of a video the browser cannot play
// (docs/decisions.md, "Decoders"; the server side is `playback.rs`).
//
// The browser decides: every <video> of the lightbox (a movie and the motion
// of a Live Photo) gets the original first. Only when it fires `error`, or
// loads with no picture (`videoWidth` 0: the sound plays, the picture does
// not), the page asks the server for the video converted to H.264/AAC on this
// computer (`playback?start=`) and plays it through Media Source Extensions:
// a fragmented MP4 has no index, so a plain `src` could not seek in it.
// Nothing is kept: the server holds one video in memory, the page asks again
// from the new place on a seek outside what it has.

// Endings that are played converted at once, without the try with the
// original: Safari plays MPEG transport and program streams but freezes on a
// seek in them, with no error, so the fall-back would never come.
var CONVERT_FIRST = ['mpg', 'mpeg', 'mts', 'm2ts', 'ts'];
// The page stops reading the stream while it has this many seconds ahead of
// the play position (the server pauses ffmpeg when its reader stops).
var PLAY_AHEAD_S = 30;
// A video that has played this long and decoded no audio although it has a
// sound track plays silently (Chrome with IMA ADPCM): converted instead.
var AUDIO_CHECK_S = 1;
var MIME_AV = 'video/mp4; codecs="avc1.640028, mp4a.40.2"';
var MIME_V = 'video/mp4; codecs="avc1.640028"';

// `available`: the server has an ffmpeg and this is its computer (`/api/info`
// `playback`); `cur`: the one video of the lightbox (`playVideo`).
var playback = { available: false, cur: null };

function convertFirst(name) {
  var dot = (name || '').lastIndexOf('.');
  return dot > 0 && CONVERT_FIRST.indexOf(name.slice(dot + 1).toLowerCase()) >= 0;
}

// Plays the video of `base` (a file's API route) in `v`. `name` is the file's
// name (its ending), null when not known (a Live Photo's motion is a .mov).
// `opts.converted`: converted at once ("Play converted"); `opts.failed()`:
// called when nothing can be played, after the notice is shown.
function playVideo(v, base, name, opts) {
  stopPlayback();
  var p = { v: v, base: base, mode: 'original', opts: opts || {}, ctl: null, ms: null, sb: null, info: null, run: 0, resume: null, heard: false, cutoffs: 0 };
  playback.cur = p;
  v.addEventListener('error', function () {
    if (playback.cur !== p) return;
    if (p.mode === 'original') convertVideo(p, 0);
    // The converted stream itself does not play (no MSE for H.264 here).
    else if (p.ms && v.error) playFailed(p, tr('lb.video_unplayable'));
  });
  v.addEventListener('loadedmetadata', function () {
    if (playback.cur === p && p.mode === 'original' && v.videoWidth === 0) convertVideo(p, 0);
  });
  v.addEventListener('timeupdate', function () {
    if (playback.cur !== p) return;
    if (p.mode === 'original') checkSound(p);
    else if (p.resume && ahead(v) <= PLAY_AHEAD_S) { var go = p.resume; p.resume = null; go(); }
  });
  v.addEventListener('seeking', function () {
    if (playback.cur !== p || p.mode !== 'converted' || !p.sb) return;
    var t = v.currentTime;
    if (bufferedAt(v, t)) return;
    var end = p.info && p.info.duration;
    streamFrom(p, Math.max(0, end ? Math.min(t, end - 0.5) : t));
  });
  if (p.opts.converted || convertFirst(name)) convertVideo(p, 0);
  else v.src = base + '/original';
  return p;
}

// Stops what `playVideo` started: the request is called off, its reader and
// the MediaSource let go. The element itself is the caller's (`stopMedia`).
function stopPlayback() {
  var p = playback.cur;
  playback.cur = null;
  if (!p) return;
  p.run++;
  p.resume = null;
  if (p.ctl) p.ctl.abort();
}

// "Play converted" in the info panel: the open video converted from where it
// is, also when the original plays.
function playConvertedNow() {
  var p = playback.cur;
  if (p && p.v.parentNode && p.mode === 'original') { convertVideo(p, p.v.currentTime || 0); return; }
  if (p && p.v.parentNode) return; // converted already
  var d = state.data, i = state.open;
  if (!d || i < 0) return;
  if (d.kinds[i] === 'v') {
    var v = $('stage').querySelector('video');
    if (v) playVideo(v, fileBase(d.ids[i]), null, { converted: true });
  } else if (state.live[d.ids[i]]) playLive(true);
}

// A silent original (Chrome decodes some sound codecs to nothing, with no
// error): after AUDIO_CHECK_S of playback, where the browser counts decoded
// audio bytes and has counted none, ask whether the file has sound. Without
// the counter (Safari, Firefox) nothing happens.
function checkSound(p) {
  var v = p.v;
  if (p.heard || v.currentTime < AUDIO_CHECK_S || !playback.available) return;
  p.heard = true;
  if (!('webkitAudioDecodedByteCount' in v) || v.webkitAudioDecodedByteCount > 0) return;
  api(p.base + '/playback/info', NOT_BUSY).then(function (info) {
    if (playback.cur === p && p.mode === 'original' && info.audio && v.webkitAudioDecodedByteCount === 0) {
      p.info = info;
      convertVideo(p, v.currentTime);
    }
  }).catch(function () {});
}

// The original does not play (or is not tried): the converted stream from
// `from` seconds on. The original is paused at once (its sound plays on while
// it has no picture).
function convertVideo(p, from) {
  var v = p.v;
  p.mode = 'converted';
  v.pause();
  if (!window.MediaSource) { playFailed(p, tr('lb.video_unplayable')); return; }
  var got = p.info ? Promise.resolve(p.info) : api(p.base + '/playback/info', NOT_BUSY);
  got.then(function (info) {
    if (playback.cur !== p) return;
    p.info = info;
    var mime = info.audio ? MIME_AV : MIME_V;
    if (!MediaSource.isTypeSupported(mime)) { playFailed(p, tr('lb.video_unplayable')); return; }
    var ms = p.ms = new MediaSource();
    var url = URL.createObjectURL(ms);
    // Also fired when an ended MediaSource opens again (a seek back after the end).
    ms.addEventListener('sourceopen', function () {
      URL.revokeObjectURL(url);
      if (playback.cur !== p || p.sb) return;
      if (info.duration) ms.duration = info.duration;
      // Before the SourceBuffer is there, so the seek it causes asks nothing.
      if (from > 0) v.currentTime = from;
      p.sb = ms.addSourceBuffer(mime);
      p.sb.mode = 'segments';
      streamFrom(p, from);
    });
    v.src = url;
    v.play().catch(function () {});
  }).catch(function (e) {
    if (playback.cur === p) playFailed(p, playbackError(e.status));
  });
}

// The notice for a reply of `playback` or `playback/info` that is not 200.
function playbackError(status) {
  if (status === 403) return tr('lb.play_local_only');
  if (status === 409) return tr('lb.play_changed');
  if (status === 501) return tr('lb.play_no_ffmpeg');
  if (status === 503) return tr('lb.play_busy');
  return tr('lb.play_failed');
}

function playFailed(p, text) {
  if (playback.cur !== p) return;
  stopPlayback();
  var stage = p.v.parentNode;
  if (p.opts.failed) p.opts.failed();
  if (!stage) return;
  var note = stage.querySelector('.lb-note') || stage.appendChild(el('div', 'lb-note'));
  note.textContent = text;
}

// One stream from `t` seconds on into the SourceBuffer; a newer one (a seek)
// replaces it.
function streamFrom(p, t) {
  var run = ++p.run, v = p.v, sb = p.sb;
  if (p.ctl) p.ctl.abort();
  p.resume = null;
  var ctl = p.ctl = new AbortController();
  var live = function () { return playback.cur === p && p.run === run; };
  var cutOff = function () {
    // The reply broke off (the server's ffmpeg failed or the original changed
    // after the header): once more from where the buffer ends; the second
    // time in a row the reason comes with the next reply's status.
    if (!live()) return;
    if (++p.cutoffs > 1) { playFailed(p, tr('lb.play_failed')); return; }
    streamFrom(p, bufferedEnd(v, t));
  };
  fetch(p.base + '/playback?start=' + t.toFixed(3), { credentials: 'same-origin', signal: ctl.signal }).then(function (res) {
    if (!live()) return;
    if (!res.ok) { playFailed(p, playbackError(res.status)); return; }
    var offset = Number(res.headers.get('X-Start')) || 0;
    var reader = res.body.getReader();
    return idle(sb).then(function () {
      if (!live()) return reader.cancel();
      // The new stream starts with its own header and its times at 0 (`-ss`):
      // the parser starts over and the times are moved to X-Start. On an
      // ended MediaSource abort() throws; setting the offset opens it again.
      if (p.ms.readyState === 'ended') sb.timestampOffset = offset;
      else { sb.abort(); sb.timestampOffset = offset; }
      var pump = function () {
        if (!live()) return reader.cancel();
        // Far enough ahead: the next read waits for the play position.
        if (ahead(v) > PLAY_AHEAD_S) { p.resume = pump; return; }
        return reader.read().then(function (r) {
          if (!live()) return reader.cancel();
          if (r.done) return ended();
          return append(p, r.value).then(function () { p.cutoffs = 0; return pump(); });
        });
      };
      // The end of the video: the element ends there (`ended`, which a Live
      // Photo's motion waits for).
      var ended = function () {
        return idle(sb).then(function () { if (live() && p.ms.readyState === 'open') p.ms.endOfStream(); });
      };
      return pump();
    });
  }).catch(function (e) {
    if (e && e.name === 'AbortError') return;
    // The SourceBuffer refused what came (full though emptied, or broken data).
    if (typeof DOMException !== 'undefined' && e instanceof DOMException) { if (live()) playFailed(p, tr('lb.video_unplayable')); return; }
    cutOff();
  });
}

// appendBuffer, waiting for the SourceBuffer; when the browser's own room is
// full, what is far from the play position goes first.
function append(p, chunk) {
  var sb = p.sb, v = p.v, tries = 0;
  var once = function () {
    return idle(sb).then(function () {
      try {
        sb.appendBuffer(chunk);
      } catch (e) {
        if (e.name !== 'QuotaExceededError' || ++tries > 3) throw e;
        var t = v.currentTime;
        return idle(sb).then(function () {
          if (t > 10) sb.remove(0, t - 10);
          return idle(sb);
        }).then(function () {
          sb.remove(t + PLAY_AHEAD_S + 30, Infinity);
          return idle(sb);
        }).then(once);
      }
      return idle(sb);
    });
  };
  return once();
}

function idle(sb) {
  return sb.updating ? new Promise(function (go) { sb.addEventListener('updateend', go, { once: true }); }) : Promise.resolve();
}

function bufferedAt(v, t) {
  var b = v.buffered;
  for (var i = 0; i < b.length; i++) if (t >= b.start(i) - 0.1 && t < b.end(i) - 0.3) return true;
  return false;
}

// Seconds buffered from the play position on.
function ahead(v) {
  var b = v.buffered, t = v.currentTime;
  for (var i = 0; i < b.length; i++) if (t >= b.start(i) - 0.1 && t <= b.end(i)) return b.end(i) - t;
  return 0;
}

// Where the buffered range that holds `t` ends (`t` itself if none does).
function bufferedEnd(v, t) {
  var b = v.buffered;
  for (var i = 0; i < b.length; i++) if (t >= b.start(i) - 0.1 && t <= b.end(i)) return b.end(i);
  return t;
}

// The info panel's "Play converted": a frame with the play sign and an arrow
// round its right side (our own drawing).
var CONVERT_ICON = lineIcon('<rect x="2.5" y="6" width="13" height="12" rx="2.5"/><path d="M7.5 9.6v4.8l3.8-2.4z"/><path d="M18.5 7.5a7 7 0 0 1 0 9"/><path d="M21 14.6l-2.5 1.9-1.2-2.9"/>');

// Shown for a movie and a Live Photo when the server can convert (`available`).
function playConvertedButton(actions, i) {
  var d = state.data;
  if (!playback.available || !d || (d.kinds[i] !== 'v' && !state.live[d.ids[i]])) return;
  var b = el('button', 'btn quiet with-icon play-converted');
  b.innerHTML = CONVERT_ICON;
  b.appendChild(el('span', '', tr('lb.play_converted')));
  // The name first (the label may be cut), what it does on the next line.
  setTip(b, tr('lb.play_converted') + '\n' + tr('lb.play_converted_hint'));
  b.onclick = playConvertedNow;
  actions.appendChild(b);
}
