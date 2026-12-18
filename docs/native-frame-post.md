# Frame post stack: vignette and chromatic aberration

A film may declare `post` with `vignette` and/or `chromaticAberration`. Scenes in
such a film require the `frame-post` capability, which the SDK adds automatically.
The post stack runs once on the composited frame, after every scene layer and
after bloom, in linear light, before frame grain and before sRGB encoding. It
is a fullscreen stage: it never enters the per-leaf region path, so leaf
bounding boxes and the region bounded raster work are unaffected.

Overall frame stage order is bloom first, then frame post, then grain. Bloom
is additive glow computed on the composited high dynamic range frame. This
stack then applies to the final image including the bloom, so aberration
fringing and vignette falloff affect the glow like any other light. Grain
remains last. Order inside this stack: chromatic aberration first, then
vignette. Zero amount and zero strength keep their exact bypass behaviour in
this order on both backends.

## Vignette

`vignette: { strength?, start?, color? }` with defaults strength 0.4, start 0.55
and color `#000000`. Distance is measured from the frame center in texel space
and normalized so a corner texel is near 1. The mix factor is `strength` times a
smoothstep from `start` to 1 over that distance. The pixel color mixes toward
the vignette color, converted to linear light and scaled by the pixel alpha, so
the premultiplied invariant holds. Alpha is unchanged. Strength 0 is a
pixel-identical bypass.

## Chromatic aberration

`chromaticAberration: { amount? }` with default amount 4, range 0 to 64 output
pixels. Red is sampled at the pixel plus a radial offset and blue at the pixel
minus that offset, where the offset magnitude is `amount` times distance
squared and distance is the normalized center distance above. Green is sampled
at the pixel itself. Sampling is nearest texel with edge clamping on both
backends. Amount 0 is a pixel-identical bypass.

## Validation

Unknown keys at any level are rejected. Vignette strength must be in [0, 1],
start in [0, 1), and color must be a `#rrggbb` string. Aberration amount must be
finite and in [0, 64]. The SDK, the browser compositor and the native renderer
apply the same limits and reject with `Invalid frame post parameters` before any
pixels change.

## Verification

Rust unit tests in `src/native.rs` cover the identity bypass, corner darkening
with an unchanged center, opposite red and blue sampling across an off-center
edge, and rejection of hostile parameters.

`tests/frame-post.test.mjs` (requires `FILM_NATIVE=1`) renders fixture films
through both backends. It checks that zero post parameters are byte-identical to
no post, that vignette darkens corners while leaving the center, that aberration
separates red and blue at an off-center edge, that native and browser agree
within a bounded per-channel error, that rerenders are deterministic across
seeks, and that hostile values are rejected by the SDK.

Run with `FILM_NATIVE=1 node --test tests/frame-post.test.mjs`.
