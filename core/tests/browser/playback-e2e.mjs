// Converted playback against the real server and the real ffmpeg (playback.rs,
// core/web/playback.js): what the fake (faces-mocked.mjs) cannot show, that the
// page's MediaSource player and ffmpeg's fragmented MP4 agree. Chromium on
// Linux plays no HEVC, so the lightbox falls back by itself; where it plays
// the original, "Play converted" is used. usage: node playback-e2e.mjs <url>
// on a library made by make-videos.py (see run.sh, which skips this without an
// ffmpeg with libx265).
import { browser, check, until, test, finish } from './faces-common.mjs';
const [url] = process.argv.slice(2);
const ctx = await browser.newContext({ viewport: { width: 1280, height: 860 } });
await ctx.addInitScript(() => { try { localStorage.setItem('shoebox.lang', 'en'); } catch (e) {} });
// APP_JS / PLAYBACK_JS=<file>: the page runs this app.js or playback.js instead of the one built into shoebox.
for (const [name, file] of [['/app.js', process.env.APP_JS], ['/playback.js', process.env.PLAYBACK_JS]]) {
  if (file) await ctx.route((u) => new URL(u).pathname === name, (r) => r.fulfill({ path: file, contentType: 'text/javascript' }));
}

async function page(keep) {
  const p = keep(await ctx.newPage());
  const errors = [], starts = [];
  p.on('pageerror', (e) => errors.push(e.message));
  p.on('request', (r) => { const u = new URL(r.url()); if (u.pathname.endsWith('/playback')) starts.push(u.searchParams.get('start')); });
  await p.goto(url);
  await p.waitForSelector('#sizer a.cell');
  return { p, errors, starts };
}
// Opens the item of the timeline whose kind is `kind` ('v' a video, 'j' the Live Photo's still).
async function open(p, kind) {
  const i = await p.evaluate((k) => state.data.kinds.indexOf(k), kind);
  check(i >= 0, `no item of kind ${kind}`);
  await p.locator(`#sizer a.cell[data-index="${i}"]`).click();
}
const video = (p) => p.evaluate(() => {
  const v = document.querySelector('#stage video');
  return v && { src: v.currentSrc || v.src, t: v.currentTime, w: v.videoWidth, paused: v.paused, ended: v.ended, error: v.error && v.error.code, note: (document.querySelector('#stage .lb-note') || {}).textContent || null };
});
// The converted stream, by itself or with "Play converted" where the browser plays the original.
async function converted(p) {
  await until('the video to load or fall back', async () => { const v = await video(p); return v && (v.src.startsWith('blob:') || v.w > 0 || v.note); });
  let v = await video(p);
  check(!v.note, `notice: ${v.note}`);
  if (!v.src.startsWith('blob:')) {
    console.log('      (this Chromium plays the original: converted with "Play converted")');
    await p.locator('#lb-info').click();
    await p.locator('#lb-panel .play-converted').click();
  }
  await until('the converted stream', async () => { v = await video(p); return v.src.startsWith('blob:') || v.note; });
  check(!v.note, `notice: ${v.note}`);
}

await test('an HEVC video plays converted: its time goes on, and a seek past what was read asks again and plays there', async (keep) => {
  const { p, errors, starts } = await page(keep);
  await open(p, 'v');
  await converted(p);
  await until('the picture and 2 s played', async () => { const v = await video(p); return v.w > 0 && v.t > 2; });
  check(starts[0] === '0.000', `first stream from ${starts[0]}`);
  // 50 s is past what the page read ahead (30 s and a fragment).
  await p.evaluate(() => { document.querySelector('#stage video').currentTime = 50; });
  await until('a stream from 50 s', async () => starts.includes('50.000'));
  await until('played on from 50 s', async () => { const v = await video(p); return v.t > 51 && !v.paused; });
  // Back into what is buffered: no new request.
  const n = starts.length;
  await p.evaluate(() => { document.querySelector('#stage video').currentTime = 52; });
  await until('played on from 52 s', async () => (await video(p)).t > 52.5);
  check(starts.length === n, `a seek inside the buffer asked again: ${starts.slice(n)}`);
  check(!errors.length, 'error in the page: ' + errors.join('; '));
});

await test('a Live Photo\'s motion plays converted and returns to the still when it ends', async (keep) => {
  const { p, errors } = await page(keep);
  await open(p, 'j');
  await p.locator('#lb-live').click();
  await converted(p);
  await until('the motion to end and the still to come back', async () => !(await video(p)) && await p.locator('#stage img').isVisible());
  check(!errors.length, 'error in the page: ' + errors.join('; '));
});

await finish();
