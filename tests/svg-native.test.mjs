import test from "node:test";
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PNG } from "pngjs";
import { project } from "../src/project.mjs";
import { openNative } from "../src/native.mjs";
import {
  Stage,
  captionLineBreaks,
  captionQuantizedWidths,
} from "../compat/astra/native/stage.js";
import {
  Element,
  cssWeight,
  installDocument,
  serialize,
} from "../compat/astra/native/dom.js";

// The shim replaces Number#toLocaleString and the font bindings are host functions, so keep
// both contained to this file's process.
const toLocaleString = Number.prototype.toLocaleString;
test.after(() => {
  Number.prototype.toLocaleString = toLocaleString;
  delete globalThis.document;
  delete globalThis.__has_glyph;
  delete globalThis.__measure_text;
});

test("weights resolve to the declared faces by the CSS matching rules", () => {
  // Inter is declared at 400..800, JetBrains Mono at 400..600.
  assert.equal(cssWeight(560), 600);
  assert.equal(cssWeight(650), 700);
  assert.equal(cssWeight(450), 500);
  assert.equal(cssWeight(300), 400);
  assert.equal(cssWeight(900), 800);
  assert.equal(cssWeight(700, true), 600);
  assert.equal(cssWeight(800, true), 600);
  assert.equal(cssWeight(500), 500);
});

test("path geometry: lengths, points and arcs", () => {
  const line = new Element("path");
  line.setAttribute("d", "M0 0 L30 40");
  assert.equal(line.getTotalLength(), 50);
  assert.deepEqual(line.getPointAtLength(25), { x: 15, y: 20 });
  const circle = new Element("path");
  circle.setAttribute("d", "M0 -10 A10 10 0 1 1 0 10 A10 10 0 1 1 0 -10");
  assert.ok(Math.abs(circle.getTotalLength() - 2 * Math.PI * 10) < 0.05);
  const closed = new Element("path");
  closed.setAttribute("d", "M0 0h10v10h-10z");
  assert.equal(closed.getTotalLength(), 40);
  // the cached geometry follows later edits to `d`
  line.setAttribute("d", "M0 0 L0 7");
  assert.equal(line.getTotalLength(), 7);
});

test("serialisation applies style, hides display:none and unwraps full-bleed layers", () => {
  const doc = installDocument();
  const layer = doc.createElementNS("", "svg");
  layer.setAttribute("viewBox", "0 0 1920 1080");
  layer.setAttribute("width", 1920);
  layer.setAttribute("height", 1080);
  const shown = doc.createElementNS("", "path");
  shown.setAttribute("d", "M0 0L1 1");
  shown.style.strokeDasharray = "4 8";
  shown.style.filter = "url(#glow)";
  const hidden = doc.createElementNS("", "rect");
  hidden.style.display = "none";
  const label = doc.createElementNS("", "text");
  label.setAttribute("class", "mono");
  label.setAttribute("font-weight", 560);
  label.textContent = "a < b";
  [shown, hidden, label].forEach((c) => layer.appendChild(c));
  const out = serialize(layer).join("");
  assert.ok(out.startsWith("<g>"), "layer becomes a plain group");
  assert.match(
    out,
    /<path d="M0 0L1 1" stroke-dasharray="4 8" filter="url\(#glow\)"\/>/,
  );
  assert.doesNotMatch(out, /<rect/);
  assert.match(out, /font-family="JetBrains Mono"/);
  assert.match(
    out,
    /font-weight="600"/,
    "mono 560 resolves to the declared 600",
  );
  assert.match(out, />a &lt; b<\/text>/);
});

test("en-US number grouping is available without Intl", () => {
  installDocument();
  assert.equal((1234567).toLocaleString("en-US"), "1,234,567");
  assert.equal((999).toLocaleString("en-US"), "999");
  assert.equal(
    (1234.5).toLocaleString("en-US", { minimumFractionDigits: 2 }),
    "1,234.50",
  );
});

