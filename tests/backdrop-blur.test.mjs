import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { PNG } from "pngjs";
import { project } from "../src/project.mjs";
import { openNative } from "../src/native.mjs";

const ENGINE = path.resolve(import.meta.dirname, "..");
const NATIVE = { skip: !process.env.FILM_NATIVE, timeout: 600000 };

// Backdrop blur on the native path: the leaf-local form (LUCENT-42, an svg
// leaf rasterises its document, blurs a rounded-rect crop of that raster,
// then rasterises backdropMarkup over it) and the compositor form
// (LUCENT-47, a leaf blurs what earlier leaves composited into the target
// inside the rect before drawing over it). These checks pin the softening to
// the region, the rounded corner, sigma 0 identity, hostile rejection, and
// (when LUCENT_BASE_BIN is supplied) byte identity of the leaf-local steady
// path against the trunk binary.

function filmDir(name, width, height, leaves, background = "#000000") {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), `lucent-backdrop-${name}-`));
  const flat = JSON.stringify(leaves);
  const requires = [
    ...(flat.includes('"backdropBlur"') ? ["backdrop-blur"] : []),
    ...(flat.includes('"compositorBackdropBlur"') ? ["compositor-backdrop-blur"] : []),
    ...(flat.includes('"markup"') ? ["svg"] : []),
  ];
  fs.writeFileSync(
    path.join(root, "film.js"),
    `export default {apiVersion:"0.1.0",seed:1,background:${JSON.stringify(background)},duration:1,scenes:[{id:"s",start:0,duration:1,renderer:"portable",requires:${JSON.stringify(requires)},dependencies:[],frame:()=>(${JSON.stringify(leaves)})}]};`,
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

async function renderNative(name, width, height, leaves) {
  const { root, p } = filmDir(name, width, height, leaves);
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

const doc = (w, h, inner) =>
  `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}">${inner}</svg>`;
// Sharp vertical edge at x=32: black left, white right.
const EDGE = `<rect width="64" height="48" fill="#000"/><rect x="32" width="32" height="48" fill="#fff"/>`;
// Caption-style fill over the backdrop region, rounded like the region.
const FILL = `<rect x="16" y="12" width="32" height="24" rx="6" fill="#000" fill-opacity=".5"/>`;
const REGION = { sigma: 3, x: 16, y: 12, width: 32, height: 24, radius: 6 };

test("backdrop blur softens only inside the rounded region", NATIVE, async () => {
  const plain = await renderNative("plain", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE + FILL) },
  ]);
  const backed = await renderNative("backed", 64, 48, [
    {
      type: "svg",
      markup: doc(64, 48, EDGE),
      backdropMarkup: doc(64, 48, FILL),
      backdropBlur: REGION,
    },
  ]);
  // Left of the edge inside the region: plain is black under the fill,
  // backdrop lifts it with blurred white from across the edge.
  const leftPlain = plain.at(29, 24)[0];
  const leftBacked = backed.at(29, 24)[0];
  assert.ok(leftBacked > leftPlain + 10, `left edge not softened: plain ${leftPlain} backed ${leftBacked}`);
  // Right of the edge: blurred backdrop is darker than the sharp white.
  const rightPlain = plain.at(34, 24)[0];
  const rightBacked = backed.at(34, 24)[0];
  assert.ok(rightBacked < rightPlain - 5 && rightBacked > 0, `right edge not softened: plain ${rightPlain} backed ${rightBacked}`);
  // Outside the region the frame is unchanged.
  assert.deepEqual(backed.at(32, 4), plain.at(32, 4), "backdrop leaked above the region");
  assert.deepEqual(backed.at(32, 44), plain.at(32, 44), "backdrop leaked below the region");
  assert.deepEqual(backed.at(4, 24), plain.at(4, 24), "backdrop leaked beside the region");
  // Inside the bounding box but outside the rounded corner: unchanged.
  assert.deepEqual(backed.at(17, 13), plain.at(17, 13), "backdrop leaked past the rounded corner");
});

test("compositor backdrop blur softens the earlier leaves inside the region only", NATIVE, async () => {
  // Two leaves, as in a multi-part transition: the sharp edge lives in the
  // first leaf, the caption-style fill in the second (tail) leaf. Only the
  // compositor form can blur across that leaf boundary.
  const plain = await renderNative("comp-plain", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE) },
    { type: "svg", markup: doc(64, 48, FILL) },
  ]);
  const backed = await renderNative("comp-backed", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE) },
    { type: "svg", markup: doc(64, 48, FILL), compositorBackdropBlur: REGION },
  ]);
  // Left of the edge inside the region: plain is black under the fill,
  // backdrop lifts it with blurred white from across the edge.
  const leftPlain = plain.at(29, 24)[0];
  const leftBacked = backed.at(29, 24)[0];
  assert.ok(leftBacked > leftPlain + 10, `left edge not softened: plain ${leftPlain} backed ${leftBacked}`);
  // Right of the edge: blurred backdrop is darker than the sharp white.
  const rightPlain = plain.at(34, 24)[0];
  const rightBacked = backed.at(34, 24)[0];
  assert.ok(rightBacked < rightPlain - 5 && rightBacked > 0, `right edge not softened: plain ${rightPlain} backed ${rightBacked}`);
  // Outside the region the frame is unchanged.
  assert.deepEqual(backed.at(32, 4), plain.at(32, 4), "backdrop leaked above the region");
  assert.deepEqual(backed.at(32, 44), plain.at(32, 44), "backdrop leaked below the region");
  assert.deepEqual(backed.at(4, 24), plain.at(4, 24), "backdrop leaked beside the region");
  // Inside the bounding box but outside the rounded corner: unchanged.
  assert.deepEqual(backed.at(17, 13), plain.at(17, 13), "backdrop leaked past the rounded corner");
});

