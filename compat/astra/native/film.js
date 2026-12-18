// Runs an Astra (DOM/SVG) film natively: the film's own scene code executes unchanged against
// the minimal DOM in ./dom.js, and the Stage in ./stage.js turns each frame into one SVG
// document for the native renderer.
import { defineFilm } from "@breadway/lucent";
import { installDocument } from "./dom.js";
import { Stage, FPS } from "./stage.js";

const GRAIN = { width: 320, height: 180, opacity: 0.055 };

export function createAstraFilm({
  scenes,
  narration = null,
  opts = {},
  background = "#070c15",
}) {
  installDocument();
  const stage = new Stage(scenes, narration, opts);
  const common = {
    renderer: "portable",
    requires: ["svg", "blur", "backdrop-blur", "compositor-backdrop-blur"],
  };
  return defineFilm({
    seed: 0,
    background,
    scenes: [
      // One entry per authored scene keeps the timeline (ids, starts, durations, captions)
      // identical to the browser film's; the stage scene below draws all of them.
      ...stage.timeline().scenes.map((s) => ({
        id: s.id,
        start: s.start,
        duration: s.dur,
        caps: s.caps,
        ...common,
        frame: () => [],
      })),
      {
        id: "astra-stage",
        start: 0,
        duration: stage.total,
        ...common,
        frame(t, ctx) {
          // Grain is keyed by the render's output frame index (ctx.frame, from
          // the export loop), as the browser stage's drawGrain(frame) is, not
          // re-derived from the timestamp at the authored 30 fps. It falls back
          // to the timestamp only when no index was supplied (viewer previews).
          const frame = ctx?.frame ?? Math.round(t * FPS);
          // One svg leaf per stage part. Blurred scenes become leaves with a
          // blur sigma for the native raster pass instead of an SVG filter.
          // Grain goes on every part: each part's visible pixels are grained
          // once, with the same noise field, and transparent texels contribute
          // nothing at composite, so the whole frame ends up grained once.
          return stage.seekParts(t, frame).map((part) => ({
            type: "svg",
            markup: part.markup,
            ...(part.blur > 0 ? { blur: part.blur } : {}),
            // Steady captioned frames: the caption is a second document the
            // leaf draws over its own backdrop-blurred crop (see stage.js).
            ...(part.backdropMarkup
              ? {
                  backdropMarkup: part.backdropMarkup,
                  backdropBlur: part.backdropBlur,
                }
              : {}),
            // Multi-part transition frames: the caption leaf blurs the
            // composited target inside the box before drawing (LUCENT-47).
            ...(part.compositorBackdropBlur
              ? { compositorBackdropBlur: part.compositorBackdropBlur }
              : {}),
            grain: { seed: frame * 7919, ...GRAIN },
          }));
        },
      },
    ],
  });
}
