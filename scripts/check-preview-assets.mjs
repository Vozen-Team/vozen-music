// Run against scripts/preview.mjs with an empty VOZEN_PREVIEW_LIBRARY_ROOT.
import assert from "node:assert/strict";
const { chromium } = await import(process.env.VOZEN_PLAYWRIGHT_MODULE || "playwright");
const base = new URL(process.env.VOZEN_PREVIEW_URL || "http://localhost:4783");
assert.ok(["localhost", "127.0.0.1"].includes(base.hostname));
const read = path => fetch(new URL(path, base));
const { stations } = await (await read("/music/api/stations")).json();
const track = stations.flatMap(s => s.tracks).find(t => t.thumbnail);
assert.ok(track);
const cover = await read(track.thumbnail);
assert.ok(cover.ok && cover.redirected);
assert.match(cover.headers.get("content-type"), /^image\/webp/);
assert.equal((await read("/music/api/recordings/" + track.id + "/audio")).status, 404);
assert.equal((await read("/music/api/me")).status, 200);
const browser = await chromium.launch();
try {
  const page = await browser.newPage({ viewport: { width: 375, height: 840 } });
  const errors = [];
  page.on("pageerror", error => errors.push(error.message));
  page.on("response", r => {
    if (r.url().startsWith(base.origin) && r.status() >= 400) errors.push(new URL(r.url()).pathname);
  });
  await page.goto(new URL("/music/1?lang=pt", base).href);
  await page.evaluate(() => document.fonts.ready);
  await page.locator("#langBtn").click();
  assert.equal(await page.evaluate(() => document.activeElement.dataset.lang), "pt");
  await page.keyboard.press("Escape");
  assert.equal(await page.evaluate(() => document.activeElement.id), "langBtn");
  await page.locator("#server-select").waitFor();
  const box = await page.locator("#server-select > button").boundingBox();
  assert.ok(box.width >= 24 && box.height >= 24);
  assert.deepEqual(errors, []);
  console.log("Preview fallback, unavailable audio, keyboard, assets and server selector passed.", box);
} finally {
  await browser.close();
}
