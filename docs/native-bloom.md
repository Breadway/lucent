# Frame bloom post effect

A film may declare `bloom: { threshold?, strength?, radius? }`. Scenes in such a
film require the `frame-bloom` capability, which the SDK adds automatically.
Bloom runs once on the composited frame, after every scene layer, in linear
light, before frame post, before frame grain and before sRGB encoding. It is a
fullscreen post stage built from the existing pieces: the bright pass is a
threshold, the blur is the same separable Gaussian as per-leaf blur, and the
composite is additive (the `lighter` blend arithmetic) over the frame.

Overall frame stage order is bloom first, then frame post, then grain. Bloom
is additive glow computed on the composited high dynamic range frame. Frame
post then applies to the final image including the bloom, so aberration
fringing and vignette falloff affect the glow like any other light. Grain
remains last. Zero strength bloom keeps its exact bypass behaviour in this
order on both backends.

## Parameters

- `threshold`: luminance knee in [0, 1], default 0.75. Luminance is
  `0.2126 R + 0.7152 G + 0.0722 B` in linear light. The bright pass factor is a
  smoothstep from the threshold to 1, so pixels at or below the threshold
  contribute nothing and pixels at luminance 1 contribute fully. At threshold
  1 only luminance at or above 1 contributes.
- `strength`: additive multiplier in [0, 4], default 0.6. Zero is a
  pixel-identical bypass after validation.
- `radius`: Gaussian sigma in output pixels, in [0, 64], default 16. The blur
  runs at quarter resolution (one padded quarter texel per 4 by 4 output
  block), so the effective sigma there is `radius / 4`. Radius 0 still spreads
  light by the downsample and upsample alone.

## Pipeline

1. Bright pass at full resolution, box averaged into the quarter resolution
   buffer. Partial blocks at the right and bottom edges average over the
   pixels that exist.
2. Separable Gaussian blur of the quarter buffer with edge replication.
   Support is `ceil(3 sigma)` quarter texels. Kernel weights are normalized.
   Total work is bounded by the same 8e9 channel tap limit as leaf blur.
3. Bilinear upsample to full resolution.
4. Additive composite: output RGB gains `strength` times the upsampled blur.
   Alpha is unchanged and values are not clamped in the working frame;
   encoding clamps later.

The browser compositor mirrors the same stages in WebGL (bright downsample,
horizontal and vertical blur passes, additive composite) and in its CPU
fallback. Native and browser are compared with a bounded per-channel error in
the fixtures, because bilinear texel alignment can differ by a sample at
edges.

## Validation

Unknown keys are rejected. Threshold must be in [0, 1], strength in [0, 4],
and radius in [0, 64], all finite numbers when present. The SDK, the browser
compositor and the native renderer apply the same limits and reject with
`Invalid frame bloom parameters` before any pixels change.

## Verification

Rust unit tests in `src/native.rs` cover the identity bypass, halo spread from
a bright pixel with a dark far field, threshold suppression on a mid grey
frame, and hostile parameter rejection.

`tests/bloom.test.mjs` (requires `FILM_NATIVE=1`) renders fixture films
through both backends. It checks the zero strength bypass byte identity,
halo presence outside a bright rect with a dark far field, center brightening,
threshold suppression, determinism across seeks, bounded native to browser
error, and SDK rejection of hostile values.

Run with `FILM_NATIVE=1 node --test tests/bloom.test.mjs`.
