// Checks dashboard client state against a local preview server: drafts that
// clear a channel, saved settings kept apart from the draft, and sign-out.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import path from "node:path";

const { chromium } = await import(process.env.VOZEN_PLAYWRIGHT_MODULE || "playwright");
const port = Number(process.env.VOZEN_CLIENT_STATE_PORT || 4851);
const base = `http://localhost:${port}`;
const server = spawn(process.execPath, [path.join(import.meta.dirname, "preview.mjs"), `--port=${port}`], { stdio: "ignore" });

// Wait until the preview server answers instead of guessing a start-up delay.
for (let attempt = 0; ; attempt++) {
  try {
    if ((await fetch(`${base}/music/api/me`)).ok) break;
  } catch {}
  if (attempt > 100) throw new Error("preview server did not start");
  await new Promise((r) => setTimeout(r, 100));
}

async function open(page, query) {
  await page.goto(`${base}/music/1${query}`);
  await page.locator("#editor").waitFor({ state: "visible" });
}
async function saveDraft(page) {
  await page.locator("#music-save").click();
  await page.locator("#music-savebar").waitFor({ state: "hidden" });
}

const savedSettings = (page) => page.evaluate(() =>
  fetch("/music/api/guilds/1/server-settings").then((r) => r.json()).then((d) => d.settings));
// Saves on top of the stored settings, as another manager would.
const saveAsOther = (page, edit) => page.evaluate(async (edit) => {
  const url = "/music/api/guilds/1/server-settings";
  const { settings } = await fetch(url).then((r) => r.json());
  await fetch(url, {
    method: "PUT",
    headers: { "Content-Type": "application/json", "X-CSRF-Token": "local-fixture" },
    body: JSON.stringify({ ...settings, ...edit, skip: { ...settings.skip, ...edit.skip } }),
  });
}, edit);

