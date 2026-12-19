// A stand-in for the browser's video playing, for the lightbox's tests in
// faces-mocked.mjs (`lib.media`): the page is given to it with
// `page.addInitScript(fakeMedia, opts)` before it loads. No video is decoded
// and nothing is loaded: a <video>'s `src` is only noted (so the original's
// address shows in `__media.log`), and the test says what the browser does
// with it (`__media.meta(v, width)`: loaded with that picture width, 0 for
// sound only; `__media.fail(v)`: `error`). MediaSource and SourceBuffer are
// fakes that count `BYTES_PER_S` bytes as one second of video, so `buffered`
// follows what the page appended, from the `timestampOffset` it set. As in
// Chromium: `abort()` throws on an ended MediaSource, setting the offset or
// appending opens it again, `seeking` only comes when there is data, and the
// SourceBuffer's work ends a moment later (`updateend`). `opts.quota`: seconds
// the SourceBuffer holds before `QuotaExceededError`; `opts.counters`: the
// element has Chrome's `webkitAudioDecodedByteCount` (`__media.hear(v, n)`),
// else it has none (Safari, Firefox); `opts.noMse`: no MediaSource at all.
export function fakeMedia(opts) {
  const BPS = opts.bytesPerSecond;
  const media = window.__media = { log: [], byUrl: {}, videos: [] };
  const later = (fn) => Promise.resolve().then(fn);
  const fire = (target, type) => target.dispatchEvent(new Event(type));
  const fail = (name, msg) => { throw new DOMException(msg, name); };
  const proto = HTMLMediaElement.prototype;
  if (!opts.counters) { delete proto.webkitAudioDecodedByteCount; delete proto.webkitVideoDecodedByteCount; }

  const states = new WeakMap();
  const st = (v) => {
    let x = states.get(v);
    if (!x) { x = { src: '', t: 0, paused: true, width: 0, error: null, ms: null, ended: false, audio: 0 }; states.set(v, x); media.videos.push(v); }
    return x;
  };
  const ranges = (x) => (x.ms && x.ms.sb ? x.ms.sb.ranges : []);
  const timeRanges = (r) => ({ length: r.length, start: (i) => r[i][0], end: (i) => r[i][1] });
  const prop = (name, get, set) => Object.defineProperty(proto, name, { configurable: true, get, set });

  prop('src', function () { return st(this).src; }, function (url) {
    const x = st(this);
    if (x.ms) x.ms.v = null;
    Object.assign(x, { src: String(url), t: 0, width: 0, error: null, ended: false, ms: media.byUrl[url] || null });
    media.log.push({ op: 'src', url: String(url) });
    if (x.ms) x.ms.attach(this);
  });
  prop('currentSrc', function () { return st(this).src; });
  prop('currentTime', function () { return st(this).t; }, function (t) {
    const x = st(this), v = this;
    x.t = Number(t);
    x.ended = false;
    if (ranges(x).length) later(() => { fire(v, 'seeking'); fire(v, 'seeked'); });
  });
  prop('duration', function () { const x = st(this); return x.ms ? x.ms.duration : NaN; });
  prop('buffered', function () { return timeRanges(ranges(st(this))); });
  // On the <video>'s own prototype, as in the browser.
  Object.defineProperty(HTMLVideoElement.prototype, 'videoWidth', { configurable: true, get() { return st(this).width; } });
  prop('readyState', function () { const x = st(this); return ranges(x).length ? 4 : x.width ? 1 : 0; });
  prop('paused', function () { return st(this).paused; });
  prop('ended', function () { return st(this).ended; });
  prop('error', function () { return st(this).error; });
  if (opts.counters) prop('webkitAudioDecodedByteCount', function () { return st(this).audio; });
  proto.play = function () { const x = st(this), v = this; x.paused = false; media.log.push({ op: 'play' }); later(() => fire(v, 'play')); return Promise.resolve(); };
  proto.pause = function () { st(this).paused = true; media.log.push({ op: 'pause' }); };
  proto.load = function () { st(this).paused = true; };

  // What the test makes the browser do.
  media.meta = (v, width) => { st(v).width = width; fire(v, 'loadedmetadata'); };
  media.fail = (v) => { st(v).error = { code: 4 }; fire(v, 'error'); };
  media.hear = (v, bytes) => { st(v).audio = bytes; };
  // The play position reaches `t`; at the end of an ended MediaSource the element ends.
  media.playTo = (v, t) => {
    const x = st(v), r = ranges(x);
    x.t = t;
    fire(v, 'timeupdate');
    if (x.ms && x.ms.readyState === 'ended' && r.length && t >= r[r.length - 1][1] - 0.01) { x.ended = true; x.paused = true; fire(v, 'ended'); }
  };
  media.state = (v) => { const x = st(v); return { src: x.src, t: x.t, paused: x.paused, ranges: ranges(x).map((r) => [...r]), ms: x.ms && x.ms.readyState, mime: x.ms && x.ms.sb && x.ms.sb.mime }; };

  class FakeSourceBuffer extends EventTarget {
    constructor(ms, mime) { super(); this.ms = ms; this.mime = mime; this.mode = 'segments'; this.updating = false; this.ranges = []; this.offset = 0; this.pos = 0; }
    reopen() { if (this.ms.readyState === 'ended') { this.ms.readyState = 'open'; fire(this.ms, 'sourceopen'); } }
    busy() {
      this.updating = true;
      later(() => { this.updating = false; fire(this, 'update'); fire(this, 'updateend'); });
    }
    get timestampOffset() { return this.offset; }
    set timestampOffset(t) {
      if (this.updating) fail('InvalidStateError', 'timestampOffset while updating');
      this.reopen();
      this.offset = this.pos = Number(t);
      media.log.push({ op: 'offset', t: Number(t) });
    }
    abort() {
      if (this.ms.readyState !== 'open') fail('InvalidStateError', 'abort() on a MediaSource that is not open');
      this.updating = false;
      this.pos = this.offset;
      media.log.push({ op: 'abort' });
    }
    appendBuffer(chunk) {
      if (this.updating) fail('InvalidStateError', 'appendBuffer while updating');
      this.reopen();
      const s = chunk.byteLength / BPS;
      const held = this.ranges.reduce((n, r) => n + r[1] - r[0], 0);
      if (opts.quota && held + s > opts.quota) { media.log.push({ op: 'quota' }); fail('QuotaExceededError', 'the SourceBuffer is full'); }
      this.add(this.pos, this.pos + s);
      this.pos += s;
      media.log.push({ op: 'append', bytes: chunk.byteLength });
      this.busy();
    }
    remove(a, b) {
      if (this.updating) fail('InvalidStateError', 'remove while updating');
      this.ranges = this.ranges.flatMap(([x, y]) => [[x, Math.min(y, a)], [Math.max(x, b), y]]).filter(([x, y]) => y - x > 1e-6);
      media.log.push({ op: 'remove', a, b });
      this.busy();
    }
    add(a, b) {
      const all = [...this.ranges, [a, b]].sort((p, q) => p[0] - q[0]), out = [];
      for (const r of all) {
        const last = out[out.length - 1];
        if (last && r[0] <= last[1] + 0.01) last[1] = Math.max(last[1], r[1]); else out.push([...r]);
      }
      this.ranges = out;
    }
  }
  class FakeMediaSource extends EventTarget {
    constructor() { super(); this.readyState = 'closed'; this.duration = NaN; this.sb = null; this.v = null; }
    static isTypeSupported() { return true; }
    attach(v) { this.v = v; this.readyState = 'open'; later(() => fire(this, 'sourceopen')); }
    addSourceBuffer(mime) { this.sb = new FakeSourceBuffer(this, mime); media.log.push({ op: 'sourcebuffer', mime }); return this.sb; }
    endOfStream() {
      if (this.readyState !== 'open' || (this.sb && this.sb.updating)) fail('InvalidStateError', 'endOfStream');
      this.readyState = 'ended';
      media.log.push({ op: 'eos' });
    }
  }
  const create = URL.createObjectURL, revoke = URL.revokeObjectURL;
  let n = 0;
  URL.createObjectURL = (o) => {
    if (!(o instanceof FakeMediaSource)) return create(o);
    const url = `blob:fake-media/${++n}`;
    media.byUrl[url] = o;
    return url;
  };
  URL.revokeObjectURL = (url) => { if (!String(url).startsWith('blob:fake-media/')) revoke(url); };
  // The converted stream comes in pieces of 64 KB, as over a network (page.route hands
  // the page the whole body at once); calling the request off ends the reading too.
  const realFetch = window.fetch;
  window.fetch = (url, init) => realFetch(url, init).then((res) => {
    if (!/\/playback\?/.test(String(url)) || !res.ok) return res;
    const whole = res.arrayBuffer(), signal = init && init.signal;
    let at = 0;
    const body = new ReadableStream({
      start(c) { if (signal) signal.addEventListener('abort', () => { try { c.error(new DOMException('aborted', 'AbortError')); } catch (e) {} }); },
      pull(c) {
        return whole.then((b) => {
          if (signal && signal.aborted) return;
          if (at >= b.byteLength) { c.close(); return; }
          c.enqueue(new Uint8Array(b.slice(at, at + 65536)));
          at += 65536;
        });
      },
    }, { highWaterMark: 0 });
    return new Response(body, { status: res.status, headers: res.headers });
  });
  if (opts.noMse) delete window.MediaSource;
  else window.MediaSource = FakeMediaSource;
}
