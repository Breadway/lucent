# Third-party components

## Fonts

`DejaVu Sans` is bundled for the rendering examples:

* `examples/conformance/DejaVuSans.ttf`
* `examples/svg/DejaVuSans.ttf`

DejaVu fonts are (c) Bitstream and Tavmjong Bah (Arev fonts); DejaVu changes
are in the public domain. The licence text is
[`DejaVuSans-LICENSE.txt`](examples/conformance/DejaVuSans-LICENSE.txt) beside
each copy (also at `examples/svg/DejaVuSans-LICENSE.txt`), from
https://dejavu-fonts.github.io/License.html.

## Test media

`examples/conformance/clip.mp4` and `examples/conformance/image.png` are
synthetic test fixtures created for the conformance suite. They contain no
third-party footage or imagery.

## npm dependencies

`package.json` depends on `esbuild` (MIT), `fontkit` (MIT), `pngjs` (MIT) and
`puppeteer-core` (Apache-2.0); development tooling uses `prettier` (MIT) and
`typescript` (Apache-2.0). Transitive packages are pinned in
`package-lock.json`.

## Python dependencies

`requirements-audio.txt` pins `numpy` (BSD-3-Clause and other permissive
licences) and `scipy` (BSD-3-Clause) for the audio utilities.

## Rust dependencies

`Cargo.toml` depends on `anyhow`, `serde`, `serde_json`, `half`, `image`,
`rquickjs`, `wgpu`, `tiny-skia`, `cosmic-text`, `futures-lite`, `bytemuck`,
`winit`, `softbuffer`, `rodio`, `resvg` and `rustybuzz`, plus transitive
crates pinned in `Cargo.lock`, under MIT, Apache-2.0, BSD and MPL-2.0
licences.
