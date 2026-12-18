# Engine contracts, version 0.1.0

## Authoring and compatibility

Manifest `schemaVersion` is 1; SDK and provider APIs are 0.1.0. Unsupported versions fail before execution. TypeScript is transpiled and bundled by esbuild; QuickJS receives JavaScript. Native host APIs do not provide DOM, Canvas, or Node globals. Projects and scenes declare `browser-only`, `portable`, or `native-only`, with required capabilities. Inspection reports backend-specific reasons.

New scenes declare imported code, assets, configuration, audio, fonts, generated media and producer versions in `dependencies`. Unknown legacy dependencies invalidate the whole film. Cache schema 1 includes engine, backend and runtime versions, source/dependency hashes, seed, timeline range, design/output sizes, effects, colour conversion and encoder settings. Temporary files are never cache hits.

## Media clock

Presentation timestamps are authoritative. Export derives timestamps from frame index and a rational rate; audio is sample-based. Narration, captions and embedded media consume timeline timestamps. Playback reads the audio clock when available and a monotonic clock otherwise. Arrival of a frame never changes the timeline.

## Frame descriptor 1

Canonical CPU data is top-left, row-major, interleaved little-endian RGBA16F. Stride is `width * 8`. RGB uses linear light, BT.709/sRGB primaries, full range and premultiplied alpha. Source 8-bit precision is recorded and never described as restored by up-conversion. Frame storage must carry timestamps, dimensions, colour, alpha, strides, ownership and synchronization. GPU padding must be removed at readback.

The browser adapter preserves legacy browser composition and normalizes captured output at the Rust boundary. Encoding accepts already-flattened frames. Working RGB is converted from linear light to sRGB-encoded SDR for the 16-bit PPM handoff, then only primaries, matrix (RGB full to YUV 709 limited) and range are converted. Transfer values are preserved rather than re-encoded onto the BT.709 OETF, so a player that passes bt709 through shows the authored appearance instead of lifted shadows. H.264 is 8-bit 4:2:0; AV1/H.265 are 10-bit 4:2:0. Integer conversion uses error-diffusion dither. Primaries, transfer, matrix and range tags are verified after decoding.

### SDR transfer decision

Decision: preserve the sRGB transfer values. The encode filter uses equal `transferin=709` and `transfer=709` values, which makes the transfer step an identity while zscale still converts primaries, matrix and range and still retags the stream as bt709. This was implemented for LUCENT-12 in PR 21 (commit a2f93ab) and is recorded here to close the open decision from LUCENT-4.

Evidence: re-encoding the sRGB values onto the BT.709 OETF is an sRGB to BT.1886 appearance conversion. It is undone only by a colour managed player that decodes bt709 with a gamma 2.4 curve and re-encodes for its display. Players that pass bt709 SDR through, including browsers, YouTube and most desktop players named in the measurements, never undo it. Measured through the real render path, the old filter decoded a navy sample 11 levels brighter than the still and held RGB PSNR near 27 dB, while the preserving filter decoded within about 1 level at 48.2 dB. The stream therefore deliberately carries sRGB encoded values under bt709 tags.

No transfer option is offered in 0.1.0. Adding one would need a named colour managed deliverable target and its own measured round trip. Until such a target exists, a strict BT.1886 player will apply a small difference to these files, and that residual is accepted rather than hidden. Changing the default back on a guess would reintroduce the measured shadow lift on the known playback targets.

GPU bypasses require demonstrated equivalent colour and precision, explicit resource ownership and completion synchronization. Untested surface interop is unavailable. HDR/wide-gamut export is outside version 0.1.0; do not silently interpret such material as SDR.

## Typography and determinism

Portable projects embed font files with family, weight and style. Missing files or undeclared font families fail. System fallback is not a deterministic export contract. Line wrapping, direction, size, line height, alignment, kerning and letter spacing are explicit scene properties. Direct text leaves take `letterSpacing` (design px after every character, default 0) and need the `text-letter-spacing` native capability when it is non-zero. Legacy browser adapters retain their original typography. Native shaping uses pinned Cosmic Text.

