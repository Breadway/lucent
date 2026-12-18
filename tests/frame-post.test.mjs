import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import { PNG } from "pngjs";
import { project } from "../src/project.mjs";
import { openNative } from "../src/native.mjs";
import { openFilm } from "../src/browser.mjs";

const NATIVE = { skip: !process.env.FILM_NATIVE, timeout: 120000 };
const SIZE = [64, 36];
const at = (data, x, y) => [...data.subarray((y * SIZE[0] + x) * 4, (y * SIZE[0] + x) * 4 + 3)];

// Writes a one-scene fixture film into the conformance project root and returns
// a renderer factory. The caller closes every renderer it opens.
function fixture(p, leaves) {
  const entry = "frame-post-fixture.js";
  const write = (post) => {
    const body = `import {defineFilm,rect,circle} from "@breadway/lucent";` +
      `export default defineFilm({post:${post},background:"#000000",scenes:[{id:"s",duration:2,renderer:"portable",frame:()=>(${leaves})}]});`;
    fs.writeFileSync(`${p.root}/${entry}`, body);
  };
  p.entry = entry;
  return write;
}

async function captureNative(p) {
  const native = await openNative(p, { size: SIZE, fps: 30 });
  try {
    const first = (await native.capture(1 / 30)).png;
    await native.capture(0.5);
    const again = (await native.capture(1 / 30)).png;
    assert.ok(first.equals(again), "native rerender after a seek differs");
    return PNG.sync.read(first).data;
  } finally {
    await native.close();
  }
}

async function captureBrowser(p) {
  const browser = await openFilm(p, { size: SIZE, cpu: true, fps: 30 });
  try {
    return PNG.sync.read((await browser.capture(1 / 30, 1)).png).data;
  } finally {
    await browser.close();
  }
}

test("frame post zero parameters are a pixel-identical bypass", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  const write = fixture(p, `[rect(0,0,640,360,"#444444"),circle(320,180,80,"#ffffff")]`);
  try {
    write("undefined");
    const plain = await captureNative(p);
    write(`{vignette:{strength:0},chromaticAberration:{amount:0}}`);
    const zero = await captureNative(p);
    assert.deepEqual(zero, plain, "zero post must be pixel-identical to no post");
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});

test("vignette darkens corners and leaves the center on both backends", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  const write = fixture(p, `[rect(0,0,640,360,"#444444")]`);
  try {
    write(`{vignette:{strength:1,start:0.5,color:"#000000"}}`);
    const native = await captureNative(p);
    const center = at(native, 32, 18), corner = at(native, 0, 0);
    assert.ok(center.every((v) => Math.abs(v - 0x44) < 3), `native center ${center}`);
    assert.ok(corner.every((v) => v < 24), `native corner ${corner}`);
    const browser = await captureBrowser(p);
    let max = 0;
    for (let i = 0; i < native.length; i++) max = Math.max(max, Math.abs(native[i] - browser[i]));
    assert.ok(max <= 2, `native/browser vignette max channel error ${max}`);
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});

test("chromatic aberration separates red and blue away from the center on both backends", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  // White region from design x=480 to the right edge. At output x=50 the red
  // sample lands inside the white region while the blue sample lands outside.
  const write = fixture(p, `[rect(480,0,160,360,"#ffffff")]`);
  try {
    write(`{chromaticAberration:{amount:12}}`);
    for (const [label, data] of [["native", await captureNative(p)], ["browser", await captureBrowser(p)]]) {
      const edge = at(data, 50, 18), interior = at(data, 56, 18);
      assert.ok(edge[0] > 200 && edge[2] < 60, `${label} edge fringe ${edge}`);
      assert.ok(interior[0] > 200 && interior[2] > 200, `${label} interior ${interior}`);
    }
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});
