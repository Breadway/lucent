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

// Writes a one-scene fixture film into the conformance project root. The rect
// leaf at design x 256..384 is a bright block away from both edges.
function fixture(p, leaves) {
  const entry = "bloom-fixture.js";
  p.entry = entry;
  return (bloom) => {
    fs.writeFileSync(
      `${p.root}/${entry}`,
      `import {defineFilm,rect} from "@breadway/lucent";` +
        `export default defineFilm({bloom:${bloom},background:"#000000",scenes:[{id:"s",duration:2,renderer:"portable",frame:()=>(${leaves})}]});`,
    );
  };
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

const brightBlock = `[rect(256,0,128,360,"#ffffff")]`;

test("bloom strength zero is a pixel-identical bypass", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  const write = fixture(p, brightBlock);
  try {
    write("undefined");
    const plain = await captureNative(p);
    write(`{threshold:0.5,strength:0,radius:12}`);
    const zero = await captureNative(p);
    assert.deepEqual(zero, plain, "strength 0 must be pixel-identical to no bloom");
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});

test("bloom halos a bright block and stays dark far away on both backends", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  const write = fixture(p, brightBlock);
  try {
    write(`{threshold:0.75,strength:1,radius:8}`);
    for (const [label, data] of [["native", await captureNative(p)], ["browser", await captureBrowser(p)]]) {
      // Bright block spans output x 25..38 (design 256..384 at 0.1 scale).
      const center = at(data, 32, 18);
      const halo = at(data, 41, 18);
      const far = at(data, 2, 18);
      assert.ok(center.every((v) => v > 240), `${label} center ${center}`);
      assert.ok(halo.every((v) => v > 8 && v < 240), `${label} halo ${halo}`);
      assert.ok(far.every((v) => v < 16), `${label} far field ${far}`);
    }
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});

test("bloom threshold suppresses mid tones and backends agree within a bound", NATIVE, async () => {
  const p = project("examples/conformance/conformance.film.json");
  const write = fixture(p, `[rect(256,0,128,360,"#808080")]`);
  try {
    // Linear luminance of #808080 is about 0.216, below the 0.9 knee, so the
    // areas beside the block stay black on both backends.
    write(`{threshold:0.9,strength:2,radius:16}`);
    const native = await captureNative(p);
    const browser = await captureBrowser(p);
    for (const [label, data] of [["native", native], ["browser", browser]]) {
      assert.deepEqual(at(data, 41, 18), [0, 0, 0], `${label} suppressed halo`);
      assert.ok(at(data, 32, 18).every((v) => Math.abs(v - 0x80) < 4), `${label} block`);
    }
    // With a low threshold the same grey block blooms, and the backends must
    // agree within a bounded error over the whole frame.
    write(`{threshold:0.1,strength:1,radius:16}`);
    const bloomedNative = await captureNative(p);
    const bloomedBrowser = await captureBrowser(p);
    assert.ok(at(bloomedNative, 41, 18)[0] > 3, `native halo ${at(bloomedNative, 41, 18)}`);
    let worst = 0;
    for (let i = 0; i < bloomedNative.length; i++)
      worst = Math.max(worst, Math.abs(bloomedNative[i] - bloomedBrowser[i]));
    assert.ok(worst <= 24, `native/browser bloom max channel error ${worst}`);
  } finally {
    fs.rmSync(`${p.root}/${p.entry}`, { force: true });
  }
});
