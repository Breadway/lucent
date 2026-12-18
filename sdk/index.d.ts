export type Compatibility = "browser-only" | "portable" | "native-only";
export interface Node {
  type: string;
  children?: Node[];
  /** Sharp clip rect [x, y, width, height] in design px, applied to this node subtree. */
  clip?: [number, number, number, number];
  /** Gaussian sigma in design px (0 to 128) feathering the clip edge. Requires clip. Needs the "clip-feather" capability. */
  clipFeather?: number;
  [key: string]: unknown;
}
export interface LeafShadow {
  /** Shadow color as #rrggbb or #rrggbbaa. Default "#000000". */
  color?: string;
  /** Gaussian sigma in design px (0 to 128, default 0). Needs the "shadows" capability. */
  blur?: number;
  /** Shadow offset in design px (default 0, magnitude at most 4096). */
  offsetX?: number;
  offsetY?: number;
}
export interface Dependency {
  path: string;
  producerVersion?: string;
}
export interface Scene {
  id: string;
  duration: number;
  start?: number;
  renderer?: Compatibility;
  requires?: string[];
  dependencies?: Array<string | Dependency>;
  frame: (
    time: number,
    context: {
      time: number;
      /** Output frame index, when the renderer supplied one. */
      frame: number;
      scene: Scene;
      random: () => number;
    },
  ) => Node | Node[];
}
export interface FrameBloom {
  /** Luminance threshold in [0, 1] for the bright pass soft knee. Default 0.75. */
  threshold?: number;
  /** Additive strength of the blurred bright pass, in [0, 4]. Default 0.6. Zero is a bypass. */
  strength?: number;
  /** Gaussian sigma in output pixels, in [0, 64]. Default 16. Applied at quarter resolution. */
  radius?: number;
}
export interface FrameVignette {
  /** Darkening strength at the corners, in [0, 1]. Default 0.4. */
  strength?: number;
  /** Normalized distance from the center where the vignette starts, in [0, 1). Default 0.55. */
  start?: number;
  /** Hex color mixed toward at full strength. Default "#000000". */
  color?: string;
}
export interface ChromaticAberration {
  /** Maximum red and blue offset in output pixels at the corners. Default 4, range [0, 64]. */
  amount?: number;
}
export interface FramePost {
  vignette?: FrameVignette;
  chromaticAberration?: ChromaticAberration;
}
export interface Film {
  apiVersion?: string;
  duration: number;
  scenes: Scene[];
  seed?: number;
  background?: string;
  grain?: { seed: number; opacity?: number; width?: number; height?: number };
  /** Frame level bloom post effect. Needs the "frame-bloom" capability. Runs before frame post. */
  bloom?: FrameBloom;
  /** Frame level post stack applied after compositing and after bloom. Needs the "frame-post" capability. */
  post?: FramePost;
}

export interface TtsProvider {
  apiVersion: "0.1.0";
  capabilities?: string[];
  generate(request: {
    project: unknown;
    config: unknown;
    script: { schemaVersion: 1; film: string; cues: unknown[] };
    out: string;
    maxRequests: number;
    signal: AbortSignal;
  }): Promise<{ schemaVersion: 1; cues: unknown[] }>;
}

export interface AudioProvider {
  apiVersion: "0.1.0";
  capabilities?: string[];
  render(request: {
    project: unknown;
    timeline: unknown;
    out: string;
    signal: AbortSignal;
  }): Promise<string>;
}

export function defineFilm(film: Omit<Film, "duration">): Film;
export function frameGraph(
  film: Film,
  time: number,
  fps?: number,
  frameIndex?: number,
): Node;
export function group(children: Node[], props?: Record<string, unknown>): Node;
export function rect(
  x: number,
  y: number,
  width: number,
  height: number,
  fill: Fill,
  props?: ShapeProps,
): Node;
export function circle(
  x: number,
  y: number,
  radius: number,
  fill: Fill,
  props?: ShapeProps,
): Node;
export interface TextProps {
  font?: string;
  size?: number;
  color?: string;
  weight?: number;
  style?: string;
  lineHeight?: number;
  align?: "left" | "center" | "right";
  wrapWidth?: number;
  kerning?: boolean;
  ligatures?: boolean;
  /** Extra advance after every character, in design px. Default 0. */
  letterSpacing?: number;
  [key: string]: unknown;
}
export interface GradientStop {
  offset: number;
  color: string;
}
/**
 * Where stops are interpolated. "linear" (default) mixes in linear light, matching the
 * engine's compositing; "srgb" mixes the encoded values like CSS and canvas gradients.
 */
