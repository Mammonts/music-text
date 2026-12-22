// Run: node test.mjs
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";

const written = [];
let click;
const settings = {};
const track = { source: "local", id: "1", name: "Обійми", artists: [{ name: "Океан Ельзи" }], duration: 224000 };
let state;
const play = (position, more = {}) => (state = { track, playing: true, position, at: Date.now(), ...more });
play(0);
const files = {};
globalThis.host = {
  crypto: { md5: (t) => createHash("md5").update(t).digest("hex") },
  files: { readText: async (n) => files[n] ?? null, write: async (n, d) => void (files[n] = d) },
  setting: (key) => settings[key] ?? "",
  player: {
    current: async () => ({ ...state, position: state.position + Date.now() - state.at }),
    lyrics: async () => ({ track, loading: false, lyrics: null }),
  },
  spawn: async () => ({ readLine: () => new Promise((r) => (click = () => r("toggle\n"))), write: async (t) => written.push(t), wait: () => new Promise(() => {}) }),
};
let asked, translations = 0, searched = [], results;
globalThis.fetch = async (url, options) => {
  if (url.includes("translate")) {
    translations++;
    const q = new URLSearchParams(options.body).get("q").split("\n");
    return { ok: true, json: async () => [q.map((t, i) => [`uk:${t}${i < q.length - 1 ? "\n" : ""}`])] };
  }
  asked = new URL(url);
  searched.push(asked.searchParams.get("track_name"));
  if (results) return { ok: true, json: async () => results(asked.searchParams) };
  return { ok: true, json: async () => [
    { duration: 247, syncedLyrics: "[00:01.00]інша версія" },
    { duration: 224, syncedLyrics: "[00:01.00]Перший рядок\n[00:02.50]Second line\n[00:04.00]" },
  ] };
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const src = readFileSync(new URL("./plugin/index.js", import.meta.url), "utf8");
const p = await import("data:text/javascript," + encodeURIComponent(src));

assert.deepEqual(p.parseLrc("[ar:X]\n[00:10.50][01:00.00] La <00:11.00>la\r\n[00:05]"), [
  { start: 5000, text: "" }, { start: 10500, text: "La la" }, { start: 60000, text: "La la" }]);
const yaml = `metadata:\n  title: x\nlines:\n- text: it's  ок\n  start_ms: 1000\n  end_ms: 2000\n  words:\n  - text: 'it''s '\n    start_ms: 1000\n  - text: ок\n    start_ms: 1500\nplain: |-\n  text`;
const [timed] = p.parseWordSync(yaml);
assert.deepEqual(timed, { text: "it's  ок", start: 1000, end: 2000, words: [{ text: "it's ", start: 1000 }, { text: "ок", start: 1500 }] });
assert.deepEqual(p.timeline(timed), [[0, 0], [400, 4], [500, 5], [900, 7]]);
assert.deepEqual(p.timeline({ start: 1000, text: "мама спить" }, 1900), [[0, 0], [300, 2], [600, 4], [600, 5], [900, 10]]);
assert.equal(p.pickMatch([{ duration: 200, syncedLyrics: "a" }, { duration: 201, syncedLyrics: "b", hasWordSync: true, lyricsfile: "y" }], 200000).syncedLyrics, "b");
assert.equal(p.pickMatch([{ duration: 300, syncedLyrics: "x" }, { duration: 200, syncedLyrics: null }], 200000), undefined);

assert.deepEqual(p.foreignTexts([{ text: "Мама" }, { text: "Hello" }, { text: "Hello" }, { text: "♪" }]), ["Hello"]);
assert.deepEqual(p.foreignTexts([{ text: "Мы" }, { text: "дом" }]), ["Мы", "дом"]);

const last = () => written.at(-1).slice(0, -1).split("\t").toSpliced(1, 2);
await sleep(300);
assert.equal(asked.searchParams.get("artist_name"), "Океан Ельзи");
assert.deepEqual(last(), ["17", "0", "", "♪", ""]);
play(1200); await sleep(300);
assert.equal(last()[3], "Перший рядок");
play(2600); await sleep(600);
assert.equal(last()[3], "Second line");
assert.equal(written.length, 3, "no resends while the position is steady");
settings.translate = "true"; await sleep(700);
assert.equal(last()[4], "uk:Second line");
play(2600); settings.translate = "only"; await sleep(300);
assert.deepEqual(last().slice(3), ["uk:Second line", ""]);
assert.match(last()[2], / \d+,14$/, "karaoke covers the whole translation");
play(1200); await sleep(300);
assert.deepEqual(last().slice(3), ["Перший рядок", ""]);
settings.translate = "true";
assert.equal(translations, 1);
play(4100); await sleep(300);
assert.equal(last()[3], "♪");
play(2600, { playing: false }); await sleep(300);
assert.deepEqual(last(), [""]);
const other = { ...track, id: "2" };
play(2600, { track: other }); await sleep(300);
assert.equal(last()[3], "♪");
await p.lyricsChanged({ track: other, loading: false, lyrics: { lines: [{ start: 0, text: "own" }, { start: 2000, text: "own 2" }] } });
// Two ticks: one asks for the translation, the next one shows it.
settings.size = "24"; settings.width = "400"; await sleep(700);
assert.equal(written.at(-1).split("\t")[1], "400");
settings.place = "screen"; await sleep(300);
assert.deepEqual(written.at(-1).split("\t").slice(0, 3), ["150", "400", "1"]);
const onScreen = () => written.at(-1).split("\t")[2];
click(); await sleep(300); assert.equal(onScreen(), "0", "Esc leaves the full screen");
click(); await sleep(300); assert.equal(onScreen(), "1", "a click opens it again");
click(); await sleep(300); assert.equal(onScreen(), "0");
delete settings.place; await sleep(300); assert.equal(onScreen(), "0", "a changed setting wins");
assert.deepEqual([last()[0], ...last().slice(3)], ["24", "own 2", "uk:own 2"]);

const name = (n, a = "A") => p.searches({ name: n, artists: [{ name: a }] }).at(-1);
assert.deepEqual(name("Song (Remastered 2011) [Bonus]"), ["Song", "A"]);
assert.deepEqual(name("Song feat. B", "A feat. B"), ["Song", "A"]);
assert.deepEqual(name("Song - 2009 Remaster", "A, C"), ["Song", "A"]);
assert.deepEqual(name("(Intro)"), ["(Intro)", "A"]);
assert.deepEqual(p.searches({ name: "Intro" }), []);
assert.equal(p.searches({ name: "Anti-Hero", artists: [{ name: "A" }] }).length, 1);

// Cached song: no network at all, translation included.
searched = []; const before = translations;
play(2600); await p.lyricsChanged({ track, loading: false, lyrics: null }); await sleep(500);
assert.deepEqual(last().slice(3), ["Second line", "uk:Second line"]);
assert.deepEqual([searched.length, translations], [0, before]);

// Second attempt with the plain title. Own lyrics give way to word timings.
const dirty = { ...track, id: "3", name: "Song (Remastered)" };
results = (q) => q.get("track_name") !== "Song" ? [] : [{ duration: 224, hasWordSync: true, syncedLyrics: "x", lyricsfile: yaml }];
play(1100, { track: dirty });
await p.lyricsChanged({ track: dirty, loading: false, lyrics: { lines: [{ start: 1000, text: "own" }] } }); await sleep(500);
assert.deepEqual(searched, ["Song (Remastered)", "Song"]);
assert.equal(last()[3], "it's ок");

// Own lyrics stay when only line timings exist online. A miss is remembered, a broken file is not fatal.
const plainTrack = { ...track, id: "4", name: "Other" };
results = () => [{ duration: 224, syncedLyrics: "[00:01.00]online" }];
play(1100, { track: plainTrack });
await p.lyricsChanged({ track: plainTrack, loading: false, lyrics: { lines: [{ start: 1000, text: "own" }] } }); await sleep(500);
assert.equal(last()[3], "own");
const missing = { ...track, id: "5", name: "Missing" };
results = () => []; searched = [];
for (let i = 0; i < 2; i++) await p.lyricsChanged({ track: missing, loading: false, lyrics: null });
assert.equal(searched.length, 1);
for (const f in files) files[f] = "{broken";
await p.lyricsChanged({ track: missing, loading: false, lyrics: null });
assert.equal(searched.length, 2);

// Cache miss without `at` retries instead of sticking forever.
for (const f in files) files[f] = JSON.stringify({ lines: [] });
await p.lyricsChanged({ track: missing, loading: false, lyrics: null });
assert.equal(searched.length, 3);

// Empty `words: []` must not overwrite the player's own lyrics.
const emptyWords = { ...track, id: "6", name: "EmptyWords" };
results = () => [{ duration: 224, hasWordSync: true, syncedLyrics: "[00:01.00]online", lyricsfile: "lines:\n- text: online\n  start_ms: 1000\n" }];
play(1100, { track: emptyWords });
await p.lyricsChanged({ track: emptyWords, loading: false, lyrics: { lines: [{ start: 1000, text: "own" }] } }); await sleep(500);
assert.equal(last()[3], "own");

// Broken double-quoted YAML falls back to syncedLyrics.
const badYaml = { ...track, id: "7", name: "BadYaml" };
results = () => [{ duration: 224, hasWordSync: true, syncedLyrics: "[00:01.00]fallback", lyricsfile: 'lines:\n- text: "bad\\x"\n  start_ms: 1000\n' }];
play(1100, { track: badYaml });
await p.lyricsChanged({ track: badYaml, loading: false, lyrics: null }); await sleep(500);
assert.equal(last()[3], "fallback");

// ArchiveTune style: sends context lines, solo timing, and switches back cleanly to Simple.
const localTrack = { ...track, id: "D:\\80_Media\\84_Music\\Album\\01. Song.mp3" };
results = () => [{ duration: 224, syncedLyrics: "[00:01.00]Line one\n[00:03.00]Line two\n[00:05.00]Line three" }];
settings.style = "archivetune"; settings.place = "screen"; settings.translate = "true";
play(3200, { track: localTrack });
await p.lyricsChanged({ track: localTrack, loading: false, lyrics: null }); await sleep(700);
const atCols = written.at(-1).slice(0, -1).split("\t");
assert.equal(atCols.length, 8);
const [atMeta, ...atCtx] = atCols[7].split("\x1e");
assert.ok(atMeta.startsWith("at\x1f0\x1f"));
assert.deepEqual(atCtx.map((r) => r.split("\x1f").slice(0, 2)), [
  ["-1", "Line one"],
  ["0", "Line two"],
  ["1", "Line three"],
]);
assert.equal(atCtx[1].split("\x1f")[2], "uk:Line two");
play(200, { track: localTrack }); await sleep(300);
const soloCols = written.at(-1).slice(0, -1).split("\t");
assert.equal(soloCols[7].split("\x1e")[0].split("\x1f")[1], "1000", "intro solo duration until first line");
assert.equal(soloCols[7].split("\x1e")[1], "0\x1f\x1f", "solo marker at rel=0");
assert.equal(soloCols[7].split("\x1e")[2].split("\x1f")[1], "Line one", "upcoming line shown under dots");
// An empty row starts the solo, and a seek inside the solo is sent again.
const soloTrack = { ...track, id: "8", name: "Solo" };
const soloState = () => {
  const cols = written.at(-1).slice(0, -1).split("\t");
  return { offset: +cols[3], ms: cols[7].split("\x1e")[0].split("\x1f")[1] };
};
play(4100, { track: soloTrack });
await p.lyricsChanged({ track: soloTrack, loading: false, lyrics: { lines: [{ start: 1000, text: "one" }, { start: 4000, text: "" }, { start: 20000, text: "two" }] } });
await sleep(500);
assert.equal(soloState().ms, "16000", "solo lasts from the empty row to the next line");
assert.ok(soloState().offset < 1000, "dots start empty");
const rows = written.length; await sleep(500);
assert.equal(written.length, rows, "no resends while the solo plays steadily");
play(15000, { track: soloTrack }); await sleep(300);
assert.ok(Math.abs(soloState().offset - 11000) < 500, "dots follow a seek");
delete settings.style; await sleep(300);
assert.equal(written.at(-1).slice(0, -1).split("\t").length, 7, "Simple mode has 7 columns");

console.log("ok");
process.exit(0);
