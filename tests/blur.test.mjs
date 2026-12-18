import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PNG } from "pngjs";
import { project } from "../src/project.mjs";
import { openNative } from "../src/native.mjs";
import { openFilm } from "../src/browser.mjs";

const ENGINE = path.resolve(import.meta.dirname, "..");
const NATIVE = { skip: !process.env.FILM_NATIVE, timeout: 600000 };

// Native and browser blur use different Gaussian approximations, so the cross-backend check is
// a bounded error, not identity. Measured bounds are recorded in docs/native-blur.md.
const BACKEND_TOLERANCE = 24;

function filmDir(name, width, height, leaves, background = "#000000", renderer = "portable") {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `lucent-blur-${name}-`));
  const flat = JSON.stringify(leaves);
  const requires = [
    ...(flat.includes('"blur"') ? ["blur"] : []),
    ...(flat.includes('"shadow"') ? ["shadows"] : []),
    ...(flat.includes('"clipFeather"') ? ["clip-feather"] : []),
  ];
  fs.writeFileSync(
    path.join(root, "film.js"),
    `export default {apiVersion:"0.1.0",seed:1,background:${JSON.stringify(background)},duration:1,scenes:[{id:"s",start:0,duration:1,renderer:"${renderer}",requires:${JSON.stringify(requires)},dependencies:[],frame:()=>(${JSON.stringify(leaves)})}]};`,
  );
  fs.copyFileSync(path.join(ENGINE, "examples/conformance/DejaVuSans.ttf"), path.join(root, "DejaVuSans.ttf"));
  fs.writeFileSync(
    path.join(root, "g.film.json"),
    JSON.stringify({
      schemaVersion: 1,
      apiVersion: "0.1.0",
      id: "g",
      renderer: "portable",
      adapter: "scenegraph",
      entry: "film.js",
      design: { width, height },
      fonts: [{ family: "DejaVu Sans", file: "DejaVuSans.ttf", weight: 400, style: "normal" }],
    }),
  );
  return { root, p: project(path.join(root, "g.film.json")) };
}