export type GradientSpace = "linear" | "srgb";
export interface LinearGradientFill {
  type: "linear";
  space?: GradientSpace;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
  stops: GradientStop[];
}
export interface RadialGradientFill {
  type: "radial";
  space?: GradientSpace;
  cx: number;
  cy: number;
  r: number;
  stops: GradientStop[];
}
export type Fill = string | LinearGradientFill | RadialGradientFill;
export interface ShapeProps {
  fill?: Fill;
  /**
   * Per-leaf compositing: "normal" (default, premultiplied over) or "lighter"
   * (additive in linear light, needs the "blend-lighter" capability). Leaves only.
   */
  blend?: BlendMode;
  /**
   * Gaussian blur sigma in design px (0 to 128, default none). Applied before `clip`.
   * Needs the "blur" capability. Rect, circle, path and svg leaves only.
   */
  blur?: number;
  /**
   * Drop shadow drawn behind the leaf from its own alpha. Needs the "shadows"
   * capability. Rect, circle and path leaves only.
   */
  shadow?: LeafShadow;
  [key: string]: unknown;
}
export type BlendMode = "normal" | "lighter";
export function text(
  value: string,
  x: number,
  y: number,
  props?: TextProps,
): Node;
export function image(
  src: string,
  x: number,
  y: number,
  width: number,
  height: number,
  props?: Record<string, unknown>,
): Node;
export function path(
  commands: Array<Array<string | number>>,
  props?: ShapeProps,
): Node;
export function video(
  src: string,
  x: number,
  y: number,
  width: number,
  height: number,
  props?: Record<string, unknown>,
): Node;
/** Rounded-rect backdrop blur region in design px (`radius` defaults to 0). */
export interface BackdropBlurParams {
  sigma: number;
  x: number;
  y: number;
  width: number;
  height: number;
  radius?: number;
}
export function svg(
  markup: string,
  props?: {
    grain?: {
      seed: number;
      opacity?: number;
      width?: number;
      height?: number;
      frame?: number;
    };
    /** Gaussian blur sigma in design px (0 to 128), applied to the rasterised document. Needs the "blur" capability. */
    blur?: number;
    /**
     * Leaf-local backdrop blur (needs "backdrop-blur"): blur this leaf's own
     * raster inside the rect, then draw `backdropMarkup` over it. Must be set
     * together with `backdropMarkup`, on svg leaves only.
     */
    backdropBlur?: BackdropBlurParams;
    backdropMarkup?: string;
    /**
     * Compositor backdrop blur (needs "compositor-backdrop-blur"): blur what
     * earlier leaves composited into the target inside the rect, just before
     * this leaf draws over it. Svg leaves only; cannot combine with
     * `backdropBlur`/`backdropMarkup`.
     */
    compositorBackdropBlur?: BackdropBlurParams;
    [key: string]: unknown;
  },
): Node;
export const camera: typeof group;
export function clamp(x: number, a?: number, b?: number): number;
export function lerp(a: number, b: number, t: number): number;
export const ease: Record<string, (time: number) => number>;
export function rng(seed: number): () => number;
export function sourceTime(
  t: number,
  options: { trim?: number; rate?: number; duration?: number; loop?: boolean },
): number;
export function applyNarration(film: Film, timing?: unknown): Film;
export const API_VERSION: string;
export function extensionRegistry(): {
  register(
    kind: string,
    name: string,
    provider: {
      apiVersion: string;
      capabilities?: string[];
      [key: string]: unknown;
    },
  ): void;
  get(kind: string, name: string): unknown;
  capabilities(): Array<{
    id: string;
    apiVersion: string;
    capabilities: string[];
  }>;
};
