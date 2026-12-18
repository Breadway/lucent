import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { defineFilm, frameGraph, rng, sourceTime } from "../sdk/index.js";
import {
  resolution,
  frameTime,
  cacheKey,
  bundlePath,
  sceneBackends,
  project,
} from "../src/project.mjs";
import { lease } from "../src/process.mjs";
import { colorFilter } from "../src/media.mjs";
test("rational timeline timestamps and deterministic out-of-order seeks", () => {
  assert.equal(frameTime(30000, "30000/1001"), 1001);
  const film = defineFilm({
    scenes: [
      {
        id: "a",
        duration: 4,
        frame(t, { random }) {
          return { type: "rect", x: t, color: String(random()) };
        },
      },
    ],
  });
  const first = frameGraph(film, 1);
  frameGraph(film, 3);
  assert.deepEqual(frameGraph(film, 1), first);
  assert.throws(() =>
    defineFilm({
      scenes: [
        { id: "a", duration: 1 },
        { id: "a", duration: 1 },
      ],
    }),
  );
  assert.equal(sourceTime(5, { trim: 2, rate: 2, duration: 3, loop: true }), 3);
});
test("frame grain uses output frame index and validates bounded parameters", () => {
  const film = defineFilm({ grain: { seed: 7, width: 4, height: 2 }, scenes: [{ id: "g", duration: 2, frame: () => ({ type: "rect" }) }] });
  const a = frameGraph(film, 1 / 30, 30), b = frameGraph(film, 0.5, 30);
  assert.equal(a.grain.frame, 1);
  assert.equal(b.grain.frame, 15);
  assert.deepEqual(frameGraph(film, 1 / 30, 30), a);
  assert.ok(film.scenes[0].requires.includes("frame-grain"));
  assert.throws(() => defineFilm({ grain: { seed: 1, width: 5000 }, scenes: [{ id: "g", duration: 1, frame() {} }] }), /grain/);
  assert.throws(() => defineFilm({ grain: { seed: 1, opacity: 0 / 0 }, scenes: [{ id: "g", duration: 1, frame() {} }] }), /grain/);
});
test("frameGraph carries the supplied output frame index to grain and scene context", () => {
  const seen = [];
  const film = defineFilm({
    grain: { seed: 7, width: 4, height: 2 },
    scenes: [
      {
        id: "g",
        duration: 4,
        frame: (t, ctx) => {
          seen.push(ctx.frame);
          return { type: "rect" };
        },
      },
    ],
  });
  // The supplied index wins over timestamp derivation even when the two
  // disagree (here derivation at 30000/1001 would give 29, not 1001): renderers
  // pass the export loop's frame counter, which is authoritative.
  const graph = frameGraph(film, 1, 30000 / 1001, 1001);
  assert.equal(graph.grain.frame, 1001);
  assert.deepEqual(seen, [1001]);
  // Without a supplied index the timestamp derivation is unchanged.
  seen.length = 0;
  assert.equal(frameGraph(film, 0.5, 30).grain.frame, 15);
  assert.deepEqual(seen, [15]);
  assert.throws(() => frameGraph(film, 0, 30, -1), /frame index/);
  assert.throws(() => frameGraph(film, 0, 30, 1.5), /frame index/);
});
test("frame bloom validates bounded parameters, fills defaults and requires frame-bloom", () => {
  const film = defineFilm({
    bloom: {},
    scenes: [{ id: "b", duration: 1, frame: () => ({ type: "rect" }) }],
  });
  assert.deepEqual(frameGraph(film, 0, 30).bloom, { threshold: 0.75, strength: 0.6, radius: 16 });
  assert.ok(film.scenes[0].requires.includes("frame-bloom"));
  const bad = (bloom) => () =>
    defineFilm({ bloom, scenes: [{ id: "b", duration: 1, frame() {} }] });
  assert.throws(bad({ threshold: 2 }), /bloom/);
  assert.throws(bad({ strength: -1 }), /bloom/);
  assert.throws(bad({ strength: 5 }), /bloom/);
  assert.throws(bad({ radius: 65 }), /bloom/);
  assert.throws(bad({ radius: "16" }), /bloom/);
  assert.throws(bad({ unknown: 1 }), /bloom/);
  assert.throws(bad(null), /bloom/);
});
test("frame post validates bounded parameters, fills defaults and requires frame-post", () => {
  const film = defineFilm({
    post: { vignette: {}, chromaticAberration: {} },
    scenes: [{ id: "p", duration: 1, frame: () => ({ type: "rect" }) }],
  });
  const graph = frameGraph(film, 0, 30);
  assert.deepEqual(graph.post, {
    vignette: { strength: 0.4, start: 0.55, color: "#000000" },
    chromaticAberration: { amount: 4 },
  });
  assert.ok(film.scenes[0].requires.includes("frame-post"));
  const bad = (post) => () =>
    defineFilm({ post, scenes: [{ id: "p", duration: 1, frame() {} }] });
  assert.throws(bad({ vignette: { strength: 2 } }), /post/);
  assert.throws(bad({ vignette: { start: 1 } }), /post/);
  assert.throws(bad({ vignette: { color: "red" } }), /post/);
  assert.throws(bad({ chromaticAberration: { amount: 65 } }), /post/);
  assert.throws(bad({ chromaticAberration: { amount: 0 / 0 } }), /post/);
  assert.throws(bad({ bloom: {} }), /post/);
  assert.throws(bad(null), /post/);
});
test("SDR encode filter preserves transfer values per the LUCENT-4 decision", () => {
  for (const codec of ["h264", "h265", "av1"]) {
    for (const encoder of ["software", "vaapi"]) {
      const filter = colorFilter(codec, encoder);
      assert.ok(filter.includes("transferin=709"), filter);
      assert.ok(filter.includes(":transfer=709:"), filter);
      assert.ok(!filter.includes("transferin=iec61966-2-1"), filter);
      assert.ok(filter.includes("primariesin=709"), filter);
      assert.ok(filter.includes("matrixin=gbr:rangein=full"), filter);
      assert.ok(filter.includes("primaries=709"), filter);
      assert.ok(filter.includes("matrix=709:range=limited"), filter);
    }
  }
  assert.ok(colorFilter("h264", "software").endsWith(",format=yuv420p"));
  assert.ok(colorFilter("av1", "software").includes("format=yuv420p10le"));
  assert.ok(colorFilter("h264", "vaapi").endsWith("format=nv12,hwupload"));
  assert.ok(colorFilter("h265", "vaapi").endsWith("format=p010le,hwupload"));
});
test("cache version/settings and explicit backend diagnostics", () => {
  assert.notEqual(
    cacheKey({}, { backend: "browser", width: 1920 }, "dep"),
    cacheKey({}, { backend: "native", width: 1920 }, "dep"),
  );
  assert.notEqual(
    cacheKey({}, { backend: "browser", width: 1920 }, "dep"),
    cacheKey({}, { backend: "browser", width: 3840 }, "dep"),
  );
  const caps = {
    browser: { available: true, features: ["dom"] },
    native: { available: true, features: ["paths"] },
  };
  assert.equal(
    sceneBackends({ renderer: "browser-only" }, caps).native.available,
    false,
  );
  assert.match(
    sceneBackends({ renderer: "portable", requires: ["text"] }, caps).native
      .reasons[0],
    /text/,
  );
});
test("dimensions, unsupported schemas, and shared resource leases fail early", () => {
  assert.deepEqual(resolution("1200p"), [1920, 1200]);
  assert.throws(() => resolution("1921x1080"));
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "film-core-"));
  try {
    const release = lease(root, "gpu", 1);
    assert.throws(() => lease(root, "gpu", 1), /in use/);
    release();
    lease(root, "gpu", 1)();
    fs.writeFileSync(
      path.join(root, "film.json"),
      JSON.stringify({ schemaVersion: 2 }),
    );
    assert.throws(() => project(path.join(root, "film.json")), /schemaVersion/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
test("native and browser bundles are keyed by manifest", async () => {
  const { bundle } = await import("../src/build.mjs");
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "film-bundle-"));
  try {
    const films = {};
    for (const name of ["alpha", "beta"]) {
      fs.writeFileSync(
        path.join(root, `${name}.js`),
        `export default { marker: ${JSON.stringify(`${name}-marker`)}, scenes: [] };\n`,
      );
      films[name] = {
        root,
        entry: `${name}.js`,
        manifestFile: path.join(root, `${name}.film.json`),
      };
    }
    const outA = await bundle(films.alpha, { native: true });
    const outB = await bundle(films.beta, { native: true });
    assert.notEqual(outA, outB);
    assert.match(path.basename(outA), /^native-alpha-[0-9a-f]{8}\.js$/);
    assert.match(path.basename(outB), /^native-beta-[0-9a-f]{8}\.js$/);
    assert.equal(bundlePath(films.alpha, { native: true }), outA);
    assert.equal(bundlePath(films.beta, { native: true }), outB);
    const browserA = bundlePath(films.alpha);
    assert.match(path.basename(browserA), /^browser-alpha-[0-9a-f]{8}\.js$/);
    assert.notEqual(browserA, outA);
    const contentsA = fs.readFileSync(outA, "utf8");
    const contentsB = fs.readFileSync(outB, "utf8");
    assert.match(contentsA, /alpha-marker/);
    assert.match(contentsB, /beta-marker/);
    assert.doesNotMatch(contentsA, /beta-marker/);
    assert.doesNotMatch(contentsB, /alpha-marker/);
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
});
test("extension versions reject incompatible providers", async () => {
  const { extensionRegistry } = await import("../sdk/index.js");
  const registry = extensionRegistry();
  assert.throws(
    () => registry.register("tts", "old", { apiVersion: "0.0.1" }),
    /Incompatible/,
  );
  registry.register("tts", "local", {
    apiVersion: "0.1.0",
    capabilities: ["offline"],
  });
  assert.deepEqual(registry.capabilities()[0].capabilities, ["offline"]);
});