test("text with glyphs the page font lacks is split into positioned runs", () => {
  const doc = installDocument();
  // 10px per character; only "Liberation Sans" has the arrow.
  globalThis.__measure_text = (text) => text.length * 10;
  globalThis.__has_glyph = (family, code) =>
    family === "Liberation Sans" || code < 0x2190;
  const t = doc.createElementNS("", "text");
  for (const [k, v] of Object.entries({
    x: 100,
    y: 50,
    "text-anchor": "middle",
    "font-size": 20,
    fill: "#fff",
  }))
    t.setAttribute(k, v);
  t.textContent = "a → b";
  const out = serialize(t).join("");
  // runs "a ", "→", " b" are 20, 10 and 20 wide: centred on x=100 they start at 75
  assert.match(out, /<text x="75" y="50" font-family="Inter">a <\/text>/);
  assert.match(
    out,
    /<text x="95" y="50" font-family="Liberation Sans">→<\/text>/,
  );
  assert.match(out, /<text x="105" y="50" font-family="Inter"> b<\/text>/);
  assert.match(
    out,
    /^<g font-size="20" fill="#fff" text-anchor="start" xml:space="preserve">/,
  );
  // fully covered text is left to the renderer as one element
  t.textContent = "plain";
  assert.match(serialize(t).join(""), /^<text /);
});

test("fallback runs are emboldened when the text is bold, primary runs are not", () => {
  const doc = installDocument();
  globalThis.__measure_text = (text) => text.length * 10;
  globalThis.__has_glyph = (family, code) =>
    family === "Liberation Sans" || code < 0x2190;
  const t = doc.createElementNS("", "text");
  for (const [k, v] of Object.entries({
    x: 100,
    y: 50,
    "font-size": 20,
    "font-weight": 700,
    fill: "#aabbcc",
  }))
    t.setAttribute(k, v);
  t.textContent = "a → b";
  const out = serialize(t).join("");
  // Primary runs carry no stroke: Inter has real weights.
  assert.match(out, /<text x="100" y="50" font-family="Inter">a <\/text>/);
  // The fallback arrow run is pinned to the shipped regular face and emboldened
  // with a same-colour stroke (20px at weight 700: 20 * 0.05 * 300/300 = 1px).
  assert.match(
    out,
    /<text x="120" y="50" font-family="Liberation Sans" font-weight="400" stroke="#aabbcc" stroke-width="1" stroke-linejoin="round">→<\/text>/,
  );
  // At regular weight there is no emboldening anywhere.
  t.setAttribute("font-weight", 400);
  assert.doesNotMatch(serialize(t).join(""), /stroke=/);
});

test("caption line breaking: exact fits stay, one unit over wraps", () => {
  assert.deepEqual(captionLineBreaks([100, 100], 10, 210), [[0, 1]]);
  assert.deepEqual(captionLineBreaks([100, 100], 10, 209), [[0], [1]]);
  assert.deepEqual(captionLineBreaks([60, 60, 60, 60], 10, 200), [
    [0, 1, 2],
    [3],
  ]);
  // A word wider than the box still gets its own line, never dropped.
  assert.deepEqual(captionLineBreaks([500, 100], 10, 210), [[0], [1]]);
  assert.deepEqual(captionLineBreaks([], 10, 210), [[]]);
});

