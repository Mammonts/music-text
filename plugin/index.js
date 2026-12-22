const TICK_MS = 200;
const MAX_DURATION_DIFF_S = 3;
const RETRY_MISS_MS = 7 * 24 * 3600 * 1000;
const RETRY_TRANSLATE_MS = 30_000;
const MAX_SYLLABLE_MS = 400;
const MAX_DRIFT_MS = 150;
const SOLO_MS = 4000;
const DEFAULT_SIZE = "17";
const SCREEN_SIZE = "150";
const NO_WORDS = "♪";

let song = { key: null, lines: [], cache: {} };
let shown = null;
let renderer = null;
let place = "";
// The user left or opened the full screen by click or Esc. Lasts until the setting changes.
let flipped = false;

const keyOf = (track) => (track ? `${track.source}:${track.id}` : null);

export function parseLrc(lrc) {
  const out = [];
  for (const row of lrc.split(/\r?\n/)) {
    const text = row.replace(/\[[^\]]*\]|<[\d:.]+>/g, "").trim();
    for (const [, min, sec] of row.matchAll(/\[(\d+):(\d+(?:\.\d+)?)\]/g)) {
      out.push({ start: Math.round((min * 60 + +sec) * 1000), text });
    }
  }
  return out.sort((a, b) => a.start - b.start);
}

// Reads the only part of the LRCLIB YAML we need: lines with word start times.
export function parseWordSync(yaml) {
  const unquote = (v) =>
    v[0] === "'" ? v.slice(1, -1).replaceAll("''", "'") : v[0] === '"' ? JSON.parse(v) : v;
  const out = [];
  let item;
  for (const row of yaml.split(/\r?\n/)) {
    const [, indent, dash, name, value] = row.match(/^( *)(- )?(text|start_ms|end_ms): (.*)$/) ?? [];
    if (!name) continue;
    if (dash) {
      item = { text: unquote(value) };
      if (!indent) out.push({ ...item, words: [] }), (item = out.at(-1));
      else out.at(-1)?.words.push(item);
    } else if (item) item[name === "start_ms" ? "start" : "end"] = +value;
  }
  return out;
}

const clean = (text) => text.replace(/\s+/g, " ").trim();
const syllables = (word) => word.match(/[^aeiouyаеєиіїоуюяыэё]*[aeiouyаеєиіїоуюяыэё]+(?:[^aeiouyаеєиіїоуюяыэё]+$)?/gi) ?? [word];

/** Karaoke points [ms from line start, character index]. The renderer moves smoothly between them. */
export function timeline(line, nextStart = Infinity) {
  const text = clean(line.text);
  let words = line.words?.length ? line.words.map((w) => ({ ...w, text: clean(w.text) })) : null;
  if (!words) {
    // Only the line start is known: share the time equally between syllables.
    const parts = text.split(" ");
    const count = parts.reduce((n, w) => n + syllables(w).length, 0);
    const end = Math.min(nextStart, line.end ?? Infinity, line.start + count * MAX_SYLLABLE_MS);
    const step = (end - line.start) / count;
    let t = line.start;
    words = parts.map((w) => ({ text: w, start: t, end: (t += syllables(w).length * step) }));
  }
  const points = [];
  let from = 0;
  words.forEach((w, i) => {
    const at = text.indexOf(w.text, from);
    if (!w.text || at < 0) return;
    const parts = syllables(w.text);
    const longest = w.start + parts.length * MAX_SYLLABLE_MS;
    const end = Math.max(w.start, w.end ?? Math.min(words[i + 1]?.start ?? line.end ?? nextStart, longest));
    from = at;
    points.push([w.start - line.start, from]);
    parts.forEach((part, n) => {
      from += part.length;
      points.push([w.start - line.start + ((end - w.start) * (n + 1)) / parts.length, from]);
    });
  });
  return points.map(([ms, index]) => [Math.round(ms), index]);
}