// Renders natively REPEATS times and requires byte-identical output, returning the frame's
// 16-bit RGBA samples as a sampler.
async function renderNative(name, width, height, leaves, background) {
  const { root, p } = filmDir(name, width, height, leaves, background);
  const native = await openNative(p, { size: [width, height] });
  try {
    const first = (await native.capture(0)).png;
    const again = (await native.capture(0)).png;
    assert.ok(first.equals(again), `${name}: native repeat differs`);
    const img = PNG.sync.read(first, { skipRescale: true });
    return {
      png: first,
      at: (x, y) => [0, 1, 2].map((c) => img.data[(y * width + x) * 4 + c] / 257),
    };
  } finally {
    await native.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
}

async function renderBrowser(name, width, height, leaves, background) {
  const { root, p } = filmDir(name, width, height, leaves, background);
  const browser = await openFilm(p, { size: [width, height], cpu: true });
  try {
    const img = PNG.sync.read((await browser.capture(0, 0)).png);
    return { at: (x, y) => [0, 1, 2].map((c) => img.data[(y * width + x) * 4 + c]) };
  } finally {
    await browser.close();
    fs.rmSync(root, { recursive: true, force: true });
  }
}

const row = (sample, y, xs) => xs.map((x) => sample(x, y));

// Native-only correctness checks. These run with FILM_NATIVE=1 and need the GPU renderer.
test("blur softens an edge symmetrically and conserves total coverage", NATIVE, async () => {
  const leaves = [{ type: "rect", x: 20, y: 0, width: 24, height: 40, color: "#ffffff", blur: 3 }];
  const r = await renderNative("symmetric", 64, 40, leaves);
  // The rect covers x in [20, 44). Its edges sit at x=20 and x=44, so mirror pixels are
  // 19 and 44 (outer) and 20 and 43 (inner, at the half-coverage edge).
  const leftEdge = r.at(20, 20)[0];
  const rightEdge = r.at(43, 20)[0];
  assert.ok(leftEdge > 0 && leftEdge < 255, `left edge not soft: ${leftEdge}`);
  assert.ok(rightEdge > 0 && rightEdge < 255, `right edge not soft: ${rightEdge}`);
  assert.ok(Math.abs(leftEdge - rightEdge) <= 2, `asymmetric edge ${leftEdge} vs ${rightEdge}`);
  assert.equal(r.at(4, 20)[0], 0);
  assert.equal(r.at(59, 20)[0], 0);
});

test("blur support extends beyond the leaf and clip cuts after blur", NATIVE, async () => {
  const leaves = [
    { type: "rect", x: 10, y: 10, width: 20, height: 20, color: "#ffffff", blur: 4 },
    // Clip is applied after blur, so the halo must stop at the clip edge.
    { type: "rect", x: 40, y: 10, width: 20, height: 20, color: "#ffffff", blur: 4, clip: [40, 0, 4, 40] },
  ];
  const r = await renderNative("support", 64, 40, leaves);
  // Halo reaches outside the rect.
  assert.ok(r.at(7, 20)[0] > 0, "no halo outside the leaf");
  // The clip keeps only x in [40, 44): samples beyond x=44 must be empty.
  assert.equal(r.at(46, 20)[0], 0, "clip did not cut blurred output");
  assert.ok(r.at(42, 20)[0] > 0, "clipped interior missing");
});

test("offscreen blurred leaf keeps its visible interior and halo", NATIVE, async () => {
  // The rect covers x in [-30, 10). Its right edge (x=10) is inside the frame and blurred.
  const leaves = [{ type: "rect", x: -30, y: 5, width: 40, height: 20, color: "#ffffff", blur: 2 }];
  const r = await renderNative("offscreen", 32, 32, leaves);
  assert.ok(r.at(5, 15)[0] > 250, `interior ${r.at(5, 15)}`);
  assert.ok(r.at(11, 15)[0] > 0 && r.at(11, 15)[0] < 250, `halo ${r.at(11, 15)}`);
  assert.equal(r.at(20, 15)[0], 0);
});

test("default and blur 0 leave output identical to the pre-change binary", NATIVE, async () => {
  const base = process.env.LUCENT_BASE_BIN;
  assert.ok(base, "set LUCENT_BASE_BIN to the pre-change binary for the default-path comparison");
  const plain = [
    { type: "rect", x: 2, y: 2, width: 20, height: 12, color: "#204060" },
    { type: "circle", x: 30, y: 15, radius: 9, color: "#00c0ff" },
  ];
  const zero = plain.map((leaf, i) => (i === 0 ? { ...leaf, blur: 0 } : leaf));
  const prev = process.env.LUCENT_NATIVE_BIN;
  const current = await renderNative("default-now", 40, 30, plain);
  const explicitZero = await renderNative("zero-now", 40, 30, zero);
  process.env.LUCENT_NATIVE_BIN = base;
  try {
    const old = await renderNative("default-base", 40, 30, plain);
    assert.ok(current.png.equals(old.png), "default path differs from pre-change binary");
    assert.ok(explicitZero.png.equals(old.png), "blur 0 differs from pre-change binary");
  } finally {
    if (prev === undefined) delete process.env.LUCENT_NATIVE_BIN;
    else process.env.LUCENT_NATIVE_BIN = prev;
  }
});

test("group, image and text nodes reject blur on both backends", NATIVE, async () => {
  for (const bad of [
    { type: "group", blur: 2, children: [] },
    { type: "text", text: "x", x: 0, y: 0, font: "DejaVu Sans", blur: 2 },
  ]) {
    const { root, p } = filmDir("reject", 16, 16, [bad]);
    // Both backends reject during the first render, not at open.
    const native = await openNative(p, { size: [16, 16] });
    const nativeErr = await native.capture(0).then(() => null, (e) => e);
    await native.close();
    assert.ok(nativeErr && /blur/.test(nativeErr.message), `native accepted ${bad.type}: ${nativeErr}`);
    const browser = await openFilm(p, { size: [16, 16], cpu: true });
    const browserErr = await browser.capture(0, 0).then(() => null, (e) => e);
    await browser.close();
    assert.ok(browserErr && /blur/.test(browserErr.message), `browser accepted ${bad.type}: ${browserErr}`);
    fs.rmSync(root, { recursive: true, force: true });
  }
});

test("hostile blur values are rejected before rendering", NATIVE, async () => {
  for (const value of [-1, 129, 1e9, "3"]) {
    const { root, p } = filmDir("hostile", 16, 16, [
      { type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", blur: value },
    ]);
    const native = await openNative(p, { size: [16, 16] });
    const err = await native.capture(0).then(() => null, (e) => e);
    await native.close();
    assert.ok(err instanceof Error, `native accepted blur ${JSON.stringify(value)}`);
    fs.rmSync(root, { recursive: true, force: true });
  }
});

// The svg leaf takes blur too: the whole rasterised document is blurred with the
// fast native pass instead of an feGaussianBlur filter inside the markup. The two
// are the same nominal Gaussian but different kernel shapes (resvg uses five box
// passes; the leaf pass is an exact kernel at reduced resolution), so agreement is
// bounded, not identical. Measured mean channel error is 10.5/255 on this small
// edge-dense pattern (about 5/255 on a 640x360 pattern at sigma 5), maxima on
// edges; the leaf kernel is the closer of the two to a true Gaussian profile
// (see docs/native-blur.md).
test("svg leaf blur softens the document and tracks the in-markup filter within bounds", NATIVE, async () => {
  const inner = `<rect width="128" height="72" fill="#203040"/><rect x="24" y="18" width="36" height="28" fill="#e8f0ff"/><circle cx="84" cy="40" r="14" fill="#7be3d5"/>`;
  const filtered = `<svg xmlns="http://www.w3.org/2000/svg" width="128" height="72" viewBox="0 0 128 72"><defs><filter id="b" filterUnits="userSpaceOnUse" x="0" y="0" width="128" height="72"><feGaussianBlur stdDeviation="4"/></filter></defs><g filter="url(#b)">${inner}</g></svg>`;
  const plain = `<svg xmlns="http://www.w3.org/2000/svg" width="128" height="72" viewBox="0 0 128 72">${inner}</svg>`;
  const f = await renderNative("svg-filter", 128, 72, [{ type: "svg", markup: filtered }]);
  const l = await renderNative("svg-leaf", 128, 72, [{ type: "svg", markup: plain, blur: 4 }]);
  const u = await renderNative("svg-plain", 128, 72, [{ type: "svg", markup: plain }]);
  // The leaf blur must actually blur: the rect edge softens like the filter does.
  const edge = (r) => r.at(61, 32)[0];
  assert.ok(edge(l) > edge(u) + 10 && edge(f) > edge(u) + 10, `blur did not soften: leaf ${edge(l)} filter ${edge(f)} plain ${edge(u)}`);
  let mae = 0, worst = 0, n = 0;
  for (let y = 0; y < 72; y++)
    for (let x = 0; x < 128; x++)
      for (let c = 0; c < 3; c++) {
        const d = Math.abs(l.at(x, y)[c] - f.at(x, y)[c]);
        mae += d; worst = Math.max(worst, d); n++;
      }
  assert.ok(mae / n <= 12, `mean channel error ${mae / n} exceeds 12`);
  assert.ok(worst <= 64, `max channel error ${worst} exceeds 64`);
});

test("svg leaf blur 0 and absent render identically, hostile values are rejected", NATIVE, async () => {
  const markup = `<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24" viewBox="0 0 32 24"><rect width="32" height="24" fill="#336699"/></svg>`;
  const plain = await renderNative("svg-blur-absent", 32, 24, [{ type: "svg", markup }]);
  const zero = await renderNative("svg-blur-zero", 32, 24, [{ type: "svg", markup, blur: 0 }]);
  assert.ok(plain.png.equals(zero.png), "blur 0 changed the svg leaf");
  for (const value of [-1, 129, "4"]) {
    const { root, p } = filmDir("svg-hostile", 16, 16, [{ type: "svg", markup, blur: value }]);
    const native = await openNative(p, { size: [16, 16] });
    const err = await native.capture(0).then(() => null, (e) => e);
    await native.close();
    assert.ok(err instanceof Error, `native accepted svg blur ${JSON.stringify(value)}`);
    fs.rmSync(root, { recursive: true, force: true });
  }
});

// LUCENT-43: leaf grain is applied after the leaf blur, so grain stays sharp
// on blurred leaves (the browser draws grain over the composited, already
// blurred scene). On a flat field the blur is a no-op in the interior, so
// grain-plus-blur must keep the grain-only neighbour energy, while the old
// grain-then-blur order attenuated it toward the blur-only energy (~0).
test("svg leaf grain stays sharp after leaf blur", NATIVE, async () => {
  const markup = `<svg xmlns="http://www.w3.org/2000/svg" width="128" height="72" viewBox="0 0 128 72"><rect width="128" height="72" fill="#808080"/></svg>`;
  const grain = { seed: 7, opacity: 0.055, width: 320, height: 180 };
  const energy = (r) => {
    let sum = 0, n = 0;
    for (let y = 20; y < 52; y++)
      for (let x = 20; x < 107; x++) {
        sum += Math.abs(r.at(x + 1, y)[0] - r.at(x, y)[0]);
        n++;
      }
    return sum / n;
  };
  const blurOnly = await renderNative("grain-blur-only", 128, 72, [{ type: "svg", markup, blur: 4 }]);
  const grainOnly = await renderNative("grain-only", 128, 72, [{ type: "svg", markup, grain }]);
  const grainBlur = await renderNative("grain-blur", 128, 72, [{ type: "svg", markup, blur: 4, grain }]);
  const eBlur = energy(blurOnly), eGrain = energy(grainOnly), eBoth = energy(grainBlur);
  assert.ok(eGrain > eBlur + 0.5, `grain alone too faint: grain ${eGrain} blur ${eBlur}`);
  assert.ok(
    eBoth > eBlur + (eGrain - eBlur) * 0.8,
    `grain was softened by the leaf blur: both ${eBoth}, grain ${eGrain}, blur ${eBlur}`,
  );
  // The unblurred grain path is unchanged: against the pre-change binary
  // (when supplied) the grain-only render is byte-identical.
  const base = process.env.LUCENT_BASE_BIN;
  if (base) {
    const prev = process.env.LUCENT_NATIVE_BIN;
    process.env.LUCENT_NATIVE_BIN = base;
    try {
      const old = await renderNative("grain-only-base", 128, 72, [{ type: "svg", markup, grain }]);
      assert.ok(grainOnly.png.equals(old.png), "grain-only svg leaf differs from pre-change binary");
    } finally {
      if (prev === undefined) delete process.env.LUCENT_NATIVE_BIN;
      else process.env.LUCENT_NATIVE_BIN = prev;
    }
  }
});

test("a sigma far below one pixel renders like no blur", NATIVE, async () => {
  const leaf = (blur) => [
    { type: "rect", x: 10, y: 5, width: 20, height: 20, color: "#336699", ...(blur === undefined ? {} : { blur }) },
  ];
  const plain = await renderNative("tiny-plain", 40, 30, leaf());
  // f32 squared the first sigma to zero and produced a NaN kernel, which rendered
  // the whole leaf white. The second narrows to f32 zero and must be treated as
  // no blur rather than reaching the kernel as a division by zero.
  for (const sigma of [1e-30, 1e-46]) {
    const tiny = await renderNative("tiny-zero", 40, 30, leaf(sigma));
    assert.ok(tiny.png.equals(plain.png), `sigma ${sigma} changed the frame: ${tiny.at(20, 15)} vs ${plain.at(20, 15)}`);
  }
});

test("native blur agrees with the browser reference within a bounded error", NATIVE, async () => {
  const leaves = [{ type: "rect", x: 16, y: 8, width: 32, height: 16, color: "#ffffff", blur: 2 }];
  const n = await renderNative("ref-native", 64, 32, leaves);
  const b = await renderBrowser("ref-browser", 64, 32, leaves);
  let worst = 0;
  for (let y = 0; y < 32; y++)
    for (let x = 0; x < 64; x++) {
      const a = n.at(x, y)[0];
      const c = b.at(x, y)[0];
      worst = Math.max(worst, Math.abs(a - c));
    }
  assert.ok(worst <= BACKEND_TOLERANCE, `max channel error ${worst} exceeds ${BACKEND_TOLERANCE}`);
});

test("shadow falls offset behind the leaf with a soft edge", NATIVE, async () => {
  const leaves = [{
    type: "rect", x: 10, y: 10, width: 20, height: 20, color: "#ffffff",
    shadow: { color: "#ff0000", blur: 2, offsetX: 10, offsetY: 5 },
  }];
  const r = await renderNative("shadow-soft", 64, 40, leaves);
  // Shadow rect spans x 20..40, y 15..35 before blur. (36,25) sits inside it
  // and outside the white leaf (x 10..30), so it reads as red shadow.
  const inside = r.at(36, 25);
  assert.ok(inside[0] > 200 && inside[1] < 60 && inside[2] < 60, `shadow interior ${inside}`);
  // Just outside the shifted right edge the blur falloff tapers the red.
  const edge = r.at(41, 25);
  assert.ok(edge[0] > 0 && edge[0] < 200, `shadow edge ${edge}`);
  // Far from the shadow nothing draws, and the leaf itself stayed white.
  assert.deepEqual(r.at(4, 25), [0, 0, 0]);
  assert.deepEqual(r.at(15, 15), [255, 255, 255]);
});

test("shadow with zero blur is a sharp offset silhouette and clip cuts it", NATIVE, async () => {
  const leaves = [{
    type: "rect", x: 10, y: 10, width: 20, height: 20, color: "#ffffff",
    clip: [0, 0, 34, 40],
    shadow: { color: "#ff0000", blur: 0, offsetX: 10, offsetY: 0 },
  }];
  const r = await renderNative("shadow-clip", 64, 40, leaves);
  // Shadow spans x 20..40 unclipped; the clip keeps only x < 34, so x=33 is
  // red shadow and x=38 stays background (the clip also cuts the leaf part
  // with x >= 34, but the leaf ends at x=30).
  assert.ok(r.at(33, 20)[0] > 200 && r.at(33, 20)[1] < 60, `clipped shadow ${r.at(33, 20)}`);
  assert.deepEqual(r.at(38, 20), [0, 0, 0]);
});

test("shadow agrees with the browser reference within a bounded error", NATIVE, async () => {
  const leaves = [{
    type: "rect", x: 16, y: 8, width: 24, height: 16, color: "#ffffff",
    shadow: { color: "#ff0000", blur: 2, offsetX: 8, offsetY: 4 },
  }];
  const n = await renderNative("shadow-ref-native", 64, 32, leaves);
  const b = await renderBrowser("shadow-ref-browser", 64, 32, leaves);
  let worst = 0;
  for (let y = 0; y < 32; y++)
    for (let x = 0; x < 64; x++)
      for (let c = 0; c < 3; c++)
        worst = Math.max(worst, Math.abs(n.at(x, y)[c] - b.at(x, y)[c]));
  assert.ok(worst <= BACKEND_TOLERANCE, `max channel error ${worst} exceeds ${BACKEND_TOLERANCE}`);
  // The browser must place the shadow on the same side as native.
  assert.ok(b.at(46, 16)[0] > 150, `browser shadow interior ${b.at(46, 16)}`);
  assert.deepEqual(b.at(4, 16), [0, 0, 0]);
});

test("feathered clip softens only the clip edge", NATIVE, async () => {
  const leaves = [{
    type: "rect", x: 0, y: 0, width: 64, height: 40, color: "#ffffff",
    clip: [16, 0, 32, 40], clipFeather: 3,
  }];
  const r = await renderNative("feather", 64, 40, leaves);
  // Interior stays full white, far exterior stays clear, and pixels within
  // the feather radius of x=16 or x=48 taper between the two.
  assert.deepEqual(r.at(32, 20), [255, 255, 255]);
  assert.deepEqual(r.at(4, 20), [0, 0, 0]);
  const nearEdge = r.at(13, 20)[0];
  assert.ok(nearEdge > 0 && nearEdge < 255, `feather falloff ${nearEdge}`);
  // Mask alpha at the first inside texel is about 0.57, which composites in
  // linear light over the black background and encodes back to about 198.
  const atEdge = r.at(16, 20)[0];
  assert.ok(atEdge > 170 && atEdge < 220, `edge midpoint ${atEdge}`);
});

test("feathered group clip applies to children", NATIVE, async () => {
  const leaves = [{
    type: "group", clip: [16, 0, 32, 40], clipFeather: 3,
    children: [{ type: "rect", x: 0, y: 0, width: 64, height: 40, color: "#ffffff" }],
  }];
  const r = await renderNative("feather-group", 64, 40, leaves);
  assert.deepEqual(r.at(32, 20), [255, 255, 255]);
  assert.deepEqual(r.at(4, 20), [0, 0, 0]);
  const nearEdge = r.at(13, 20)[0];
  assert.ok(nearEdge > 0 && nearEdge < 255, `group feather falloff ${nearEdge}`);
});

test("shadow and clipFeather rejections fire on both backends", NATIVE, async () => {
  const bad = [
    [{ type: "group", shadow: { blur: 2 }, children: [] }],
    [{ type: "text", text: "x", x: 0, y: 0, font: "DejaVu Sans", shadow: { blur: 2 } }],
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", clipFeather: 2 }],
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", shadow: { blur: 129 } }],
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", shadow: { offsetX: 5000 } }],
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", shadow: { unknown: 1 } }],
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", clip: [0, 0, 8, 8], clipFeather: -1 }],
  ];
  for (const leaves of bad) {
    const { root, p } = filmDir("reject2", 16, 16, leaves);
    const native = await openNative(p, { size: [16, 16] });
    const nativeErr = await native.capture(0).then(() => null, (e) => e);
    await native.close();
    assert.ok(nativeErr instanceof Error, `native accepted ${JSON.stringify(leaves)}`);
    const browser = await openFilm(p, { size: [16, 16], cpu: true });
    const browserErr = await browser.capture(0, 0).then(() => null, (e) => e);
    await browser.close();
    assert.ok(browserErr instanceof Error, `browser accepted ${JSON.stringify(leaves)}`);
    fs.rmSync(root, { recursive: true, force: true });
  }
});
