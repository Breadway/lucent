# Per-leaf Gaussian blur, shadows and feathered clips

A `rect`, `circle` or `path` leaf may set `blur` to a Gaussian sigma in design px. It needs the
`blur` capability. `blur` is `0` to `128`; absent, `null` or `0` is no blur and renders exactly
as before.

Phase 2 adds two props on the same leaves and clip nodes:

- `shadow: { color?, blur?, offsetX?, offsetY? }` on rect, circle and path leaves, needing the
  `shadows` capability. Default color is `#000000`, default blur sigma is 0, offsets default
  to 0 design px.
- `clipFeather` on any node that also sets `clip`, needing the `clip-feather` capability.
  It is a Gaussian sigma in design px, `0` to `128`; absent, `null` or `0` keeps the sharp clip.

## Scope

- Per-leaf blur covers rect, circle and filled or stroked path leaves, plus `svg` leaves
  (added for LUCENT-10, below).
- Rejected with an explicit error, never dropped silently: `blur` or `shadow` on `group`,
  `camera`, `shader`, `text`, `image` and `video` nodes, on both backends.
  `clipFeather` without a `clip` on the same node is rejected on both backends.
- Blur on groups remains open and is not part of this change.

## SVG leaf blur and scene-wide blur (LUCENT-10)

An `svg` leaf may set `blur` (same sigma limits, same `blur` capability). The whole
document is rasterised first, then blurred in device space with sigma scaled by the
leaf transform stretch, exactly as the rect/circle/path path scales its sigma. This
exists so a scene-wide blur (an Astra transition blurs a whole scene) can be expressed
as a leaf property instead of an `feGaussianBlur` filter inside the SVG markup: resvg
filtering a frame-sized group cost roughly 0.2-0.6 s extra per transition frame at
1080p on the measured host, while the native pass below costs about 20 ms.

The pass is sized by the surface, not the sigma:

- Device sigma below 0.4 px reads as no blur.
- From 0.4 to about 1.2 px, three sliding box passes at full resolution (variance
  matched, as above).
- Above that, the surface is box-downscaled by a factor chosen to bring the reduced
  sigma to roughly 1.5 px or less (factor capped at 8), blurred with an exact
  separable Gaussian kernel at the reduced resolution (a handful of taps), and
  bilinearly upscaled. The reduced sigma is variance-compensated for the resize
  kernels themselves (downscale box variance 1/12 and tent variance 1/6 in reduced
  units), so the effective full-resolution sigma matches the requested one. An exact
  kernel at the reduced resolution keeps the kernel shape honest: box passes there
  leave a platykurtic kernel that dissolves thin strokes far more than a true
  Gaussian of the same variance. Premultiplied throughout, transparent outside,
  colour channels clamped to alpha on output.

Kernel shape versus resvg's filter: resvg implements `feGaussianBlur` as five box
passes. At the same nominal sigma the two kernels have the same variance but different
kurtosis, so they differ on edges and thin strokes (measured mean channel error about
5/255 on a 640x360 pattern at sigma 5, about 10.5/255 on a 128x72 edge-dense pattern
at sigma 4, maxima near 55-65). Spot checks against the analytic Gaussian profile
favour the leaf pass: across a straight edge at sigma 5 the leaf pass lands within
1-2 levels of the true Gaussian CDF tail where the resvg filter is about 8 levels
heavy, and the leaf kernel measures sigma 4.8 from its edge slope against the
filter's wider, flatter profile. In other words the leaf blur is closer to what a
browser's `filter: blur()` produces than the resvg filter it replaces.

End to end on Astra Film 2 (`edu-native`, 1920x1080, transition frames at five scene
boundaries spread over the film, median of three captures each):

| frame kind | before (resvg filter) | after (svg leaf blur) |
| --- | --- | --- |
| transition (median of 5) | 359 ms | 174 ms |
| chapter card transition | 648 ms | 150 ms |
| steady (median of 5, no scene blur) | 128 ms | 124 ms |

Steady frames are bit-identical to the pre-change render (the Astra stage only splits
documents when a scene is actually blurred); transition frames differ by the kernel
shape above plus per-part grain ordering, mean absolute error 2-8.5/255 on the sampled
transition frames against the old render.

## Semantics

- Blur runs before the leaf's `clip`, as CSS and canvas filters order them, so a clip edge
  stays sharp and cuts the blurred halo.
