// Repeatable all-scene verification for the native Astra port (LUCENT-6).
//
// The edu-native film runs the browser film's own scene code in QuickJS against
// the DOM shim, so "ported" means: every authored scene renders natively, the
// native timeline is the browser timeline, and sampled frames track the browser
// render within a bounded mean error. This tool makes that check repeatable
// instead of a one-off comparison:
//
//   node tools/verify-astra-native.mjs [--project edu-native.film.json]
//     [--browser-project edu.film.json | --no-browser] [--size 640x360] [--samples 3]
//     [--exclude astra-stage] [--out docs/astra-native-verification.json]
//
// Native-only mode (no --browser-project) checks coverage: every authored scene
// renders at the sample times without failure. Browser mode additionally opens
// the browser film at the same size, verifies the timelines match scene for
// scene, and compares each sampled frame (mean absolute channel error and max).
//
// Exit code is nonzero when any capture fails, any timeline entry disagrees, or
// (browser mode) any scene's mean error exceeds --threshold (default 6/255:
// the historical 1080p comparison measured median 2.6, worst scene 4.2; at
// 640x360 the worst measured scene is about 4.7, so 6 catches divergence with
// headroom). Single-pixel maxima are reported but not gated: grain and text
// antialiasing legitimately produce isolated large channel diffs.
//
// Sample times sit at fixed fractions of each scene's duration. Capture renders
// the whole stage at that time, so a sample near a boundary exercises the
// neighbouring scene too; per-scene attribution is nominal there.
import fs from "node:fs";
import path from "node:path";
import { PNG } from "pngjs";
import { project, atomicJSON } from "../src/project.mjs";
import { openNative } from "../src/native.mjs";

const ENGINE = path.resolve(import.meta.dirname, "..");
// The films repo sits next to the primary checkout (../lucent-films), which is
// not where a worktree lives, so fall back to the standard Projects layout.
const FILMS_DEFAULT = [
  path.join(ENGINE, "..", "lucent-films", "astra-films"),
  path.join(process.env.HOME || "", "Projects", "Films", "lucent-films", "astra-films"),
].find((candidate) => fs.existsSync(candidate)) || path.join(ENGINE, "..", "lucent-films", "astra-films");
const args = process.argv.slice(2);
function option(name, fallback) {
  const i = args.indexOf(name);
  return i < 0 ? fallback : args[i + 1];
}
const projectFile = path.resolve(
  option("--project", path.join(FILMS_DEFAULT, "edu-native.film.json")),
);
const browserFile = args.includes("--no-browser")
  ? null
  : option("--browser-project", null)
    ? path.resolve(option("--browser-project", ""))
    : path.join(FILMS_DEFAULT, "edu.film.json");
const [width, height] = option("--size", "640x360").split("x").map(Number);
const samples = Number(option("--samples", "3"));
const threshold = Number(option("--threshold", "6"));
const exclude = new Set(
  option("--exclude", "astra-stage").split(",").filter(Boolean),
);
const outFile = path.resolve(
  option("--out", path.join(ENGINE, "docs/astra-native-verification.json")),
);
if (
  !Number.isInteger(width) || !Number.isInteger(height) ||
  width < 2 || height < 2 || !Number.isInteger(samples) || samples < 1 ||
  !Number.isFinite(threshold) || threshold < 0
)
  throw Error("Invalid --size, --samples or --threshold");

const fractions =
  samples === 1
    ? [0.5]
    : Array.from({ length: samples }, (_, i) => 0.3 + (0.4 * i) / (samples - 1));