// LUCENT-41: the four edu-native captions whose lines land within 0.5px of
// the 1310px content width under the current model. Raw widths are the
// native __measure_text values (Inter 600, 34px, letter-spacing -0.408) for
// each word in order; expected line lengths are Chrome's (replicated
// caption DOM, spans per word). Together they discriminate the model
// families: caption 279 (c15_why) only breaks this way with spaces rounded
// up, caption 264 (c13_gap) only with words rounded to nearest, and the
// unquantized float model diverges on 279. Over the full 326-caption corpus
// this model has zero divergent captions against Chrome.
test("caption wrap model matches Chrome on the four boundary captions", () => {
  const RAW_SPACE = 8.158406257629395;
  const cases = [
    {
      name: "c2_ids[2] line 2 fits with 0.20px slack",
      lengths: [14, 14, 2],
      raw: [78.686356, 51.768188, 60.019165, 124.60376, 39.317017, 60.317993, 51.768188, 99.495155, 80.479324, 74.675819, 109.204544, 200.000488, 37.384193, 82.537918, 71.580887, 99.744179, 111.246536, 79.407265, 73.158035, 136.189117, 26.759195, 39.509193, 138.895172, 33.10099, 68.319946, 51.768188, 109.529541, 164.361969, 38.071899, 100.69751],
    },
    {
      name: "c6_stack[1] next word overflows by 0.27px",
      lengths: [13, 10],
      raw: [81.283241, 106.209229, 72.161942, 31.557047, 67.646317, 41.219154, 105.960205, 217.097565, 54.863117, 96.838905, 71.995926, 128.810989, 31.557047, 96.838905, 127.731888, 81.980507, 78.653152, 59.238892, 139.286575, 81.973465, 60.441242, 206.136017, 200.574493],
    },
    {
      name: "c13_gap[0] line 1 fits with 0.14px slack",
      lengths: [17, 11, 7],
      raw: [76.677567, 51.153931, 51.768188, 59.976398, 142.872513, 75.64827, 51.768188, 64.449257, 64.326004, 40.687904, 51.768188, 68.848671, 56.067993, 82.428749, 79.706093, 100.60746, 60.384399, 33.10099, 114.507484, 156.05867, 148.573883, 65.447876, 88.239296, 134.362946, 40.687904, 118.859619, 123.000443, 157.33699, 85.832069, 107.387939, 51.768188, 148.962769, 88.481277, 62.782063, 93.608643],
    },
    {
      name: "c15_why[1] next word overflows by 0.03px only with spaces up",
      lengths: [18, 13],
      raw: [51.867798, 78.951981, 76.651405, 98.914101, 67.447098, 20.085367, 52.299438, 28.884195, 19.115437, 79.466629, 33.10099, 51.768188, 100.308632, 60.317993, 56.333618, 51.768188, 86.977577, 80.363113, 68.319946, 82.255692, 51.768188, 91.301025, 96.729736, 82.537918, 97.626221, 51.768188, 106.750038, 62.782063, 65.820145, 52.299438, 74.725624],
    },
  ];
  for (const { name, lengths, raw } of cases) {
    const { widths, space } = captionQuantizedWidths(raw, RAW_SPACE);
    const lines = captionLineBreaks(widths, space, 1310);
    assert.deepEqual(lines.map((l) => l.length), lengths, name);
  }
  // The quantisation itself: spaces up, words to nearest.
  const q = captionQuantizedWidths([10.001, 10.009], 8.158406257629395);
  assert.equal(q.space, 8.171875);
  assert.deepEqual(q.widths, [10, 10.015625]);
});

test("stage seekParts splits blurred transition scenes out of the svg filter", () => {
  installDocument();
  globalThis.__measure_text = (text) => text.length * 10;
  globalThis.__has_glyph = () => false;
  const scene = (id) => ({
    id,
    dur: 10,
    caps: [],
    build(root) {
      const el = document.createElementNS("", "text");
      el.setAttribute("x", 10);
      el.setAttribute("y", 20);
      el.textContent = id;
      root.appendChild(el);
      return {};
    },
    update() {},
  });
  const stage = new Stage([scene("one"), scene("two")]);
  // Mid-transition (t=9.6, overlap is 0.8s): background, both scenes, tail.
  const parts = stage.seekParts(9.6);
  assert.equal(parts.length, 4);
  assert.equal(parts[0].blur, 0);
  assert.ok(parts[1].blur > 1, `outgoing scene blur ${parts[1].blur}`);
  assert.ok(parts[2].blur > 1, `incoming scene blur ${parts[2].blur}`);
  assert.equal(parts[3].blur, 0);
  for (const part of parts)
    assert.doesNotMatch(part.markup, /sceneblur/, "no svg filter in parts form");
  // The single-document form keeps the pinned feGaussianBlur filter.
  assert.match(stage.seek(9.6), /<feGaussianBlur stdDeviation="[\d.]+"/);
  assert.match(stage.seek(9.6), /id="sceneblur0"/);
  // Steady frames stay a single document, identical to seek().
  const steady = stage.seekParts(5);
  assert.equal(steady.length, 1);
  assert.equal(steady[0].markup, stage.seek(5));
});