export function pickMatch(results, durationMs) {
  const diff = (r) => Math.abs(r.duration - durationMs / 1000);
  // Word timings are worth more than a perfect duration, but only for the same recording.
  const rank = (r) => (r.hasWordSync && r.lyricsfile && diff(r) <= 1 ? -1 : diff(r));
  return results
    .filter((r) => r.syncedLyrics && diff(r) <= MAX_DURATION_DIFF_S)
    .sort((a, b) => rank(a) - rank(b))[0];
}

/** Search attempts: the tags as they are, then without "(Remastered)", "feat. X" and extra artists. */
export function searches(track) {
  const title = track.name;
  const artist = track.artists?.[0]?.name;
  // A title alone often matches someone else's song.
  if (!title || !artist) return [];
  const plain = title
    .replace(/\s*[([][^)\]]*[)\]]/g, "")
    .replace(/\s+(feat|ft)\.? .*$/i, "")
    .replace(/\s+[-–—] .*(remaster|version|edit|mix|live|mono|stereo).*$/i, "")
    .trim();
  const main = artist.split(/\s*[,;&/]\s*|\s+(?:feat|ft)\.? /i)[0].trim();
  const all = [[title, artist], [plain || title, main || artist]];
  return all[0].join() === all[1].join() ? [all[0]] : all;
}

async function findOnline(track) {
  for (const [track_name, artist_name] of searches(track)) {
    const r = await fetch(`https://lrclib.net/api/search?${new URLSearchParams({ track_name, artist_name })}`);
    if (!r.ok) throw new Error(`LRCLIB ${r.status}`);
    const match = pickMatch(await r.json(), track.duration);
    if (!match) continue;
    let timed = [];
    if (match.hasWordSync) {
      try { timed = parseWordSync(match.lyricsfile ?? ""); } catch (e) { console.warn("bad word sync:", e); }
    }
    return timed.length ? timed : parseLrc(match.syncedLyrics);
  }
  return [];
}

// One file per song: { lines, at, uk: { original: translation } }.
// shortcut: files are never deleted (about 10 KB per song), add a limit if the folder grows too big.
const fileOf = (track) =>
  `songs/${host.crypto.md5([track.artists?.[0]?.name, track.name, Math.round(track.duration / 1000)].join("|"))}.json`;

async function readCache(file) {
  try {
    return JSON.parse((await host.files.readText(file)) ?? "{}");
  } catch (e) {
    console.warn("bad cache file:", e);
    return {};
  }
}

const save = ({ file, cache }) => host.files.write(file, JSON.stringify(cache));

export async function lyricsChanged({ track, loading, lyrics }) {
  if (loading) return;
  // Untimed lyrics have only zero starts.
  const own = lyrics?.lines ?? [];
  const mine = { key: keyOf(track), lines: own.some((l) => l.start > 0) ? own : [], cache: {} };
  song = mine;
  if (!track) return;
  try {
    mine.file = fileOf(track);
    mine.cache = await readCache(mine.file);
    if (mine.lines.some((l) => l.words?.length)) return;
    const { lines, at } = mine.cache;
    if (!lines || (!lines.length && Date.now() - (at ?? 0) > RETRY_MISS_MS)) {
      Object.assign(mine.cache, { lines: await findOnline(track), at: Date.now() });
      await save(mine);
    }
  } catch (e) {
    console.warn("lyrics lookup failed:", e);
  }
  // The track's own lyrics give way only to exact word timings.
  const found = mine.cache.lines ?? [];
  if (!mine.lines.length || found.some((l) => l.words?.length)) mine.lines = found;
}

/** Lines to translate: everything without Cyrillic, and Cyrillic too if the song is Russian. */
export function foreignTexts(list) {
  const russian = /[ыэъё]/i.test(list.map((l) => l.text).join());
  const foreign = (text) => /\p{L}/u.test(text) && (russian || !/\p{Script=Cyrillic}/u.test(text));
  return [...new Set(list.map((l) => clean(l.text)).filter(foreign))];
}