- Support radius is `ceil(3 * sigma * s)` device px, where `s` is the largest axis stretch of the
  leaf's transform. The output region is the leaf's padded bounds grown by that radius and clamped
  to the frame. The source raster is the padded leaf bounds grown by the same radius and clamped
  to the frame, so offscreen leaves cost only their visible part.
- The kernel is normalised Gaussian. Intermediate and output values are premultiplied 8-bit. Each
  output channel is clamped to alpha, so the premultiplied invariant holds.
- Work is bounded per leaf: `(out*src + out*out) * taps * 4 <= 8e9`. Radius is limited to
  512 px. Violations fail with an error naming the limit.

## Drop shadows

- The shadow silhouette is the leaf's own rastered alpha (so fill, gradient and stroke alpha
  carry into it), shifted by the offset rounded to device pixels, blurred with the shadow
  sigma, tinted with the shadow color in premultiplied sRGB, then composited behind the leaf
  in the same scratch region. The leaf is drawn over it, so shadow pixels under an opaque
  leaf stay hidden.
- The shadow output region is the leaf source box shifted by the offset and grown by the blur
  radius, clamped to the frame, the same padding rule as blur. Work is bounded by the same
  tap limit. Specifying shadow does not change the default path: leaves without `shadow` are
  untouched.
- Ordering with the other leaf effects: the clip mask applies to leaf and shadow together,
  after the shadow blur (and after the leaf blur when both are set). The leaf `blur` sigma
  does not blur the shadow; the shadow has its own sigma. Leaf `blend` and `opacity` apply to
  the combined leaf and shadow, since both composite in one scratch pass. On the browser
  backend the canvas shadow properties provide the reference, bounded by the same tolerance
  as blur.

## Feathered clips

- `clipFeather` blurs the alpha edge of that node's clip rect. The feathered mask is built
  for the rect first and then multiplied into any enclosing mask, so an enclosing feathered
  edge is not blurred twice. Mask propagation to children is unchanged.
- Only pixels within the blur radius of the rect edge can change. Native feathers inside the
  transformed rect bounds grown by the radius, clamped to the frame, and renormalizes kernel
  weights at frame edges so a rect extending offscreen keeps full alpha on visible texels.
  Radius and total work limits match blur.

## Validation

Native and browser reject non-number, negative, non-finite and above-128 blur and
`clipFeather` values before allocation, unknown shadow keys, malformed shadow colors, and
shadow offsets that are non-finite or larger than 4096 design px.

## Performance (measured, not a budget)

Release binaries, AMD Radeon 860M (RADV), one 600x400 white rect in the frame. Timed with a
short script outside the repository, calling `openNative` and `capture` directly. Median of 9 warm frames (first frame of each of 3 runs discarded).

| size      | scene   | binary        | median ms |
| --------- | ------- | ------------- | --------- |
| 1920x1080 | plain   | base (pre)    | 48        |
| 1920x1080 | plain   | head          | 48        |
| 1920x1080 | blur 4  | head          | 132       |
| 3840x2160 | plain   | base (pre)    | 159       |
| 3840x2160 | plain   | head          | 155       |
| 3840x2160 | blur 4  | head          | 214       |

Default path (no `blur` key) shows no measurable change at either size. A sigma-4 blur on one
600x400 leaf adds about 84 ms at 1080p and about 59 ms at 4K. These numbers are for one leaf on
a near-empty frame. A real scene with many blurred leaves will be slower in proportion. This is
the CPU separable path. A GPU separable pass is not measured yet and is a candidate for a later
phase if many blurred leaves are needed.

## Verification

`tests/blur.test.mjs` (requires `FILM_NATIVE=1`, and `LUCENT_BASE_BIN` for the default-path
comparison):

- symmetric edge softening and outer falloff
- halo extends beyond the leaf; clip cuts after blur
- offscreen leaf keeps its visible interior and halo
- default and `blur: 0` are byte-identical to the pre-change binary
- group, text, image and video rejection on both backends
- hostile values rejected before rendering
- svg leaf blur softens its document and tracks the in-markup filter within the
  bounds above; blur 0/absent on an svg leaf is byte-identical, hostile values rejected
- native and browser agree within a bounded per-channel error
- shadow offset, soft edge and clip ordering; shadow on circle and stroked path leaves
- feathered clip falloff with sharp interior and clear exterior, on leaf and group clips
- shadow and clipFeather rejection tables on both backends

Run with `LUCENT_VERIFY_BBOX=1` as well, which checks that no pixel lands outside its region.