test("stage seekParts splits a steady caption into the backdrop document", () => {
  installDocument();
  globalThis.__measure_text = (text) => text.length * 10;
  globalThis.__has_glyph = () => false;
  const scene = {
    id: "one",
    dur: 10,
    caps: [[1, "hello caption"]],
    build(root) {
      const el = document.createElementNS("", "text");
      el.setAttribute("x", 10);
      el.setAttribute("y", 20);
      el.textContent = "one";
      root.appendChild(el);
      return {};
    },
    update() {},
  };
  const stage = new Stage([scene]);
  const parts = stage.seekParts(5);
  assert.equal(parts.length, 1);
  // The caption text moved to the backdrop document; the frame-so-far
  // document carries only the backdrop rect geometry.
  assert.match(parts[0].backdropMarkup, />hello<\/text>/);
  assert.match(parts[0].backdropMarkup, />caption<\/text>/);
  assert.doesNotMatch(parts[0].markup, />hello<\/text>/);
  assert.equal(parts[0].backdropBlur.sigma, 10);
  assert.equal(parts[0].backdropBlur.radius, 18);
  assert.ok(parts[0].backdropBlur.width > 0 && parts[0].backdropBlur.height > 0);
  // The single-document form keeps the caption inline, with no backdrop:
  // a standalone SVG document has nowhere to blur a backdrop from.
  assert.match(stage.seek(5), />hello<\/text>/);
  assert.doesNotMatch(stage.seek(5), /backdrop/);
  // No caption, no split: the steady document is seek() again.
  const bare = new Stage([{ ...scene, caps: [] }]);
  assert.equal(bare.seekParts(5)[0].markup, bare.seek(5));
  assert.equal(bare.seekParts(5)[0].backdropMarkup, undefined);
});

test("stage seekParts puts the compositor backdrop on the transition tail leaf", () => {
  installDocument();
  globalThis.__measure_text = (text) => text.length * 10;
  globalThis.__has_glyph = () => false;
  const scene = (id, caps) => ({
    id,
    dur: 10,
    caps,
    build(root) {
      const el = document.createElementNS("", "text");
      el.setAttribute("x", 10);
      el.setAttribute("y", 20);
      el.textContent = id;
      root.appendChild(el);
      return {};
    },
    update() {},
  });
  // Mid-transition (t=9.7 of a 0.8s overlap starting at 9.2) with the incoming
  // scene's caption already showing: background, both blurred scenes, and the
  // joined tail leaf (sweep, caption, vignette) carrying the compositor
  // backdrop rect so the renderer blurs the background and scene leaves
  // inside the box before the tail draws (LUCENT-47). The tail stays joined:
  // splitting it would change vignette blending outside the box.
  const stage = new Stage([
    scene("one", []),
    scene("two", [[0.2, "hello caption"]]),
  ]);
  const parts = stage.seekParts(9.7);
  assert.equal(parts.length, 4);
  assert.ok(parts[1].blur > 0.2 && parts[2].blur > 0.2, "both scenes blurred");
  const tail = parts[3];
  assert.match(tail.markup, /sweepg/, "tail carries the sweep");
  assert.match(tail.markup, />hello<\/text>/);
  assert.match(tail.markup, />caption<\/text>/);
  assert.match(tail.markup, /vignette/, "tail carries the vignette");
  assert.equal(tail.backdropMarkup, undefined);
  assert.equal(tail.compositorBackdropBlur.sigma, 10);
  assert.equal(tail.compositorBackdropBlur.radius, 18);
  assert.ok(
    tail.compositorBackdropBlur.width > 0 &&
      tail.compositorBackdropBlur.height > 0,
  );
  // No caption mid-transition: the joined tail leaf is unchanged.
  const bare = new Stage([scene("one", []), scene("two", [])]);
  const bareParts = bare.seekParts(9.7);
  assert.equal(bareParts.length, 4);
  assert.equal(bareParts[3].compositorBackdropBlur, undefined);
  assert.doesNotMatch(bareParts[3].markup, />hello<\/text>/);
  // Steady captioned frames keep the leaf-local form (LUCENT-42), never the
  // compositor one: single document split as before.
  const steady = stage.seekParts(15);
  assert.equal(steady.length, 1);
  assert.ok(steady[0].backdropMarkup);
  assert.equal(steady[0].compositorBackdropBlur, undefined);
});

test(
  "inspect --backend native reports a scenegraph film without a browser",
  { skip: !process.env.FILM_NATIVE, timeout: 180000 },
  () => {
    const engine = path.resolve(import.meta.dirname, "..");
    const run = spawnSync(
      "node",
      [
        "cli.mjs",
        "inspect",
        "examples/svg/svg.film.json",
        "--backend",
        "native",
        "--json",
      ],
      { cwd: engine, encoding: "utf8", timeout: 150000 },
    );
    assert.equal(run.status, 0, run.stderr);
    const info = JSON.parse(run.stdout);
    assert.equal(info.scenes[0].id, "svg");
    assert.equal(info.media.native, true, "timeline came from the native backend");
    assert.equal(
      info.capabilities.native.available,
      true,
      JSON.stringify(info.capabilities.native),
    );
  },
);

