// Checks that every dashboard language translates the same keys, and that
// every literal t("…") key used by the dashboard and every refusal of its
// server exists in each language.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";

const web = path.join(import.meta.dirname, "..", "web");
const source = fs.readFileSync(path.join(web, "dashboard-i18n.js"), "utf8").replaceAll("\r\n", "\n");
const languages = {};
for (const match of source.matchAll(/^ {2}"([a-z]{2})": \{\n([\s\S]*?)\n {2}\}/gm))
  languages[match[1]] = JSON.parse(`{${match[2]}}`);
const names = Object.keys(languages);
assert.ok(names.length >= 9, `found ${names.length} language blocks`);

const reference = new Set(Object.keys(languages[names[0]]));
for (const name of names) {
  const keys = new Set(Object.keys(languages[name]));
  const missing = [...reference].filter((k) => !keys.has(k));
  const extra = [...keys].filter((k) => !reference.has(k));
  assert.deepEqual({ name, missing, extra }, { name, missing: [], extra: [] });
  // Translated as a common word, the name Discord turns into a dispute.
  const renamed = [...reference].filter((k) =>
    k.includes("Discord") && !/Discord|Дискорд|디스코드/.test(languages[name][k]));
  assert.deepEqual({ name, renamed }, { name, renamed: [] });
}

const script = fs.readFileSync(path.join(web, "dashboard.js"), "utf8");
const used = new Set([...script.matchAll(/\bt\("((?:[^"\\]|\\.)*)"/g)].map((m) => JSON.parse(`"${m[1]}"`)));
// Keys made only of placeholders and punctuation read the same in every language.
const wordy = (key) => /\p{L}/u.test(key.replace(/\{[^}]+\}/g, ""));
const untranslated = [...used].filter((key) => wordy(key) && !reference.has(key));
assert.deepEqual(untranslated, [], "dashboard keys without translations");

// The server answers a refusal in English, and the dashboard shows its translation.
const rust = (file) => fs.readFileSync(path.join(web, "..", "src", file), "utf8").replaceAll("\r\n", "\n");
const withoutTests = (file) => rust(file).split("\n#[cfg(test)]\n")[0];
const constants = Object.fromEntries([...rust("access.rs").matchAll(/^pub const (\w+): &str = (".*");$/gm)]
  .map(([, name, text]) => [`crate::access::${name}`, JSON.parse(text)]));
// ServerSettings::validate hands its texts to the server as `message`.
const refusals = new Set([...withoutTests("expansion.rs").matchAll(/return Err\((".*")\);/g)].map((m) => JSON.parse(m[1])));
assert.ok(refusals.size, "found the texts of ServerSettings::validate");
for (const file of ["dashboard.rs", "dashboard_expansion.rs"]) {
  for (const [, text] of withoutTests(file).matchAll(/\bWebError\(\s*StatusCode::\w+,\s*("(?:[^"\\]|\\.)*"|[\w:]+)/g)) {
    if (text === "message") continue;
    const refusal = text.startsWith('"') ? JSON.parse(text) : constants[text];
    assert.ok(refusal, `${file}: cannot read the text ${text}`);
    refusals.add(refusal);
  }
}
assert.deepEqual([...refusals].filter((key) => !reference.has(key)), [], "server refusals without translations");
console.log(`Dashboard i18n: ${names.length} languages share ${reference.size} keys; all ${used.size} literal keys and ${refusals.size} server refusals are translated.`);