test("compositor backdrop sigma 0 is an exact no-op", NATIVE, async () => {
  const plain = await renderNative("comp-zero-plain", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE) },
    { type: "svg", markup: doc(64, 48, FILL) },
  ]);
  const zero = await renderNative("comp-zero", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE) },
    { type: "svg", markup: doc(64, 48, FILL), compositorBackdropBlur: { ...REGION, sigma: 0 } },
  ]);
  assert.ok(zero.png.equals(plain.png), "sigma 0 compositor backdrop changed pixels");
});

test("leaf-local steady path stays byte-identical to the trunk binary", NATIVE, async () => {
  const leaves = [
    {
      type: "svg",
      markup: doc(64, 48, EDGE),
      backdropMarkup: doc(64, 48, FILL),
      backdropBlur: REGION,
    },
  ];
  const current = await renderNative("steady-now", 64, 48, leaves);
  const base = process.env.LUCENT_BASE_BIN;
  if (!base) return;
  const prev = process.env.LUCENT_NATIVE_BIN;
  process.env.LUCENT_NATIVE_BIN = base;
  try {
    const old = await renderNative("steady-base", 64, 48, leaves);
    assert.ok(current.png.equals(old.png), "leaf-local steady render differs from trunk binary");
  } finally {
    if (prev === undefined) delete process.env.LUCENT_NATIVE_BIN;
    else process.env.LUCENT_NATIVE_BIN = prev;
  }
});

test("backdrop sigma 0 renders the combined document identically", NATIVE, async () => {
  const plain = await renderNative("zero-plain", 64, 48, [
    { type: "svg", markup: doc(64, 48, EDGE + FILL) },
  ]);
  const zero = await renderNative("zero-backed", 64, 48, [
    {
      type: "svg",
      markup: doc(64, 48, EDGE),
      backdropMarkup: doc(64, 48, FILL),
      backdropBlur: { ...REGION, sigma: 0 },
    },
  ]);
  assert.ok(zero.png.equals(plain.png), "sigma 0 backdrop differs from the single combined document");
});

test("hostile backdrop declarations are rejected before rendering", NATIVE, async () => {
  const bad = [
    // backdropBlur without backdropMarkup, and vice versa.
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropBlur: REGION }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL) }],
    // backdrop fields on a non-svg leaf.
    [{ type: "rect", x: 0, y: 0, width: 8, height: 8, color: "#fff", backdropBlur: REGION, backdropMarkup: "<svg/>" }],
    // Hostile values.
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, sigma: -1 } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, sigma: 129 } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, sigma: "3" } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, width: 0 } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, radius: -1 } }],
    // Non-number radius (reviewer-proven coercion to 0 on the first pass).
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, radius: "6" } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, radius: true } }],
    // Non-string backdropMarkup (reviewer-proven silent drop on the first pass).
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: 42, backdropBlur: REGION }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: { svg: FILL }, backdropBlur: REGION }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: true, backdropBlur: REGION }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { ...REGION, bogus: 1 } }],
    [{ type: "svg", markup: doc(16, 16, EDGE), backdropMarkup: doc(16, 16, FILL), backdropBlur: { sigma: 3 } }],
      // Compositor form (LUCENT-47): combined with the leaf-local pair, on a
      // non-svg leaf, and hostile values under the same strict validation.
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          backdropMarkup: doc(16, 16, FILL),
          backdropBlur: REGION,
          compositorBackdropBlur: REGION,
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          backdropMarkup: doc(16, 16, FILL),
          compositorBackdropBlur: REGION,
        },
      ],
      [
        {
          type: "rect",
          x: 0,
          y: 0,
          width: 8,
          height: 8,
          color: "#fff",
          compositorBackdropBlur: REGION,
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { ...REGION, sigma: -1 },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { ...REGION, sigma: 129 },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { ...REGION, sigma: "3" },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { ...REGION, radius: "6" },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { ...REGION, bogus: 1 },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: { sigma: 3 },
        },
      ],
      [
        {
          type: "svg",
          markup: doc(16, 16, EDGE),
          compositorBackdropBlur: true,
        },
      ],
  ];
  for (const leaves of bad) {
    const { root, p } = filmDir("hostile", 16, 16, leaves);
    const native = await openNative(p, { size: [16, 16] });
    const err = await native.capture(0).then(() => null, (e) => e);
    await native.close();
    assert.ok(err instanceof Error, `native accepted ${JSON.stringify(leaves)}`);
    assert.match(err.message, /backdrop/i, `rejection was not backdrop validation: ${err.message}`);
    fs.rmSync(root, { recursive: true, force: true });
  }
});