test(
  "verify-astra-native tool reports clean coverage for a scenegraph fixture",
  { skip: !process.env.FILM_NATIVE, timeout: 180000 },
  () => {
    const engine = path.resolve(import.meta.dirname, "..");
    const root = fs.mkdtempSync(path.join(os.tmpdir(), "lucent-verify-astra-"));
    try {
      fs.writeFileSync(
        path.join(root, "film.js"),
        `export default {apiVersion:"0.1.0",seed:1,background:"#000000",duration:4,scenes:[{id:"a",start:0,duration:2,renderer:"portable",requires:[],frame:()=>({type:"rect",x:2,y:2,width:10,height:6,color:"#ff0000"})},{id:"b",start:2,duration:2,renderer:"portable",requires:[],frame:()=>({type:"rect",x:20,y:10,width:8,height:8,color:"#00ff00"})}]};`,
      );
      fs.writeFileSync(
        path.join(root, "g.film.json"),
        JSON.stringify({
          schemaVersion: 1,
          apiVersion: "0.1.0",
          id: "g",
          renderer: "portable",
          adapter: "scenegraph",
          entry: "film.js",
          design: { width: 64, height: 36 },
          fonts: [],
        }),
      );
      const out = path.join(root, "report.json");
      const run = spawnSync(
        "node",
        [
          "tools/verify-astra-native.mjs",
          "--project",
          path.join(root, "g.film.json"),
          "--no-browser",
          "--size",
          "64x36",
          "--samples",
          "2",
          "--out",
          out,
        ],
        { cwd: engine, encoding: "utf8", timeout: 150000 },
      );
      assert.equal(run.status, 0, run.stderr);
      const report = JSON.parse(fs.readFileSync(out, "utf8"));
      assert.equal(report.native.scenes, 2);
      assert.equal(report.summary.sampleCount, 4);
      assert.equal(report.summary.failures, 0);
      assert.equal(report.browser, null);
      assert.ok(report.scenes.every((s) => s.frames.every((f) => f.nativeOk)));
    } finally {
      fs.rmSync(root, { recursive: true, force: true });
    }
  },
);

test(
  "native svg node: gradient, filter, text, determinism and seeded grain",
  { skip: !process.env.FILM_NATIVE, timeout: 120000 },
  async () => {
    const p = project("examples/svg/svg.film.json"),
      native = await openNative(p, { size: [640, 360] });
    try {
      const a = PNG.sync.read((await native.capture(1)).png),
        again = PNG.sync.read((await native.capture(1)).png),
        next = PNG.sync.read((await native.capture(1.04)).png);
      assert.deepEqual(a.data, again.data, "same time, same pixels");
      const at = (img, x, y) => [
        ...img.data.subarray((y * 640 + x) * 4, (y * 640 + x) * 4 + 3),
      ];
      const left = at(a, 45, 90),
        right = at(a, 235, 90);
      assert.ok(
        left[0] > 200 && left[2] < 60,
        `gradient starts red, got ${left}`,
      );
      assert.ok(
        right[2] > 200 && right[0] < 60,
        `gradient ends blue, got ${right}`,
      );
      const bg = at(a, 600, 350);
      [0x10, 0x20, 0x30].forEach((v, i) =>
        assert.ok(Math.abs(bg[i] - v) < 12, `background ${bg}`),
      );
      let white = 0;
      for (let y = 30; y < 70; y++)
        for (let x = 320; x < 400; x++)
          if (at(a, x, y).every((c) => c > 200)) white++;
      assert.ok(white > 30, `text drew ${white} bright pixels`);
      // blur softens the circle edge: the pixel just outside r=30 is neither bg nor full green
      const edge = at(a, 100 + 40 + 33, 250);
      assert.ok(edge[1] > bg[1] + 4 && edge[1] < 250, `blurred edge ${edge}`);
      // a new frame seeds new grain: background pixels move by a few levels, not more
      assert.notDeepEqual(at(a, 600, 350), at(next, 600, 350));
    } finally {
      await native.close();
    }
  },
);