const browser = await chromium.launch();
const errors = [];
try {
  const page = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  page.on("pageerror", (e) => errors.push(e.message));

  // A draft that clears a saved channel survives a reload.
  await open(page, "?page=settings");
  await page.locator("#field-voice_channel").selectOption("4");
  await saveDraft(page);
  await page.locator("#field-voice_channel").selectOption("");
  await page.reload();
  await page.locator("#editor").waitFor({ state: "visible" });
  assert.match(await page.locator("#notice").textContent(), /Your unsaved draft was restored\./);
  assert.equal(await page.locator("#field-voice_channel").inputValue(), "");
  await page.locator("#music-discard").click();

  // After a save, unsaved edits must not leak into the saved settings.
  await open(page, "?page=settings");
  await page.locator("#field-tips").click();
  await saveDraft(page);
  await page.locator('a[data-settings-section="community"]').click();
  await page.locator("#field-statistics").click();
  await page.locator('#music-pages button[data-page="overview"]').click();
  await page.locator(".overview-stations").waitFor({ state: "visible" });
  assert.match(await page.locator(".overview-stations").textContent(), /Enable time tracking in Community/);
  await page.locator("#music-discard").click();

  // Another manager saves first: this user's edit is kept on top of theirs.
  await open(page, "?page=settings");
  await page.locator("#field-tips").click();
  const mineTips = await page.locator("#field-tips").isChecked();
  const theirStatistics = await page.evaluate(async () => {
    const { settings } = await fetch("/music/api/guilds/1/server-settings").then((r) => r.json());
    await fetch("/music/api/guilds/1/server-settings", {
      method: "PUT",
      headers: { "Content-Type": "application/json", "X-CSRF-Token": "local-fixture" },
      body: JSON.stringify({ ...settings, statistics: !settings.statistics }),
    });
    return !settings.statistics;
  });
  await page.locator("#music-save").click();
  await page.locator("#notice", { hasText: "Someone else saved these settings" }).waitFor();
  await saveDraft(page);
  const merged = await page.evaluate(() =>
    fetch("/music/api/guilds/1/server-settings").then((r) => r.json()).then((d) => d.settings));
  assert.equal(merged.tips, mineTips, "this user's change survives the conflict");
  assert.equal(merged.statistics, theirStatistics, "the other manager's change survives too");

  // Both managers changed the same group of settings: each option and each role merges on its own.
  const conflict = page.locator("#notice", { hasText: "Someone else" });
  const none = { allow: false, channels: [] };
  await saveAsOther(page, {
    volume: 50, voice_channel: null, voice_rules: none, dj_roles: [],
    skip: { access: "moderators", mode: "instant", moderator_roles: [] },
  });
  await open(page, "?page=settings&section=access");
  await page.locator("#field-skip-mode").selectOption("majority");
  await page.locator('#field-dj_roles input[value="2"]').click();
  await saveAsOther(page, { dj_roles: ["3"], skip: { moderator_roles: ["3"] } });
  await page.locator("#music-save").click();
  await conflict.waitFor();
  await saveDraft(page);
  let both = await savedSettings(page);
  assert.equal(both.skip.mode, "majority");
  assert.deepEqual(both.skip.moderator_roles, ["3"], "the other manager's skip roles survive a new skip mode");
  assert.deepEqual([...both.dj_roles].sort(), ["2", "3"], "both new DJ roles survive");

  await saveAsOther(page, { dj_roles: ["2"] });
  await open(page, "?page=settings&section=access");
  await page.locator('#field-dj_roles input[value="3"]').click();
  await saveAsOther(page, { dj_roles: [] });
  await page.locator("#music-save").click();
  await conflict.waitFor();
  await saveDraft(page);
  assert.deepEqual((await savedSettings(page)).dj_roles, ["3"], "one role removed and another added both apply");

  // The same channel means the opposite in an allowlist, so the saved list stays.
  await open(page, "?page=settings&section=access");
  await page.locator(".settings-channel-rules summary").click();
  await page.locator('#field-voice_rules-channels input[value="4"]').click();
  await saveAsOther(page, { voice_rules: { allow: true, channels: [] } });
  await page.locator("#music-save").click();
  await page.locator("#notice", { hasText: "their version was kept: Voice channels." }).waitFor();
  await page.locator("#music-savebar").waitFor({ state: "hidden" });
  assert.deepEqual((await savedSettings(page)).voice_rules, { allow: true, channels: [] });

  // Both switched to an allowlist: the channels that each of them chose are allowed.
  await saveAsOther(page, { voice_rules: { allow: false, channels: ["4"] } });
  await open(page, "?page=settings&section=access");
  await page.locator(".settings-channel-rules summary").click();
  await page.locator("#field-voice_rules-allow").selectOption("true");
  await saveAsOther(page, { voice_rules: { allow: true, channels: ["6"] } });
  await page.locator("#music-save").click();
  await conflict.waitFor();
  await saveDraft(page);
  both = await savedSettings(page);
  assert.equal(both.voice_rules.allow, true);
  assert.deepEqual([...both.voice_rules.channels].sort(), ["4", "6"], "a channel of the old blocklist stays in the new allowlist");

  // Two values for one setting: this user's choice wins, and the notice says so.
  await saveAsOther(page, { voice_rules: none });
  await open(page, "?page=settings");
  await page.locator("#field-volume").fill("41");
  await saveAsOther(page, { volume: 42 });
  await page.locator("#music-save").click();
  await page.locator("#notice", { hasText: "replaces theirs when you save: Default and current volume." }).waitFor();
  await saveDraft(page);
  assert.equal((await savedSettings(page)).volume, 41);

  // A refused save says why beside the save button, until the next edit.
  const refusal = "The selected voice channel is blocked by your rules.";
  for (const viewport of [{ width: 1440, height: 900 }, { width: 390, height: 844 }]) {
    const refused = await browser.newPage({ viewport });
    refused.on("pageerror", (e) => errors.push(e.message));
    await refused.route("**/music/api/guilds/1/server-settings", (route) =>
      route.request().method() === "PUT"
        ? route.fulfill({ status: 400, json: { error: refusal } })
        : route.continue());
    await open(refused, "?page=settings");
    const tips = refused.locator("#field-tips");
    await tips.scrollIntoViewIfNeeded();
    await tips.click();
    await refused.locator("#music-save").click();
    const reason = refused.locator("#music-save-status", { hasText: refusal });
    await reason.waitFor({ state: "visible" });
    const box = await reason.boundingBox();
    assert.ok(
      box.x >= 0 && box.y >= 0 && box.x + box.width <= viewport.width && box.y + box.height <= viewport.height,
      `the reason is inside the ${viewport.width}px screen`,
    );
    assert.equal(await refused.locator("#notice").textContent(), refusal);
    await tips.click();
    await tips.click();
    assert.equal(await refused.locator("#music-save-status").textContent(), "You have unsaved changes");
    await refused.close();
  }

  // Saving settings from the Bot Profile page keeps the unapplied profile edits.
  await open(page, "?page=settings");
  await page.locator("#field-tips").click();
  await page.locator('#music-pages button[data-page="profile"]').click();
  await page.locator("#profile-nick:enabled").waitFor();
  await page.locator("#profile-nick").fill("Night shift");
  await saveDraft(page);
  assert.equal(await page.locator("#profile-nick").inputValue(), "Night shift");

  // Unapplied profile edits are dropped only when the person agrees.
  const profile = await browser.newPage({ viewport: { width: 1440, height: 900 } });
  profile.on("pageerror", (e) => errors.push(e.message));
  const questions = [];
  let agree = false;
  profile.on("dialog", (dialog) => {
    questions.push(dialog.message());
    return agree ? dialog.accept() : dialog.dismiss();
  });
  const nick = profile.locator("#profile-nick");
  const openPage = (name) => profile.locator(`#music-pages button[data-page="${name}"]`).click();
  const warnsOnClose = () => profile.evaluate(() => {
    const event = new Event("beforeunload", { cancelable: true });
    window.dispatchEvent(event);
    return event.defaultPrevented;
  });
  const keptAfterQuestion = async (action) => {
    await action();
    assert.deepEqual(questions.splice(0), ["Discard the profile changes you haven’t applied?"]);
    assert.equal(await nick.inputValue(), "Night shift");
    assert.equal(new URL(profile.url()).search, "?page=profile");
  };
  await open(profile, "?page=profile");
  await profile.locator("#profile-nick:enabled").waitFor();
  assert.equal(await warnsOnClose(), false);
  await nick.fill("Night shift");
  assert.equal(await warnsOnClose(), true);
  await keptAfterQuestion(() => openPage("overview"));
  await keptAfterQuestion(() => profile.locator("#server-select").selectOption("__choose_server__"));
  assert.equal(await profile.locator("#server-select").inputValue(), "1");
  await keptAfterQuestion(() => profile.locator("#product-switcher").selectOption("tts"));
  assert.equal(await profile.locator("#product-switcher").inputValue(), "music");
  await keptAfterQuestion(async () => {
    const asked = profile.waitForEvent("dialog");
    await profile.evaluate(() => {
      history.replaceState(null, "", "/music/1?page=settings");
      history.pushState(null, "", "/music/1?page=profile");
      history.back();
    });
    await asked;
    await profile.waitForURL("**/music/1?page=profile");
  });
  // The page itself and the skip link leave the form alone, so there is nothing to ask.
  await openPage("profile");
  await profile.locator(".skip-link").press("Enter");
  await profile.waitForURL("**#main");
  assert.equal(await nick.inputValue(), "Night shift");
  // An image alone counts too.
  await nick.fill("Vozen Music");
  assert.equal(await warnsOnClose(), false);
  await profile.locator("#profile-avatar").setInputFiles(path.join(import.meta.dirname, "../assets/brand/v4/vozen-music-avatar.png"));
  assert.equal(await warnsOnClose(), true);
  assert.deepEqual(questions, []);
  agree = true;
  await openPage("settings");
  await profile.locator("#field-tips").waitFor();
  assert.equal(questions.splice(0).length, 1);

  // Discard and a settings conflict refresh only the settings, not the profile form.
  await profile.locator("#field-tips").click();
  await openPage("profile");
  await profile.locator("#profile-nick:enabled").waitFor();
  await nick.fill("Night shift");
  await profile.locator("#music-discard").press("Enter");
  await profile.locator("#music-savebar").waitFor({ state: "hidden" });
  assert.equal(await nick.inputValue(), "Night shift");
  assert.equal(await profile.evaluate(() => document.activeElement.textContent), "Bot Profile");
  await openPage("settings");
  await profile.locator("#field-tips").click();
  await openPage("profile");
  await profile.locator("#profile-nick:enabled").waitFor();
  await nick.fill("Night shift");
  await saveAsOther(profile, { volume: 43 });
  await profile.locator("#music-save").click();
  await profile.locator("#notice", { hasText: "Someone else saved these settings" }).waitFor();
  assert.equal(await nick.inputValue(), "Night shift");
  // Both kinds of edits are waiting, and leaving for another product asks once.
  questions.length = 0;
  await profile.route("https://vozen.org/**", (route) => route.fulfill({ contentType: "text/html", body: "" }));
  await profile.locator("#product-switcher").selectOption("tts");
  await profile.waitForURL("https://vozen.org/dashboard.html");
  assert.deepEqual(questions, ["Discard the profile changes you haven’t applied?"]);
  await profile.close();

  // What plays in Discord changes while this page stays open.
  const play = (session) => page.evaluate((session) => fetch("/music/api/guilds/1/session", {
    method: "PUT",
    headers: { "Content-Type": "application/json", "X-CSRF-Token": "local-fixture" },
    body: JSON.stringify({ session }),
  }), session);
  const session = { station: "lofi", track: "First light", active: true, paused: false, volume: 43, sleep_until: 0 };
  const live = page.locator(".overview-session");
  await open(page, "?page=settings");
  await play(session);
  await page.locator("#timer-set").click();
  await page.locator("#notice", { hasText: "Sleep timer updated." }).waitFor();
  assert.match(await page.locator(".settings-section:visible").textContent(), /Current deadline: /, "the timer of a radio that started after the page");
  await page.locator("#field-volume").fill("30");
  await saveDraft(page);
  await page.locator('#music-pages button[data-page="overview"]').click();
  await live.getByText("30% volume", { exact: true }).waitFor();
  assert.match(await live.textContent(), /First light/);
  const stations = page.locator(".overview-stations");
  await stations.focus();
  await play({ ...session, track: "Second light", volume: 30, paused: true });
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await live.getByText("Second light", { exact: true }).waitFor();
  await live.getByText("Paused", { exact: true }).waitFor();
  assert.equal(await stations.evaluate((e) => e === document.activeElement), true, "only the live block is redrawn");
  await play(null);

  // Sign-out leaves the editor even though the server answers 204 without a body.
  await open(page, "");
  await page.locator("#logout").click();
  await page.locator("#welcome").waitFor({ state: "visible" });
  assert.equal(
    await page.locator("#notice").evaluate((n) => n.hidden || n.dataset.kind !== "error"),
    true,
    "sign-out must not show an error",
  );

  assert.deepEqual(errors, []);
  console.log("Client state: sign-out, cleared-channel drafts and saved-settings separation, settings conflicts inside one group, refused saves, profile edits and leaving them, and what plays now passed.");
} finally {
  await browser.close();
  server.kill();
}