async function translate(mine) {
  const uk = (mine.cache.uk ??= {});
  const texts = foreignTexts(mine.lines).filter((t) => !Object.hasOwn(uk, t));
  if (!texts.length) return;
  // shortcut: free endpoint without a key or guarantees, switch to a paid API if Google closes it.
  const r = await fetch("https://translate.googleapis.com/translate_a/single?client=gtx&sl=auto&tl=uk&dt=t", {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({ q: texts.join("\n") }).toString(),
  });
  if (!r.ok) throw new Error(`translate ${r.status}`);
  const result = (await r.json())[0].map((part) => part[0]).join("").split("\n");
  if (result.length !== texts.length) throw new Error("translate: line count differs");
  texts.forEach((t, i) => (uk[t] = clean(result[i])));
  await save(mine);
}

async function readClicks(process) {
  for (let row; (row = await process.readLine()) != null; ) {
    if (row.trim() === "toggle") flipped = !flipped;
  }
}

async function send(row) {
  if (!renderer) {
    const started = await host.spawn("bin/music-text.exe", []);
    renderer = started;
    readClicks(started).catch((e) => console.warn("renderer output:", e));
    started.wait().finally(() => {
      if (renderer === started) renderer = null;
      shown = null;
    });
  }
  await renderer.write(row + "\n");
}

async function show(line, next, position, active) {
  if (place !== host.setting("place")) {
    place = host.setting("place");
    flipped = false;
  }
  const screen = (place === "screen") !== flipped ? "1" : "0";
  const size = screen === "1" ? SCREEN_SIZE : host.setting("size") || DEFAULT_SIZE;
  let text = clean(line?.text ?? "");
  // Word-synced lyrics have no empty rows for solos.
  if (!active || !text || position > (line.end ?? Infinity) + SOLO_MS) {
    line = null;
    text = active ? NO_WORDS : "";
  }
  const width = host.setting("width") || "0";
  const mode = host.setting("translate");
  let under = (line && mode && song.cache.uk?.[text]) || "";
  let scale = 1;
  if (mode === "only" && under) {
    // The translation fills in step with the original: half sung means half filled.
    scale = under.length / text.length;
    text = under;
    under = "";
  }
  const origin = line ? Date.now() - position : 0;
  const key = [size, width, screen, text, under].join("\t");
  // Resend after a seek inside the line.
  if (shown && shown.key === key && shown.line === line && Math.abs(shown.origin - origin) < MAX_DRIFT_MS) return;
  if (!text) {
    if (shown) await send("");
    shown = null;
    return;
  }
  const points = line ? timeline(line, next?.start).map(([ms, index]) => `${ms},${+(index * scale).toFixed(2)}`).join(" ") : "";
  await send([size, width, screen, line ? Math.round(position - line.start) : 0, points, text, under].join("\t"));
  shown = { key, line, origin };
}

async function tick() {
  let wait = TICK_MS;
  try {
    const { track, playing, position } = await host.player.current();
    const list = keyOf(track) === song.key ? song.lines : [];
    if (host.setting("translate") && list.length && song.translated !== list && Date.now() >= (song.retryAt ?? 0)) {
      const current = song;
      current.translated = list;
      translate(current).catch((e) => {
        console.warn("translation failed:", e);
        if (current.translated === list) {
          current.translated = null;
          current.retryAt = Date.now() + RETRY_TRANSLATE_MS;
        }
      });
    }
    const index = list.findLastIndex((l) => l.start <= position);
    await show(list[index], list[index + 1], position, playing && !!track);
    // Wake exactly at the next line.
    if (playing && list[index + 1]) wait = Math.max(10, Math.min(wait, list[index + 1].start - position));
  } catch (e) {
    // Spawn fails until the user allows local programs. The next tick retries.
    console.warn("cannot show lyrics:", e);
  }
  setTimeout(tick, wait);
}

setTimeout(async () => {
  tick();
  await lyricsChanged(await host.player.lyrics());
}, 0);
