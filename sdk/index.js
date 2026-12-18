export const API_VERSION = "0.1.0";
export const clamp = (x, a = 0, b = 1) => Math.max(a, Math.min(b, x));
export const lerp = (a, b, t) => a + (b - a) * t;
export const ease = {
  linear: (t) => t,
  inOut: (t) => t * t * (3 - 2 * t),
  out: (t) => 1 - (1 - t) ** 3,
};
export function rng(seed) {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) | 0;
    let t = Math.imul(a ^ (a >>> 15), 1 | a);
    t ^= t + Math.imul(t ^ (t >>> 7), 61 | t);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}
function validateBloom(bloom) {
  const fail = () => { throw Error("Invalid frame bloom parameters"); };
  if (!bloom || typeof bloom !== "object" || Array.isArray(bloom)) fail();
  if (Object.keys(bloom).some((k) => !["threshold", "strength", "radius"].includes(k))) fail();
  const threshold = bloom.threshold ?? 0.75, strength = bloom.strength ?? 0.6, radius = bloom.radius ?? 16;
  if (!Number.isFinite(threshold) || threshold < 0 || threshold > 1 ||
      !Number.isFinite(strength) || strength < 0 || strength > 4 ||
      !Number.isFinite(radius) || radius < 0 || radius > 64) fail();
  return { threshold, strength, radius };
}
function validateFramePost(post) {
  const fail = () => { throw Error("Invalid frame post parameters"); };
  if (!post || typeof post !== "object" || Array.isArray(post)) fail();
  if (Object.keys(post).some((k) => !["vignette", "chromaticAberration"].includes(k))) fail();
  const out = {};
  if (post.vignette !== undefined) {
    const v = post.vignette;
    if (!v || typeof v !== "object" || Array.isArray(v)) fail();
    if (Object.keys(v).some((k) => !["strength", "start", "color"].includes(k))) fail();
    const strength = v.strength ?? 0.4, start = v.start ?? 0.55, color = v.color ?? "#000000";
    if (!Number.isFinite(strength) || strength < 0 || strength > 1 ||
        !Number.isFinite(start) || start < 0 || start >= 1 ||
        typeof color !== "string" || !/^#[0-9a-fA-F]{6}$/.test(color)) fail();
    out.vignette = { strength, start, color };
  }
  if (post.chromaticAberration !== undefined) {
    const c = post.chromaticAberration;
    if (!c || typeof c !== "object" || Array.isArray(c)) fail();
    if (Object.keys(c).some((k) => k !== "amount")) fail();
    const amount = c.amount ?? 4;
    if (!Number.isFinite(amount) || amount < 0 || amount > 64) fail();
    out.chromaticAberration = { amount };
  }
  return out;
}
export function defineFilm(film) {
  if (film.apiVersion && film.apiVersion !== API_VERSION)
    throw Error(
      `Incompatible film SDK API ${film.apiVersion}; expected ${API_VERSION}`,
    );
  if (!film.scenes?.length) throw Error("Film needs scenes");
  if (film.grain) {
    const { seed, opacity = 0.055, width = 320, height = 180 } = film.grain;
    if (
      !Number.isSafeInteger(seed) || seed < -2147483648 || seed > 2147483647 ||
      !Number.isFinite(opacity) || opacity < 0 || opacity > 1 ||
      !Number.isInteger(width) || !Number.isInteger(height) ||
      width < 1 || height < 1 || width > 4096 || height > 4096 ||
      width * height > 1_048_576
    ) throw Error("Invalid frame grain parameters");
    for (const scene of film.scenes || []) {
      scene.requires = [...new Set([...(scene.requires || []), "frame-grain"])];
    }
  }
  if (film.bloom !== undefined) {
    validateBloom(film.bloom);
    for (const scene of film.scenes || []) {
      scene.requires = [...new Set([...(scene.requires || []), "frame-bloom"])];
    }
  }
  if (film.post !== undefined) {
    validateFramePost(film.post);
    for (const scene of film.scenes || []) {
      scene.requires = [...new Set([...(scene.requires || []), "frame-post"])];
    }
  }
  let cursor = 0;
  const ids = new Set();
  const scenes = film.scenes.map((s) => {
    if (
      !s.id ||
      ids.has(s.id) ||
      !(Number.isFinite(s.duration) && s.duration > 0) ||
      !Number.isFinite(s.start ?? cursor) ||
      (s.start ?? cursor) < 0 ||
      typeof s.frame !== "function"
    )
      throw Error("Scenes need unique IDs and positive durations");
    if (
      s.renderer &&
      !["browser-only", "portable", "native-only"].includes(s.renderer)
    )
      throw Error(`Invalid renderer classification for scene ${s.id}`);
    if (
      (s.requires || []).some(
        (feature) => typeof feature !== "string" || !feature,
      )
    )
      throw Error(`Scene ${s.id} has an invalid capability declaration`);
    if (
      !(s.dependencies || []).every(
        (dependency) =>
          typeof dependency === "string" ||
          typeof dependency?.path === "string",
      )
    )
      throw Error(`Scene ${s.id} has an invalid dependency declaration`);
    ids.add(s.id);
    const start = s.start ?? cursor;
    cursor = Math.max(cursor, start + s.duration);
    return { renderer: "portable", dependencies: [], ...s, start };
  });
  return { apiVersion: API_VERSION, ...film, scenes, duration: cursor };
}
export function frameGraph(film, t, fps = 30, frameIndex) {
  // The output frame index keys frame grain and is offered to scenes as
  // ctx.frame. Callers that know it (the renderers, from the export loop) pass
  // it; otherwise it is derived from the timestamp, which is exact only when
  // t lands on a frame boundary at the given fps.
  if (
    frameIndex !== undefined &&
    (!Number.isInteger(frameIndex) || frameIndex < 0)
  )
    throw Error("Invalid frame index");
  const frame =
    frameIndex === undefined ? Math.floor(t * fps + 1e-9) : frameIndex;
  return {
    background: film.background || "#000000",
    // Grain is keyed by the output frame, not evaluation order or wall clock.
    // At 30 fps, frame 0 is time 0 and frame 1 is time 1/30.
    grain: film.grain ? { ...film.grain, frame } : undefined,
    // Frame stage order is bloom first, then frame post, then grain. Defaults
    // are filled here so both backends receive complete parameters.
    bloom: film.bloom !== undefined ? validateBloom(film.bloom) : undefined,
    post: film.post !== undefined ? validateFramePost(film.post) : undefined,
    children: film.scenes
      .filter((s) => t >= s.start && t < s.start + s.duration)
      .map((s) => ({
        type: "group",
        time: t - s.start,
        children: [
          s.frame(t - s.start, {
            time: t,
            frame,
            scene: s,
            random: rng((film.seed || 0) + Math.round(t * 1e6)),
          }),
        ].flat(),
      })),
  };
}
export const group = (children, props = {}) => ({
  type: "group",
  children,
  ...props,
});
// Rects and circles take a flat colour string or a gradient fill descriptor
// ({ type: "linear" | "radial", stops, ... }); gradients need the "gradients" capability.
const paint = (fill) =>
  fill !== null && typeof fill === "object" ? { fill } : { color: fill };
export const rect = (x, y, width, height, fill, props = {}) => ({
  type: "rect",
  x,
  y,
  width,
  height,
  ...paint(fill),
  ...props,
});
export const circle = (x, y, radius, fill, props = {}) => ({
  type: "circle",
  x,
  y,
  radius,
  ...paint(fill),
  ...props,
});
// A direct text leaf. Accepts font, size, color, weight, style, lineHeight,
// align ("left", "center" or "right"), wrapWidth, kerning, ligatures and
// letterSpacing (extra advance after every character, in design px, default 0).
// Spaced text needs the "text-letter-spacing" native capability.
export const text = (value, x, y, props = {}) => ({
  type: "text",
  text: value,
  x,
  y,
  font: "Inter",
  size: 32,
  color: "#ffffff",
  ...props,
});
export const image = (src, x, y, width, height, props = {}) => ({
  type: "image",
  src,
  x,
  y,
  width,
  height,
  ...props,
});
export const path = (commands, props = {}) => ({
  type: "path",
  commands,
  color: "#ffffff",
  ...props,
});
export const video = (src, x, y, width, height, props = {}) => ({
  type: "video",
  src,
  x,
  y,
  width,
  height,
  trim: 0,
  rate: 1,
  ...props,
});
// A whole SVG document drawn as one leaf (design-space units). Needs the "svg" capability, and
// the fonts its text uses must be declared in the manifest. `grain` optionally overlays
// seeded film grain: { seed, opacity?, width?, height? }.
export const svg = (markup, props = {}) => ({ type: "svg", markup, ...props });
export const camera = (children, props = {}) =>
  group(children, { type: "camera", ...props });
export function sourceTime(t, { trim = 0, rate = 1, duration, loop = false }) {
  let local = Math.max(0, t) * rate;
  if (loop) {
    if (!(duration > 0)) throw Error("Loop requires duration");
    local = ((local % duration) + duration) % duration;
  }
  return trim + local;
}
export function extensionRegistry() {
  const providers = new Map();
  return {
    register(kind, name, provider) {
      if (provider.apiVersion !== API_VERSION)
        throw Error(`Incompatible ${kind} extension ${name}`);
      const id = `${kind}:${name}`;
      if (providers.has(id)) throw Error(`Duplicate extension ${id}`);
      providers.set(id, provider);
    },
    get(kind, name) {
      const p = providers.get(`${kind}:${name}`);
      if (!p) throw Error(`Unknown ${kind} extension ${name}`);
      return p;
    },
    capabilities() {
      return [...providers].map(([id, p]) => ({
        id,
        apiVersion: p.apiVersion,
        capabilities: p.capabilities || [],
      }));
    },
  };
}

// Extended narration holds the last authored state; its timestamps remain unscaled.
export function applyNarration(film, timing) {
  if (!timing) return film;
  const scenes = film.scenes.map((scene) => {
    const change = timing.overrides.find((s) => s.id === scene.id);
    if (!change) throw Error(`Narration timeline missing scene ${scene.id}`);
    const authored = scene.frame;
    return {
      ...scene,
      start: change.start,
      duration: change.duration,
      caps: change.caps,
      frame: (t, ctx) =>
        authored(Math.min(t, change.originalDuration - 1e-6), ctx),
    };
  });
  return { ...film, scenes, duration: timing.total };
}