Frame-level bloom is declared on the film as `bloom: { threshold?, strength?, radius? }` and requires the `frame-bloom` capability. It applies once after all scene layers have been composited, in the linear-light RGBA frame, before frame post effects, before frame grain and before sRGB encoding. A smoothstep luminance knee (threshold default 0.75 in [0, 1]) forms the bright pass, which is box averaged to quarter resolution, blurred with a separable Gaussian (radius is sigma in output pixels, default 16 in [0, 64], applied at quarter resolution with edge replication), bilinearly upsampled, and added at strength (default 0.6 in [0, 4]). Alpha is unchanged, values are not clamped in the working frame, and strength zero is a pixel-identical bypass after validation. See docs/native-bloom.md.

Frame-level post effects are declared on the film as `post: { vignette?, chromaticAberration? }` and require the `frame-post` capability. They apply once after all scene layers have been composited, in the linear-light RGBA frame, after bloom, before sRGB encoding and before frame grain. Chromatic aberration runs first, then vignette. Aberration amount is in output pixels (default 4, range 0 to 64) and scales with normalized center distance squared; red samples along the radial offset and blue against it, with nearest texel edge clamping. Vignette strength (default 0.4, range [0, 1]) mixes toward its `#rrggbb` color (default black) by a smoothstep from `start` (default 0.55, range [0, 1)) to the corner distance. Alpha is unchanged by both effects, and zero amount or strength is a pixel-identical bypass for that effect. Unknown post keys are rejected on both backends. See docs/native-frame-post.md.

Frame post order is bloom first, then frame post, then frame grain. Bloom is additive glow computed on the composited high dynamic range frame. Vignette and chromatic aberration then apply to the final image including the bloom, so aberration fringing and vignette falloff affect the glow like any other light. Grain remains last and is unchanged. A zero strength bloom, zero aberration amount and zero vignette strength each keep their exact bypass behaviour in this order on both backends.

Frame-level grain is declared on the film as `grain: { seed, opacity?, width?, height? }` and requires the native `frame-grain` capability for portable native rendering. Grain is applied once after all scene layers have been composited, in the linear-light RGB frame, before sRGB encoding. Defaults are opacity 0.055 and a 320x180 nearest-scaled noise field. Noise byte `i` is `((i + seed + frameIndex) * 0x9e3779b1) >>> 24` using 32-bit wrapping arithmetic; the output frame index is `floor(timestampSeconds * outputFps + 1e-9)`. Thus rerendering the same output frame, including out-of-order seeks, yields identical pixels. Opacity zero disables the effect entirely and is a pixel-identical bypass. Noise dimensions must be positive integers no greater than 4096 each and 1,048,576 total cells; opacity is finite and in [0,1].

Within pinned software, assets, fonts, seeds and environment, arbitrary seeking must reproduce scene state. Backend rasterization differences are measured; cross-backend bit identity is not promised. Software Chromium can change a few text-edge samples during glyph-cache warmup; verification records both exact equality and maximum per-channel error, and this must be resolved or explicitly reported rather than hidden.

## Recovery and resources

Chunks are checksum-validated and decoded before reuse. Interrupted chunks remain temporary. A final file is atomically promoted only after verification, so failures do not replace existing deliverables. Renderer/encoder failure cancels dependent work; cancellation terminates owned children. Disk space is checked before frame capture. Job and CPU/GPU leases account across processes.

TTS uses SQLite transactions, project/model quota scopes, rolling minute limits and Pacific daily resets. Requests are reserved before sending; uncertain or failed requests conservatively consume budget. Key rotation uses eligible quota groups and does not reset a shared-project quota. Keys are never written to scripts, logs, cache or the ledger. Generation requires an explicit request budget; the default performs no network requests.

## Performance

Render factor is export wall seconds divided by media seconds, labelled `Nx realtime` (smaller is faster). Report total export FPS and steady-state throughput alongside overlapping stage timings. `bench --json` uses schema 1 and includes runtime/hardware, scene IDs, resolution, frame count/rate, memory and observed acceleration. Unknown acceleration remains unknown.

The 20% promotion threshold applies to repeated, equivalent end-to-end exports including required deliverables and correctness checks. A faster isolated screenshot operation is insufficient. CEF and WebCodecs paths remain experimental until that gate passes.

### Reviewed legacy reference difference

At 640x360, the educational film's `c9_smooth` and `c12_nan` samples each differ from the original HUD in 46 pixels bounded by x436..621, y15..38. Maximum channel error is 5/255, frame RMSE is about 0.012. The differences are confined to HUD compositing/text edges and were visually inspected. The generic reference tolerance remains RMSE 0.2 and maximum channel error 4; this narrowly recorded exception does not widen other fixture limits. All other tested scene midpoints match the reference exactly.