const p = project(projectFile);
const native = await openNative(p, { size: [width, height] });
let browser = null;
const results = {
  schemaVersion: 1,
  project: p.id,
  size: [width, height],
  samplesPerScene: samples,
  threshold,
  native: { scenes: 0, totalDuration: native.timeline.total, failures: [] },
  browser: null,
  scenes: [],
};
try {
  const authored = native.timeline.scenes.filter((s) => !exclude.has(s.id));
  results.native.scenes = authored.length;

  let timelineMismatches = 0;
  if (browserFile && fs.existsSync(browserFile)) {
    const { openFilm } = await import("../src/browser.mjs");
    browser = await openFilm(project(browserFile), {
      size: [width, height],
      cpu: true,
    });
    // The excluded native-only scenes (astra-stage) have no browser counterpart
    // by construction and are not timeline mismatches.
    const nativeById = new Map(
      native.timeline.scenes
        .filter((s) => !exclude.has(s.id))
        .map((s) => [s.id, s]),
    );
    const browserById = new Map(browser.timeline.scenes.map((s) => [s.id, s]));
    for (const id of new Set([...nativeById.keys(), ...browserById.keys()])) {
      const a = nativeById.get(id),
        b = browserById.get(id);
      if (
        !a || !b ||
        Math.abs(a.start - b.start) > 0.01 ||
        Math.abs(a.dur - b.dur) > 0.01
      )
        timelineMismatches++;
    }
    results.browser = {
      scenes: browser.timeline.scenes.length,
      totalDuration: browser.timeline.total,
      timelineMismatches,
    };
  }

  for (const s of authored) {
    const frames = [];
    let maeSum = 0,
      maeCount = 0;
    for (const frac of fractions) {
      const t = s.start + s.dur * frac;
      const frame = Math.round(t * 30);
      const row = { t: +t.toFixed(3) };
      try {
        const a = PNG.sync.read((await native.capture(t, frame)).png);
        row.nativeOk = true;
        if (browser) {
          const b = PNG.sync.read((await browser.capture(t, frame)).png);
          if (a.width !== b.width || a.height !== b.height)
            throw Error(`frame size differs: native ${a.width}x${a.height} browser ${b.width}x${b.height}`);
          let mae = 0,
            max = 0,
            n = 0;
          for (let i = 0; i < a.data.length; i += 4)
            for (let c = 0; c < 3; c++) {
              const d = Math.abs(a.data[i + c] - b.data[i + c]);
              mae += d;
              n++;
              if (d > max) max = d;
            }
          row.meanAbsError = +(mae / n).toFixed(3);
          row.maxChannelError = max;
          maeSum += row.meanAbsError;
          maeCount++;
        }
      } catch (e) {
        row.nativeOk = false;
        row.error = String(e.message || e).slice(0, 300);
        results.native.failures.push({ scene: s.id, ...row });
      }
      frames.push(row);
    }
    results.scenes.push({
      id: s.id,
      start: s.start,
      duration: s.dur,
      frames,
      ...(maeCount
        ? { meanAbsError: +(maeSum / maeCount).toFixed(3) }
        : {}),
    });
  }

  const compared = results.scenes.filter((s) => s.meanAbsError !== undefined);
  const maes = compared.map((s) => s.meanAbsError).sort((a, b) => a - b);
  const worst = compared.reduce(
    (acc, s) => (acc && acc.meanAbsError >= s.meanAbsError ? acc : s),
    null,
  );
  results.summary = {
    sceneCount: authored.length,
    sampleCount: authored.length * samples,
    failures: results.native.failures.length,
    ...(browser
      ? {
          medianSceneMeanAbsError: maes.length
            ? maes[Math.floor(maes.length / 2)]
            : null,
          worstScene: worst
            ? { id: worst.id, meanAbsError: worst.meanAbsError }
            : null,
          overThreshold: compared
            .filter((s) => s.meanAbsError > threshold)
            .map((s) => s.id),
        }
      : {}),
  };
} finally {
  await native.close();
  if (browser) await browser.close();
}
atomicJSON(outFile, results);
console.log(JSON.stringify(results.summary, null, 2));
if (
  results.native.failures.length ||
  results.summary.overThreshold?.length ||
  results.browser?.timelineMismatches
)
  process.exitCode = 1;
