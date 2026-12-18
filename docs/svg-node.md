# SVG scene leaf and the native Astra path

A scene may return `{type: "svg", markup, grain?}` (`svg(markup, props)` in the SDK). The native
renderer parses `markup` with usvg, rasterises it with resvg at the frame's design-to-pixel
transform, and blends the result like any other leaf. Declare `requires: ["svg"]`.

- The document is in design-space units; its own `width`/`height`/`viewBox` should match the
  design size. Text uses only the fonts declared in the manifest. resvg applies a font's
  variable `wght` axis from `font-weight`, but only for weights that are multiples of 100.
- A run of text is reshaped **entirely** in a fallback font as soon as one glyph is missing from
  the primary font. Scripts that can hit this should split runs themselves (the Astra shim does).
  The shipped fallback faces are regular only and usvg has no synthetic bold, so the Astra shim
  emboldens bold fallback runs with a same-colour stroke (weight pinned to 400 in the markup,
  advances measured at 400, as Chrome's fake bold keeps advances). A project that ships real
  bold fallback faces should not rely on that shim behaviour.
- `grain: {seed, opacity = 0.055, width = 320, height = 180}` overlays deterministic noise,
  scaled up without smoothing, with the `overlay` blend (the Astra page's film grain).
  The leaf routine shares the frame-level seed rule: an optional `frame` index is added
  to `seed` with 32-bit wrapping, so per-frame leaf grain stays reproducible across
  reruns and out-of-order seeks. Grain is applied after the leaf blur when both are set
  (LUCENT-43), so it stays sharp on blurred leaves; unblurred leaves are unchanged.
- `blur: sigma` (design px, 0 to 128, needs the `blur` capability) blurs the rasterised
  document with the fast native pass instead of an in-markup `feGaussianBlur` filter,
  which at frame size costs tenths of a second in resvg. See `docs/native-blur.md`
  ("SVG leaf blur and scene-wide blur") for the pass shape and how its kernel compares
  with resvg's filter.
- `backdropMarkup` plus `backdropBlur: {sigma, x, y, width, height, radius}` (design px,
  needs the `backdrop-blur` capability; the two fields must be set together, on svg
  leaves only) emulates a CSS `backdrop-filter` inside one leaf: the document is
  rasterised, the rounded rect is blurred in place from a region-sized crop of that
  raster, and then `backdropMarkup` is rasterised over it into the same surface.
  The transform must be axis-aligned with positive scale. This only sees the leaf's
  own frame-so-far: a backdrop spanning earlier leaves wants a compositor pass
  between leaves, which the native renderer does not have (the Astra stage's
  transition parts are that case, below).
- Clip masks from enclosing groups are not applied to the document. Group opacity is.
- A filter's default region is the content bounding box +10%, which resvg clamps to five frames.
  Give large blurs `filterUnits="userSpaceOnUse"` and a frame-sized region.
- Scripts running in QuickJS get two host functions: `__measure_text(text, family, weight,
size, letterSpacing)` (shaped advance, same shaper and faces as drawing) and
  `__has_glyph(family, codePoint)`.

## Running an Astra (DOM/SVG) film natively

`compat/astra/native/` runs an Astra film's own scene code unchanged:

- `dom.js` is a minimal DOM (elements, attributes, a `style` bag, text, path geometry for
  `getTotalLength`/`getPointAtLength`, `getComputedTextLength`) that serialises to SVG. It also
  supplies en-US `toLocaleString`, CSS weight matching onto the declared faces, and the fallback
  run splitting described above.
- `stage.js` ports the browser Stage. Timeline, narration retiming and transitions are the same
  code; the canvas background, CSS HUD, captions, vignette and progress bar are rebuilt as SVG.
- `film.js` (`createAstraFilm`) maps a film to scenes: one entry per authored scene (so the
  timeline matches the browser's) plus one `astra-stage` scene that draws the frame.

A project supplies `film.js`:

```js
import { createAstraFilm } from "/engine/compat/astra/native/film.js";
import scenes, { OPTS } from "../scenes_edu/index.js";
import narration from "../out/edu/narration.json";
export default createAstraFilm({
  scenes,
  narration,
  opts: { film: "edu", ...OPTS },
});
```

`/engine/...` imports resolve to this repository, as they do for the browser adapter. See
`lucent-films/astra-films/edu-native/` (Astra Film 2) for a complete project, including how its fonts are
prepared. `inspect --backend native` reports these films without opening a browser; `build
--backend native` and `render --backend native` render them.

Measured on Astra Film 2 (83 scenes, 2958 s): every scene renders; across 249 sample frames the
native result differs from the browser's by a median 2.6/255 mean absolute error (25.7 dB PSNR),
worst 4.2, mostly text-edge antialiasing. Frames take ~210 ms on average. Scene-wide blur in
transitions and chapter cards is applied by the native svg-leaf pass (see above): sampled
transition frames at 1080p dropped from a 359 ms median (648 ms on a chapter card) to 174 ms
(150 ms), with steady frames unchanged at about 124 ms.

Known remaining parity residuals (LUCENT-10, narrowed by LUCENT-42 and
LUCENT-41). The caption box's `backdrop-filter: blur(10px)` is applied on
single-document (steady) frames (LUCENT-42): `seekParts` reports the caption
as a second document with the box rect, and the svg leaf blurs that crop of
its own raster before drawing the caption over it. The earlier in-document
emulation (drawing the frame-so-far again inside the markup) was measured at
+23% median on steady captioned frames for an effect diluted by the box's
0.74 fill opacity. The crop blur instead measured unchanged on steady
captioned frames at 1080p (median 125.6 ms before, 124.9 ms and 125.8 ms
after over 24 captures, recorded on PR 44; `tests/backdrop-blur.test.mjs`
asserts softening, identity and rejection, not timing). The remaining
backdrop residual is transition frames: there the caption rides in a tail
leaf behind scene leaves, so its backdrop lives in earlier leaves and wants
a compositor pass between leaves, which the native renderer does not have.
Caption wrapping uses an empirical 1/64px rounding model (words to nearest,
spaces up) fitted on two boundary cases. The model was validated against
Chrome over the full edu-native caption corpus (LUCENT-41): 326 captions,
zero divergent line breaks, including the four lines landing within 0.5 px
of the 1310 px content width (slack 0.14 px to 0.20 px, overflows 0.03 px
and 0.27 px). The unquantized float model and round-to-nearest spaces each
diverge on one of those captions, and rounding words up diverges on another,
so the current pairing stands; the four boundary captions are pinned in
tests/svg-native.test.mjs. Per-word shaping widths can still differ from
Chrome by up to about 0.4 px on individual words (worst corpus case "d_k,"),
which only matters if such a word lands that close to the box edge; no
authored caption does. Both residuals are documented in the stage code
where they live.

That comparison is now repeatable: `node tools/verify-astra-native.mjs` renders sampled frames
from every authored scene natively, checks the native timeline against the browser film's, and
(where the browser film is present) compares each sample against the browser render. It exits
nonzero on any capture failure, timeline mismatch, or scene mean error over the threshold
(default 6/255). The recorded run in `docs/astra-native-verification.json` (640x360, three
samples per scene, native trunk binary) shows 83/83 scenes rendering with zero failures,
identical native and browser timelines (83 scenes, 2958.43 s), a median per-scene mean
absolute error of 3.35/255 against the browser, worst scene c7_pointer at 4.71/255, and no
scene over threshold. A full-film render (88,753 frames at 30 fps) has not been run; at the
measured per-frame costs it is a multi-hour export, not a porting gap. The remaining known
parity residuals are the LUCENT-10 caption wrap edge cases and the caption backdrop
blur on multi-part transition frames described above.

## Debugging aids

|                                                    |                                                              |
| -------------------------------------------------- | ------------------------------------------------------------ |
| `LUCENT_PROFILE=1`                                 | per-stage timings for every frame on stderr                  |
| `LUCENT_VERIFY_BBOX=1`                             | assert no primitive draws outside its computed region (slow) |
| `LUCENT_DUMP_SVG=dir`                              | write the last SVG document to `dir/last.svg`                |
| `lucent svg-render file.svg manifest.json out.png` | rasterise one SVG with a project's fonts and time it         |
| `LUCENT_FONT_LIST=1`                               | with `svg-render`, list the faces loaded from the manifest   |
