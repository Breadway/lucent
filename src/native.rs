mod gradient;
use crate::svg::{self, FontDb, Svg};
use anyhow::{bail, Context as _, Result};
use cosmic_text::{Attrs, Buffer, Color, Family, FontSystem, Metrics, Shaping, SwashCache};
use futures_lite::future::block_on;
use half::f16;
use resvg::tiny_skia as sk;
use rquickjs::{Context, Runtime};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    env, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant},
};
use tiny_skia::{FillRule, Mask, Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

const SHADER: &str = r#"
@group(0) @binding(0) var picture: texture_2d<f32>;
@group(0) @binding(1) var<uniform> params: Params;
struct Params { opacity: f32, _pad0: f32, _pad1: f32, _pad2: f32 };
struct Output { @builtin(position) position: vec4<f32> };
@vertex fn vs(@builtin(vertex_index) id: u32) -> Output {
 var p=array<vec2<f32>,3>(vec2(-1.,-1.),vec2(3.,-1.),vec2(-1.,3.));
 var o: Output; o.position=vec4(p[id],0.,1.); return o;
}
fn to_linear(c: f32) -> f32 {
 return select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
}
@fragment fn fs(in: Output)->@location(0) vec4<f32> {
 let texel=textureLoad(picture,vec2<i32>(in.position.xy),0);
 let a=texel.a;
 if (a <= 0.0) { return vec4<f32>(0.0); }
 // Unpremultiply in sRGB (as the old CPU table did), linearise, re-premultiply.
 let srgb=min(texel.rgb / a, vec3<f32>(1.0));
 let lin=vec3<f32>(to_linear(srgb.r), to_linear(srgb.g), to_linear(srgb.b));
 let ao=a * params.opacity;
 return vec4<f32>(lin * ao, ao);
}
"#;
/// Preview presentation: encode the linear working target to sRGB8 through
/// the exact CPU transfer table (uploaded once as a 256x256 LUT indexed by
/// f16 bit pattern; pack2x16float recovers the bits with the same
/// round-to-nearest-even as the CPU half conversion). Bit-identical to the
/// CPU LUT walk.
const POST_SHADER: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;
@group(0) @binding(1) var lut: texture_2d<u32>;
struct Output { @builtin(position) position: vec4<f32> };
@vertex fn vs(@builtin(vertex_index) id: u32) -> Output {
 var p=array<vec2<f32>,3>(vec2(-1.,-1.),vec2(3.,-1.),vec2(-1.,3.));
 var o: Output; o.position=vec4(p[id],0.,1.); return o;
}
fn encode(v: f32) -> f32 {
 let bits = pack2x16float(vec2<f32>(v, 0.0)) & 0xffffu;
 return f32(textureLoad(lut, vec2<u32>(bits & 255u, bits >> 8u), 0).x >> 8u) / 255.0;
}
@fragment fn fs(in: Output)->@location(0) vec4<f32> {
 let px=textureLoad(src,vec2<i32>(in.position.xy),0);
 return vec4<f32>(encode(px.r), encode(px.g), encode(px.b), 1.0);
}
"#;
/// Compositor backdrop writeback (LUCENT-47): mix the blurred crop (binding 1,
/// premultiplied sRGB8 uploaded into the blit source texture) over the original
/// target crop (binding 0, an Rgba16Float copy of the target region taken before
/// the blur) by the rounded-rect coverage at each texel. Coverage zero returns
/// the original texel exactly, so pixels outside the rounded rect are untouched
/// bit for bit; the pass is scissored to the padded crop, so cost tracks the
/// backdrop region, not the frame. All rect values are device px.
const BACKDROP_SHADER: &str = r#"
@group(0) @binding(0) var orig: texture_2d<f32>;
@group(0) @binding(1) var blurred: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: Params;
struct Params { origin_x: f32, origin_y: f32, rect_x: f32, rect_y: f32, rect_w: f32, rect_h: f32, radius: f32, _pad: f32 };
struct Output { @builtin(position) position: vec4<f32> };
@vertex fn vs(@builtin(vertex_index) id: u32) -> Output {
 var p=array<vec2<f32>,3>(vec2(-1.,-1.),vec2(3.,-1.),vec2(-1.,3.));
 var o: Output; o.position=vec4(p[id],0.,1.); return o;
}
fn to_linear(c: f32) -> f32 {
 return select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
}
@fragment fn fs(in: Output)->@location(0) vec4<f32> {
 let local = vec2<i32>(in.position.xy) - vec2<i32>(i32(params.origin_x), i32(params.origin_y));
 let o = textureLoad(orig, local, 0);
 let centre = vec2<f32>(params.rect_x + params.rect_w * 0.5, params.rect_y + params.rect_h * 0.5);
 let bb = max(vec2<f32>(params.rect_w * 0.5, params.rect_h * 0.5) - vec2<f32>(params.radius), vec2<f32>(0.0));
 let q = abs(in.position.xy + vec2<f32>(0.5) - centre) - bb;
 let sdf = length(max(q, vec2<f32>(0.0))) + min(max(q.x, q.y), 0.0) - params.radius;
 let cov = clamp(0.5 - sdf, 0.0, 1.0);
 if (cov <= 0.0) { return o; }
 let b = textureLoad(blurred, vec2<i32>(in.position.xy), 0);
 var bl = vec4<f32>(0.0);
 if (b.a > 0.0) {
  let srgb = min(b.rgb / b.a, vec3<f32>(1.0));
  let lin = vec3<f32>(to_linear(srgb.r), to_linear(srgb.g), to_linear(srgb.b));
  bl = vec4<f32>(lin * b.a, b.a);
 }
 if (cov >= 1.0) { return bl; }
 return mix(o, bl, cov);
}
"#;
fn v(n: &Value, key: &str, default: f32) -> f32 {
    n[key].as_f64().map(|x| x as f32).unwrap_or(default)
}
fn color(s: &str) -> Result<[u8; 4]> {
    let s = s
        .strip_prefix('#')
        .context("Use #RRGGBB or #RRGGBBAA colours")?;
    if s.len() != 6 && s.len() != 8 {
        bail!("Invalid colour {s}");
    }
    let mut a = [0, 0, 0, 255];
    for i in 0..s.len() / 2 {
        a[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)?;
    }
    Ok(a)
}
fn linear(s: f32) -> f32 {
    if s <= 0.04045 {
        s / 12.92
    } else {
        ((s + 0.055) / 1.055).powf(2.4)
    }
}
fn encoded(l: f32) -> f32 {
    let l = l.clamp(0., 1.);
    if l <= 0.0031308 {
        12.92 * l
    } else {
        1.055 * l.powf(1. / 2.4) - 0.055
    }
}
/// Convert linear premultiplied f16 RGBA bytes (the working target's layout)
/// to premultiplied sRGB8, the domain `blur_rgba8` and the leaf raster work
/// in: unpremultiply in linear light, encode, re-premultiply by alpha. Alpha
/// above 1 clamps to 1; colour above alpha (only reachable through additive
/// leaves) clamps to fully saturated at that alpha, as the blit shader does.
/// Fully transparent texels become all-zero, matching a cleared pixmap.
fn linear_premult_to_srgb8(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for px in bytes.chunks_exact(8) {
        let a = f16::from_le_bytes([px[6], px[7]]).to_f32().clamp(0., 1.);
        let a8 = (a * 255.).round() as u8;
        for c in 0..3 {
            let lin = f16::from_le_bytes([px[c * 2], px[c * 2 + 1]]).to_f32();
            let byte = if a <= 0. {
                0
            } else {
                let straight = encoded((lin / a).clamp(0., 1.));
                (straight * a * 255.).round().clamp(0., 255.) as u8
            };
            out.push(byte);
        }
        out.push(a8);
    }
    out
}
fn safe_asset(root: &Path, file: &str) -> Result<PathBuf> {
    let p = root.join(file).canonicalize()?;
    if !p.starts_with(root) {
        bail!("Asset escapes project: {file}");
    }
    Ok(p)
}
/// Decode-once helper: premultiplied tiny-skia surface from an sRGB RGBA8 image.
/// The source surface never depends on per-frame transforms, so still images
/// are decoded and premultiplied once and reused for every frame.
fn rgba_to_pixmap(image: image::RgbaImage) -> Result<Pixmap> {
    let (w, h) = image.dimensions();
    let mut src = Pixmap::new(w, h).context("image allocation")?;
    for (dst, p) in src.pixels_mut().iter_mut().zip(image.pixels()) {
        *dst = tiny_skia::Color::from_rgba8(p[0], p[1], p[2], p[3])
            .premultiply()
            .to_color_u8();
    }
    Ok(src)
}
/// A short constant-frame-rate clip, fully decoded at first use so every
/// presentation timestamp is an index lookup instead of an ffmpeg spawn.
/// Selection matches `-ss` accurate-seek semantics: the first frame covering
/// the timestamp, verified pixel-identical on the conformance clip.
struct Clip {
    fps: f64,
    frames: Vec<Arc<Pixmap>>,
}
/// (width, height, fps, frame count) for clips worth pre-decoding: short,
/// constant-frame-rate and small enough to hold in RAM. Anything else bails
/// and the caller keeps per-timestamp seeks.
fn ffprobe_clip(source: &Path) -> Result<(u32, u32, f64, usize)> {
    let out = std::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height,avg_frame_rate,r_frame_rate,duration,nb_frames",
            "-of",
            "default=noprint_wrappers=1",
        ])
        .arg(source)
        .output()?;
    if !out.status.success() {
        bail!("ffprobe failed for {}", source.display());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let get = |key: &str| -> Result<&str> {
        text.lines()
            .find_map(|l| l.strip_prefix(&format!("{key}=")))
            .context(format!("ffprobe has no {key}"))
    };
    let frac = |s: &str| -> Result<f64> {
        if let Some((a, b)) = s.split_once('/') {
            let (a, b): (f64, f64) = (a.parse()?, b.parse()?);
            if b == 0. {
                bail!("Bad frame rate {s}");
            }
            Ok(a / b)
        } else {
            Ok(s.parse()?)
        }
    };
    let (w, h): (u32, u32) = (get("width")?.parse()?, get("height")?.parse()?);
    let (avg, r) = (frac(get("avg_frame_rate")?)?, frac(get("r_frame_rate")?)?);
    let (dur, n): (f64, usize) = (get("duration")?.parse()?, get("nb_frames")?.parse()?);
    if !(w > 0 && h > 0) || !avg.is_finite() || avg <= 0. || !dur.is_finite() || dur <= 0. {
        bail!("Unusable clip metadata");
    }
    if (r - avg).abs() > 1e-6
        || dur > 10.
        || (n as f64 - dur * avg).abs() > 2f64.max(0.02 * dur * avg)
    {
        bail!("Clip is long or variable-frame-rate; seeking per timestamp");
    }
    if (w as u64) * (h as u64) * (n as u64) > 32_000_000 {
        bail!("Clip too large to pre-decode");
    }
    Ok((w, h, avg, n))
}
fn load_clip(source: &Path) -> Result<Clip> {
    let (w, h, fps, n) = ffprobe_clip(source)?;
    let out = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(source)
        .args(["-f", "rawvideo", "-pix_fmt", "rgba", "-"])
        .output()?;
    if !out.status.success() {
        bail!("Clip decode failed for {}", source.display());
    }
    let frame = (w as usize) * (h as usize) * 4;
    if out.stdout.len() != frame * n {
        bail!("Clip decode produced an unexpected frame count");
    }
    let mut frames = Vec::with_capacity(n);
    for bytes in out.stdout.chunks_exact(frame) {
        let image =
            image::RgbaImage::from_raw(w, h, bytes.to_vec()).context("clip frame")?;
        frames.push(Arc::new(rgba_to_pixmap(image)?));
    }
    if frames.is_empty() {
        bail!("Clip has no frames");
    }
    Ok(Clip { fps, frames })
}
/// Opt-in per-stage timing (set LUCENT_PROFILE=1); totals print to stderr after every frame.
#[derive(Default)]
struct Profile {
    enabled: bool,
    stages: Vec<(&'static str, Duration, u32)>,
}
impl Profile {
    fn add(&mut self, stage: &'static str, since: Instant) {
        if !self.enabled {
            return;
        }
        let elapsed = since.elapsed();
        match self.stages.iter_mut().find(|s| s.0 == stage) {
            Some(s) => {
                s.1 += elapsed;
                s.2 += 1;
            }
            None => self.stages.push((stage, elapsed, 1)),
        }
    }
    fn flush(&mut self) {
        if self.enabled {
            let line: Vec<String> = self
                .stages
                .drain(..)
                .map(|(n, d, c)| format!("{n}={:.1}ms/{c}", d.as_secs_f64() * 1e3))
                .collect();
            eprintln!("profile {}", line.join(" "));
        }
    }
}
const SYNC_EVERY: u32 = 32;
/// Pixel region (left, top, right, bottom), right/bottom exclusive.
type Region = (u32, u32, u32, u32);
/// Conservative pixel region covering `bounds` (already in target space), padded for
/// anti-aliasing, clamped to the frame. None when it lies entirely outside.
fn region_of(bounds: Rect, pad: f32, width: u32, height: u32) -> Option<Region> {
    let clamp = |v: f32, max: u32| v.clamp(0., max as f32) as u32;
    let left = clamp((bounds.left() - pad).floor(), width);
    let top = clamp((bounds.top() - pad).floor(), height);
    let right = clamp((bounds.right() + pad).ceil(), width);
    let bottom = clamp((bounds.bottom() + pad).ceil(), height);
    (right > left && bottom > top).then_some((left, top, right, bottom))
}
/// Union of two regions.
fn union(a: Option<Region>, b: Option<Region>) -> Option<Region> {
    match (a, b) {
        (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3))),
        (a, b) => a.or(b),
    }
}
/// LUCENT_VERIFY_BBOX: every non-transparent pixel must lie inside the computed region.
fn check_region(pix: &Pixmap, region: Region, kind: &str) -> Result<()> {
    let width = pix.width() as usize;
    for (i, px) in pix.data().chunks_exact(4).enumerate() {
        let (x, y) = ((i % width) as u32, (i / width) as u32);
        if px[3] != 0 && !(x >= region.0 && x < region.2 && y >= region.1 && y < region.3) {
            bail!("{kind} drew at ({x},{y}) outside its region {region:?}");
        }
    }
    Ok(())
}
/// Largest factor by which `ts` can stretch a unit vector.
fn max_scale(ts: Transform) -> f32 {
    let a = (ts.sx * ts.sx + ts.kx * ts.kx).sqrt();
    let b = (ts.ky * ts.ky + ts.sy * ts.sy).sqrt();
    a.max(b)
}
/// Limits on `blur`. They reject hostile input before allocation and are not a speed budget:
/// sigma is in design px, the kernel radius in device px, and work in channel taps.
const MAX_BLUR_SIGMA: f32 = 128.;
const MAX_BLUR_RADIUS: i64 = 512;
const MAX_BLUR_WORK: u64 = 8_000_000_000;
/// Gaussian standard deviation in design px. Absent, null or zero means no blur.
fn blur_sigma(n: &Value) -> Result<Option<f32>> {
    match &n["blur"] {
        Value::Null => Ok(None),
        value => {
            let sigma = value.as_f64().context("blur must be a number of design px")?;
            if !sigma.is_finite() || !(0. ..=MAX_BLUR_SIGMA as f64).contains(&sigma) {
                bail!("blur must be between 0 and {MAX_BLUR_SIGMA} design px, got {sigma}");
            }
            // Check after narrowing: a positive f64 below the smallest positive f32
            // would otherwise become 0.0 and reach the kernel as a division by zero.
            let sigma = sigma as f32;
            Ok((sigma > 0.).then_some(sigma))
        }
    }
}
/// A backdrop blur declaration on an svg leaf, in one of two forms sharing
/// this parameter shape and strict validation: `backdropBlur` blurs the leaf's
/// own raster so far inside a rounded rect (the CSS `backdrop-filter` of a
/// caption box drawn by a later `backdropMarkup` document in the same leaf,
/// LUCENT-42), and `compositorBackdropBlur` blurs what earlier leaves already
/// composited into the target inside the rect, before this leaf draws over it
/// (LUCENT-47). All values are in design px: `sigma` is the Gaussian standard
/// deviation, `x`/`y`/`width`/`height` the rect, `radius` its corner radius
/// (default 0). Zero sigma means no blur. Hostile values are rejected before
/// any allocation.
struct BackdropParams {
    sigma: f32,
    rect: [f32; 4],
    radius: f32,
}
fn backdrop_params(n: &Value) -> Result<Option<BackdropParams>> {
    backdrop_field_params(n, "backdropBlur")
}
fn backdrop_field_params(n: &Value, key: &str) -> Result<Option<BackdropParams>> {
    let invalid = format!("Invalid {key} parameters");
    match n.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let obj = value.as_object().context(invalid.clone())?;
            if obj.keys().any(|k| !["sigma", "x", "y", "width", "height", "radius"].contains(&k.as_str())) {
                bail!("{invalid}");
            }
            let num = |key: &str| obj.get(key).and_then(Value::as_f64);
            let (sigma, x, y, width, height) = (num("sigma"), num("x"), num("y"), num("width"), num("height"));
            // Radius defaults to 0 only when absent (or null, the absent
            // convention for optional props here); a present non-number such
            // as a string is rejected, never coerced.
            let radius = match obj.get("radius") {
                None | Some(Value::Null) => 0.,
                Some(value) => match value.as_f64() {
                    Some(r) => r,
                    None => bail!("{invalid}"),
                },
            };
            let ok = |v: Option<f64>, lo: f64, hi: f64, exclusive_lo: bool| match v {
                Some(v) => v.is_finite() && v >= lo && v <= hi && !(exclusive_lo && v == lo),
                None => false,
            };
            if !ok(sigma, 0., MAX_BLUR_SIGMA as f64, false)
                || !ok(x, -16384., 16384., false)
                || !ok(y, -16384., 16384., false)
                || !ok(width, 0., 16384., true)
                || !ok(height, 0., 16384., true)
                || !radius.is_finite()
                || !(0. ..=16384.).contains(&radius)
            {
                bail!("{invalid}");
            }
            // Same narrowing guard as blur_sigma: keep a positive f64 sigma
            // from collapsing to a silent zero in f32 (0 is allowed here only
            // when the author wrote 0).
            let sigma = sigma.unwrap();
            if sigma > 0. && (sigma as f32) == 0. {
                bail!("{invalid}");
            }
            Ok(Some(BackdropParams {
                sigma: sigma as f32,
                rect: [x.unwrap() as f32, y.unwrap() as f32, width.unwrap() as f32, height.unwrap() as f32],
                radius: radius as f32,
            }))
        }
    }
}
/// Path of a `rect`, `circle` or `path` leaf in its own coordinates.
fn leaf_geometry(n: &Value, kind: &str) -> Result<tiny_skia::Path> {
    let x = v(n, "x", 0.);
    let y = v(n, "y", 0.);
    match kind {
        "rect" => {
            let r = Rect::from_xywh(x, y, v(n, "width", 0.), v(n, "height", 0.))
                .context("Invalid rectangle")?;
            Ok(PathBuilder::from_rect(r))
        }
        "circle" => PathBuilder::from_circle(x, y, v(n, "radius", 0.)).context("Invalid circle"),
        _ => path_commands(n),
    }
}
/// Path built from a `path` leaf's command list.
fn path_commands(n: &Value) -> Result<tiny_skia::Path> {
    let mut p = PathBuilder::new();
    for command in n["commands"].as_array().context("path commands")? {
        let num = |i| command[i].as_f64().unwrap_or(0.) as f32;
        match command[0].as_str().context("path command")? {
            "M" => p.move_to(num(1), num(2)),
            "L" => p.line_to(num(1), num(2)),
            "Q" => p.quad_to(num(1), num(2), num(3), num(4)),
            "C" => p.cubic_to(num(1), num(2), num(3), num(4), num(5), num(6)),
            "Z" => p.close(),
            other => bail!("Unknown path operation {other}"),
        }
    }
    p.finish().context("Empty path")
}
/// Rasterises a leaf, blurs it and clips the result, writing the visible part into `pix`
/// (which must be transparent) and returning its region. Blur runs before the clip, as CSS
/// and canvas filters order them, so the clip edge stays sharp.
///
/// Support: a leaf's pixels spread by the kernel radius r = ceil(3 sigma), so the output
/// region is the padded leaf bounds grown by r, clipped to the frame. A separable pass only
/// needs source pixels within r in each axis, so the source is the padded leaf bounds clipped
/// to the frame grown by r. Source pixels outside that box are transparent or unused, which
/// keeps offscreen leaves exact and memory proportional to the frame, not the leaf.
fn blurred_leaf(
    pix: &mut Pixmap,
    geometry: &tiny_skia::Path,
    paint: &Paint,
    stroke: Option<f32>,
    transform: Transform,
    sigma: f32,
    mask: Option<&Mask>,
) -> Result<Option<Region>> {
    let scale = max_scale(transform);
    if !(scale.is_finite() && scale > 0.) {
        return Ok(None);
    }
    let sigma = sigma * scale;
    let radius = (3. * sigma).ceil() as i64;
    if radius > MAX_BLUR_RADIUS {
        bail!("blur radius {radius}px exceeds the {MAX_BLUR_RADIUS}px limit");
    }
    let pad = match stroke {
        Some(w) => 2. + 2. * w * scale,
        None => 2.,
    };
    let (width, height) = (pix.width() as i64, pix.height() as i64);
    let Some(bounds) = geometry.bounds().transform(transform) else {
        return Ok(None);
    };
    let whole = |v: f32| v.clamp(-1e9, 1e9);
    let leaf = [
        whole(bounds.left() - pad).floor() as i64,
        whole(bounds.top() - pad).floor() as i64,
        whole(bounds.right() + pad).ceil() as i64,
        whole(bounds.bottom() + pad).ceil() as i64,
    ];
    let out = [
        (leaf[0] - radius).max(0),
        (leaf[1] - radius).max(0),
        (leaf[2] + radius).min(width),
        (leaf[3] + radius).min(height),
    ];
    let src = [
        leaf[0].max(-radius),
        leaf[1].max(-radius),
        leaf[2].min(width + radius),
        leaf[3].min(height + radius),
    ];
    if out[2] <= out[0] || out[3] <= out[1] || src[2] <= src[0] || src[3] <= src[1] {
        return Ok(None);
    }
    let (ow, oh) = ((out[2] - out[0]) as usize, (out[3] - out[1]) as usize);
    let (sw, sh) = ((src[2] - src[0]) as usize, (src[3] - src[1]) as usize);
    let taps = 2 * radius as usize + 1;
    let work = ((ow * sh + ow * oh) * taps * 4) as u64;
    if work > MAX_BLUR_WORK {
        bail!("blurred leaf needs {work} channel taps, above the {MAX_BLUR_WORK} limit; reduce the blur or the leaf size");
    }
    let mut source = Pixmap::new(sw as u32, sh as u32).context("blur source allocation")?;
    let at = transform.post_translate(-src[0] as f32, -src[1] as f32);
    match stroke {
        Some(w) => source.stroke_path(
            geometry,
            paint,
            &Stroke {
                width: w,
                ..Default::default()
            },
            at,
            None,
        ),
        None => source.fill_path(geometry, paint, FillRule::Winding, at, None),
    }
    let kernel = gaussian_kernel(radius, sigma);
    let round = |x: f32| (x + 0.5).min(255.) as u8;
    let src_px = source.data();
    // Horizontal pass over source rows, for output columns only. Intermediate values are
    // premultiplied 8-bit, as the surface itself is.
    let mut mid = vec![0u8; ow * sh * 4];
    for row in 0..sh {
        for x in 0..ow {
            let cx = out[0] + x as i64;
            let mut acc = [0f32; 4];
            for (j, w) in kernel.iter().enumerate() {
                let sx = cx + j as i64 - radius - src[0];
                if sx < 0 || sx >= sw as i64 {
                    continue;
                }
                let i = (row * sw + sx as usize) * 4;
                for c in 0..4 {
                    acc[c] += w * src_px[i + c] as f32;
                }
            }
            let o = (row * ow + x) * 4;
            for c in 0..4 {
                mid[o + c] = round(acc[c]);
            }
        }
    }
    // Vertical pass into the output region, then the clip mask (blur first, clip after).
    let width = width as usize;
    let data = pix.data_mut();
    for y in 0..oh {
        let cy = out[1] + y as i64;
        for x in 0..ow {
            let cx = out[0] + x as i64;
            let mut acc = [0f32; 4];
            for (k, w) in kernel.iter().enumerate() {
                let sy = cy + k as i64 - radius - src[1];
                if sy < 0 || sy >= sh as i64 {
                    continue;
                }
                let i = (sy as usize * ow + x) * 4;
                for c in 0..4 {
                    acc[c] += w * mid[i + c] as f32;
                }
            }
            let m = mask.map_or(1., |m| m.data()[cy as usize * width + cx as usize] as f32 / 255.);
            let o = (cy as usize * width + cx as usize) * 4;
            // Rounding can lift a channel above alpha; clamp to keep premultiplied pixels valid.
            let a = round(acc[3] * m);
            data[o + 3] = a;
            for c in 0..3 {
                data[o + c] = round(acc[c] * m).min(a);
            }
        }
    }
    Ok(Some((
        out[0] as u32,
        out[1] as u32,
        out[2] as u32,
        out[3] as u32,
    )))
}
/// Normalized Gaussian weights for offsets -radius..=radius at device sigma.
/// f64 keeps the exponent finite for a sigma that underflows f32 when squared.
/// Such a sigma collapses to a delta kernel instead of a NaN one.
pub(crate) fn gaussian_kernel(radius: i64, sigma: f32) -> Vec<f32> {
    if sigma <= 0. {
        return vec![1.];
    }
    let s = sigma as f64;
    let w: Vec<f64> = (-radius..=radius)
        .map(|i| (-((i * i) as f64) / (2. * s * s)).exp())
        .collect();
    let total: f64 = w.iter().sum();
    w.into_iter().map(|x| (x / total) as f32).collect()
}
/// A drop shadow declaration on a rect, circle or path leaf. Offsets and blur
/// sigma are in design px. The silhouette alpha comes from the leaf's own
/// rastered alpha, so gradient and stroke alpha carry into the shadow.
struct Shadow {
    rgba: [u8; 4],
    sigma: f32,
    offset: (f32, f32),
}
fn shadow_params(n: &Value) -> Result<Option<Shadow>> {
    match n.get("shadow") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let obj = value.as_object().context("Invalid shadow parameters")?;
            if obj.keys().any(|k| !["color", "blur", "offsetX", "offsetY"].contains(&k.as_str())) {
                bail!("Invalid shadow parameters");
            }
            let text = obj.get("color").and_then(Value::as_str).unwrap_or("#000000");
            let rgba = color(text).map_err(|_| anyhow::anyhow!("Invalid shadow parameters"))?;
            let blur = obj.get("blur").and_then(Value::as_f64).unwrap_or(0.);
            let offset = |key: &str| obj.get(key).and_then(Value::as_f64).unwrap_or(0.);
            let (ox, oy) = (offset("offsetX"), offset("offsetY"));
            if !blur.is_finite()
                || !(0.0..=MAX_BLUR_SIGMA as f64).contains(&blur)
                || !ox.is_finite()
                || ox.abs() > 4096.
                || !oy.is_finite()
                || oy.abs() > 4096.
            {
                bail!("Invalid shadow parameters");
            }
            let sigma = blur as f32;
            // A positive f64 below the smallest positive f32 narrows to zero: no blur.
            Ok(Some(Shadow {
                rgba,
                sigma,
                offset: (ox as f32, oy as f32),
            }))
        }
    }
}
/// Unclamped device box a leaf geometry can draw into, with the same padding
/// blurred_leaf uses. Shadow sampling reads only this box of the scratch.
fn geometry_source_box(
    geometry: &tiny_skia::Path,
    stroke: Option<f32>,
    transform: Transform,
) -> Option<[i64; 4]> {
    let scale = max_scale(transform);
    let pad = match stroke {
        Some(w) => 2. + 2. * w * scale,
        None => 2.,
    };
    let bounds = geometry.bounds().transform(transform)?;
    let whole = |v: f32| v.clamp(-1e9, 1e9);
    Some([
        whole(bounds.left() - pad).floor() as i64,
        whole(bounds.top() - pad).floor() as i64,
        whole(bounds.right() + pad).ceil() as i64,
        whole(bounds.bottom() + pad).ceil() as i64,
    ])
}
/// Builds the premultiplied sRGB shadow layer for a leaf already rastered into
/// a full frame. Alpha is the leaf alpha shifted by the rounded device offset
/// and blurred with the shadow sigma, tinted by the shadow color, and masked.
/// Returns the layer bytes packed by region row and the region inside the frame.
fn shadow_layer(
    source: &[u8],
    width: u32,
    height: u32,
    source_box: [i64; 4],
    shadow: &Shadow,
    transform: Transform,
    mask: Option<&Mask>,
) -> Result<Option<(Vec<u8>, Region)>> {
    let scale = max_scale(transform);
    if !(scale.is_finite() && scale > 0.) {
        return Ok(None);
    }
    let sigma = shadow.sigma * scale;
    let radius = (3. * sigma).ceil() as i64;
    if radius > MAX_BLUR_RADIUS {
        bail!("shadow radius {radius}px exceeds the {MAX_BLUR_RADIUS}px limit");
    }
    let mut origin = tiny_skia::Point::from_xy(0., 0.);
    let mut shifted = tiny_skia::Point::from_xy(shadow.offset.0, shadow.offset.1);
    transform.map_point(&mut origin);
    transform.map_point(&mut shifted);
    let ox = (shifted.x - origin.x).round() as i64;
    let oy = (shifted.y - origin.y).round() as i64;
    let out = [
        (source_box[0] + ox - radius).max(0),
        (source_box[1] + oy - radius).max(0),
        (source_box[2] + ox + radius).min(width as i64),
        (source_box[3] + oy + radius).min(height as i64),
    ];
    if out[2] <= out[0] || out[3] <= out[1] {
        return Ok(None);
    }
    let (ow, oh) = ((out[2] - out[0]) as usize, (out[3] - out[1]) as usize);
    // Horizontal pass rows: source alpha rows the vertical pass can reach.
    let rows = [
        (out[1] - oy - radius).max(0),
        (out[3] - oy + radius).min(height as i64),
    ];
    if rows[1] <= rows[0] {
        return Ok(None);
    }
    let rh = (rows[1] - rows[0]) as usize;
    let taps = 2 * radius as usize + 1;
    let work = ((ow * rh + ow * oh) * taps * 4) as u64;
    if work > MAX_BLUR_WORK {
        bail!("shadow needs {work} channel taps, above the {MAX_BLUR_WORK} limit; reduce the shadow blur or the leaf size");
    }
    let kernel = gaussian_kernel(radius, sigma);
    let stride = width as usize * 4;
    let mut mid = vec![0f32; ow * rh];
    for (row, sy) in (rows[0]..rows[1]).enumerate() {
        for x in 0..ow {
            let cx = out[0] + x as i64 - ox;
            let mut acc = 0f32;
            for (j, w) in kernel.iter().enumerate() {
                let sx = cx + j as i64 - radius;
                if sx < 0 || sx >= width as i64 {
                    continue;
                }
                acc += w * source[sy as usize * stride + sx as usize * 4 + 3] as f32;
            }
            mid[row * ow + x] = acc;
        }
    }
    let round = |x: f32| x.clamp(0., 255.).round();
    let mut layer = vec![0u8; ow * oh * 4];
    let alpha_factor = shadow.rgba[3] as f32 / 255.;
    for y in 0..oh {
        let cy = out[1] + y as i64;
        for x in 0..ow {
            let cx = out[0] + x as i64;
            let mut acc = 0f32;
            for (k, w) in kernel.iter().enumerate() {
                let sy = cy - oy + k as i64 - radius;
                if sy < rows[0] || sy >= rows[1] {
                    continue;
                }
                acc += w * mid[(sy - rows[0]) as usize * ow + x];
            }
            let m = mask.map_or(1., |m| m.data()[cy as usize * width as usize + cx as usize] as f32 / 255.);
            let a = round(acc * alpha_factor * m);
            let o = (y * ow + x) * 4;
            layer[o + 3] = a as u8;
            for c in 0..3 {
                layer[o + c] = round(shadow.rgba[c] as f32 * acc * alpha_factor * m / 255.).min(a) as u8;
            }
        }
    }
    Ok(Some((
        layer,
        (out[0] as u32, out[1] as u32, out[2] as u32, out[3] as u32),
    )))
}
/// Composites a premultiplied shadow layer behind the leaf pixels already in
/// the scratch pixmap: final = leaf over shadow, per pixel.
fn underlay_shadow(pix: &mut Pixmap, layer: &[u8], region: Region) {
    let (left, top, right, bottom) = region;
    let (ow, width) = ((right - left) as usize, pix.width() as usize);
    for (row, y) in (top..bottom).enumerate() {
        for x in 0..ow {
            let d = (y as usize * width + left as usize + x) * 4;
            let s = (row * ow + x) * 4;
            let inv = (255. - pix.data()[d + 3] as f32) / 255.;
            let data = &mut pix.data_mut()[d..d + 4];
            for c in 0..4 {
                data[c] = (data[c] as f32 + layer[s + c] as f32 * inv).round().min(255.) as u8;
            }
        }
    }
}
/// Multiplies a scratch region by a clip mask, keeping premultiplied pixels valid.
fn apply_mask_region(pix: &mut Pixmap, region: Region, mask: &Mask) {
    let (left, top, right, bottom) = region;
    let width = pix.width() as usize;
    let round = |x: f32| (x + 0.5).min(255.) as u8;
    let data = pix.data_mut();
    for y in top as usize..bottom as usize {
        for x in left as usize..right as usize {
            let m = mask.data()[y * width + x] as f32 / 255.;
            if m >= 1. {
                continue;
            }
            let o = (y * width + x) * 4;
            let a = round(data[o + 3] as f32 * m);
            data[o + 3] = a;
            for c in 0..3 {
                data[o + c] = round(data[o + c] as f32 * m).min(a);
            }
        }
    }
}
/// Gaussian sigma in design px for `clipFeather`. Absent, null or zero is a sharp clip.
fn clip_feather_sigma(n: &Value) -> Result<f32> {
    match &n["clipFeather"] {
        Value::Null => Ok(0.),
        value => {
            let sigma = value.as_f64().context("clipFeather must be a number of design px")?;
            if !sigma.is_finite() || !(0.0..=MAX_BLUR_SIGMA as f64).contains(&sigma) {
                bail!("clipFeather must be between 0 and {MAX_BLUR_SIGMA} design px, got {sigma}");
            }
            Ok(sigma as f32)
        }
    }
}
/// Blurs a single channel feather mask inside a frame-clamped region with a
/// separable Gaussian. Weights renormalize at frame edges so a clip rect that
/// extends offscreen keeps full alpha on the visible edge texels.
fn feather_mask(mask: &mut Mask, region: [i64; 4], radius: i64, sigma: f32, width: u32, height: u32) -> Result<()> {
    let (ow, oh) = ((region[2] - region[0]) as usize, (region[3] - region[1]) as usize);
    if ow == 0 || oh == 0 || radius == 0 {
        return Ok(());
    }
    let taps = 2 * radius as usize + 1;
    // Horizontal pass rows: source rows the vertical pass can reach.
    let rows = [
        (region[1] - radius).max(0),
        (region[3] + radius).min(height as i64),
    ];
    let rh = (rows[1] - rows[0]) as usize;
    let work = ((ow * rh + ow * oh) * taps) as u64;
    if work > MAX_BLUR_WORK {
        bail!("feathered clip needs {work} channel taps, above the {MAX_BLUR_WORK} limit; reduce clipFeather or the clip size");
    }
    let stride = width as usize;
    let kernel = gaussian_kernel(radius, sigma);
    let mut mid = vec![0f32; ow * rh];
    {
        let data = mask.data();
        for (row, fy) in (rows[0]..rows[1]).enumerate() {
            for x in 0..ow {
                let fx = region[0] + x as i64;
                let mut acc = 0f32;
                let mut sum = 0f32;
                for (j, w) in kernel.iter().enumerate() {
                    let sx = fx + j as i64 - radius;
                    if sx < 0 || sx >= width as i64 {
                        continue;
                    }
                    sum += w;
                    acc += w * data[fy as usize * stride + sx as usize] as f32;
                }
                mid[row * ow + x] = if sum > 0. { acc / sum } else { 0. };
            }
        }
    }
    let data = mask.data_mut();
    for y in 0..oh {
        for x in 0..ow {
            let fy = region[1] + y as i64;
            let mut acc = 0f32;
            let mut sum = 0f32;
            for (k, w) in kernel.iter().enumerate() {
                let sy = fy + k as i64 - radius;
                if sy < rows[0] || sy >= rows[1] {
                    continue;
                }
                sum += w;
                acc += w * mid[(sy - rows[0]) as usize * ow + x];
            }
            let v = if sum > 0. { acc / sum } else { 0. };
            data[fy as usize * stride + (region[0] + x as i64) as usize] = v.clamp(0., 255.).round() as u8;
        }
    }
    Ok(())
}
/// Per-leaf compositing modes. A closed set: each variant has one fixed-function
/// pipeline, built once. `screen` and `multiply` are deferred, not impossible: screen is
/// exact with fixed factors (colour One/OneMinusSrc, alpha One/OneMinusSrcAlpha), and
/// multiply is exact with colour Dst/OneMinusSrcAlpha when the destination is opaque.
/// They are outside this change's scope (see docs/native-blend.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Blend {
    Normal,
    Lighter,
}
impl Blend {
    fn parse(n: &Value) -> Result<Self> {
        match n.get("blend") {
            None | Some(Value::Null) => Ok(Blend::Normal),
            Some(Value::String(s)) if s == "normal" => Ok(Blend::Normal),
            Some(Value::String(s)) if s == "lighter" => Ok(Blend::Lighter),
            Some(other) => bail!("Unsupported blend mode {other}; supported modes are normal and lighter"),
        }
    }
}
struct Gpu {
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    /// Additive pipeline for `blend: "lighter"`; same shader and layout as `pipeline`.
    lighter_pipeline: wgpu::RenderPipeline,
    /// Texture-only layout for film-shader effects.
    layout: wgpu::BindGroupLayout,
    /// Masked writeback for the compositor backdrop pass (LUCENT-47): pipeline,
    /// its two-texture-plus-uniform layout, the params buffer, and the reused
    /// crop-sized copy of the target region.
    backdrop_pipeline: wgpu::RenderPipeline,
    backdrop_layout: wgpu::BindGroupLayout,
    backdrop_params_buf: wgpu::Buffer,
    backdrop_aux: Option<(u32, u32, wgpu::Texture)>,
    /// Upload texture plus per-leaf opacity for the composite blit.
    blit_layout: wgpu::BindGroupLayout,
    opacity: wgpu::Buffer,
    /// Preview presentation pipeline (f16 working target to sRGB8).
    post_pipeline: wgpu::RenderPipeline,
    post_layout: wgpu::BindGroupLayout,
    /// sRGB transfer table as 256x256 R16Uint, indexed by f16 bit pattern.
    lut_tex: wgpu::Texture,
    /// Reused sRGB8 preview target.
    preview_tex: Option<(u32, u32, wgpu::Texture)>,
    info: Value,
    /// Reused upload texture and bind group; leaves only write their own region.
    source: Option<(u32, u32, wgpu::Texture, wgpu::BindGroup)>,
    staging: Vec<u8>,
    gpu_wait: Duration,
    pending: u32,
}
impl Gpu {
    fn new() -> Result<Self> {
        block_on(async {
            let instance = wgpu::Instance::default();
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::HighPerformance,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                })
                .await
                .context("No wgpu adapter available")?;
            let adapter_info = adapter.get_info();
            let limits = adapter.limits();
            let (device, queue) = adapter
                .request_device(
                    &wgpu::DeviceDescriptor {
                        label: Some("Lucent"),
                        required_features: wgpu::Features::empty(),
                        required_limits: wgpu::Limits::downlevel_defaults()
                            .using_resolution(limits.clone()),
                        memory_hints: wgpu::MemoryHints::MemoryUsage,
                    },
                    None,
                )
                .await?;
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: None,
                entries: &[wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                }],
            });
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(SHADER.into()),
            });
            let blit_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: None,
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float {
                                    filterable: false,
                                },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });
            let opacity = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 16,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&blit_layout],
                push_constant_ranges: &[],
            });
            let blit_pipeline = |blend: wgpu::BlendState| {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: "vs",
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: "fs",
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba16Float,
                            blend: Some(blend),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview: None,
                    cache: None,
                })
            };
            let pipeline = blit_pipeline(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING);
            // Additive in linear light: rgb' = rgb + src (src is premultiplied and already
            // scaled by opacity in the blit shader, so transparent texels add nothing).
            // Destination alpha is kept, so the frame alpha never exceeds its clear value.
            let lighter_pipeline = blit_pipeline(wgpu::BlendState {
                color: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::One,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
                alpha: wgpu::BlendComponent {
                    src_factor: wgpu::BlendFactor::Zero,
                    dst_factor: wgpu::BlendFactor::One,
                    operation: wgpu::BlendOperation::Add,
                },
            });
            let backdrop_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: None,
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float { filterable: false },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 2,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Buffer {
                                ty: wgpu::BufferBindingType::Uniform,
                                has_dynamic_offset: false,
                                min_binding_size: None,
                            },
                            count: None,
                        },
                    ],
                });
            device.push_error_scope(wgpu::ErrorFilter::Validation);
            let backdrop_module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Compositor backdrop"),
                source: wgpu::ShaderSource::Wgsl(BACKDROP_SHADER.into()),
            });
            let backdrop_pipeline_layout =
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[&backdrop_layout],
                    push_constant_ranges: &[],
                });
            let backdrop_pipeline =
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: Some(&backdrop_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &backdrop_module,
                        entry_point: "vs",
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &backdrop_module,
                        entry_point: "fs",
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba16Float,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview: None,
                    cache: None,
                });
            if let Some(e) = block_on(device.pop_error_scope()) {
                bail!("Compositor backdrop shader validation failed: {e}");
            }
            let backdrop_params_buf = device.create_buffer(&wgpu::BufferDescriptor {
                label: None,
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let post_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: None,
                source: wgpu::ShaderSource::Wgsl(POST_SHADER.into()),
            });
            let post_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: None,
                    entries: &[
                        wgpu::BindGroupLayoutEntry {
                            binding: 0,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Float {
                                    filterable: false,
                                },
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                        wgpu::BindGroupLayoutEntry {
                            binding: 1,
                            visibility: wgpu::ShaderStages::FRAGMENT,
                            ty: wgpu::BindingType::Texture {
                                sample_type: wgpu::TextureSampleType::Uint,
                                view_dimension: wgpu::TextureViewDimension::D2,
                                multisampled: false,
                            },
                            count: None,
                        },
                    ],
                });
            let post_pipeline_layout =
                device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: None,
                    bind_group_layouts: &[&post_layout],
                    push_constant_ranges: &[],
                });
            let post_pipeline =
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: None,
                    layout: Some(&post_pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &post_shader,
                        entry_point: "vs",
                        compilation_options: Default::default(),
                        buffers: &[],
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &post_shader,
                        entry_point: "fs",
                        compilation_options: Default::default(),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: wgpu::TextureFormat::Rgba8Unorm,
                            blend: None,
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                    }),
                    primitive: Default::default(),
                    depth_stencil: None,
                    multisample: Default::default(),
                    multiview: None,
                    cache: None,
                });
            let lut = srgb_lut();
            let lut_tex = device.create_texture(&wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::R16Uint,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            });
            queue.write_texture(
                lut_tex.as_image_copy(),
                bytemuck::cast_slice(&lut),
                wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(512),
                    rows_per_image: Some(256),
                },
                wgpu::Extent3d {
                    width: 256,
                    height: 256,
                    depth_or_array_layers: 1,
                },
            );
            let hardware = !matches!(adapter_info.device_type, wgpu::DeviceType::Cpu);
            let info = json!({"available":true,"apiVersion":"0.1.0","features":["groups","transforms","clipping","paths","text","text-letter-spacing","images","cameras","transitions","video","shader-wgsl","supersampling","motion-blur","svg","gradients","frame-grain","frame-bloom","blend-lighter","blur","shadows","clip-feather","frame-post","backdrop-blur","compositor-backdrop-blur"],"adapter":adapter_info.name,"driver":adapter_info.driver_info,"hardware":hardware,"maxDimensions":limits.max_texture_dimension_2d,"textureFormats":["rgba16float"],"workingBitDepth":16,"rasterization":"Rust tiny-skia/Cosmic Text; linear-light wgpu composition"});
            Ok(Self {
                device,
                queue,
                pipeline,
                lighter_pipeline,
                layout,
                backdrop_pipeline,
                backdrop_layout,
                backdrop_params_buf,
                backdrop_aux: None,
                blit_layout,
                opacity,
                post_pipeline,
                post_layout,
                lut_tex,
                preview_tex: None,
                info,
                source: None,
                staging: Vec::new(),
                gpu_wait: Duration::ZERO,
                pending: 0,
            })
        })
    }
    fn texture(
        &self,
        width: u32,
        height: u32,
        usage: wgpu::TextureUsages,
        format: wgpu::TextureFormat,
        views: &[wgpu::TextureFormat],
    ) -> wgpu::Texture {
        self.device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: views,
        })
    }
    /// Upload `pixels` (premultiplied RGBA8, sRGB) for `region`; the blit
    /// shader linearises and applies the leaf opacity on the GPU.
    /// `region` bounds every non-transparent pixel; nothing outside it is read.
    fn composite(
        &mut self,
        target: &wgpu::Texture,
        data: &[u8],
        (width, height): (u32, u32),
        region: Region,
        opacity: f32,
        blend: Blend,
    ) -> Result<()> {
        let (left, top, right, bottom) = region;
        if right <= left || bottom <= top {
            return Ok(());
        }
        let rw = right - left;
        let rh = bottom - top;
        self.staging.clear();
        self.staging.reserve((rw * rh * 4) as usize);
        for y in top..bottom {
            let row = ((y * width + left) * 4) as usize;
            self.staging
                .extend_from_slice(&data[row..row + (rw * 4) as usize]);
        }
        self.blit(target, (width, height), region, opacity, blend)
    }
    /// Ensure the reused full-frame Rgba8 upload texture (and its blit bind
    /// group) exists at `w` x `h`. The compositor backdrop pass uploads its
    /// blurred crop into the same texture.
    fn ensure_source(&mut self, w: u32, h: u32) {
        if matches!(&self.source, Some((sw, sh, ..)) if *sw == w && *sh == h) {
            return;
        }
        let texture = self.texture(
            w,
            h,
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            wgpu::TextureFormat::Rgba8Unorm,
            &[],
        );
        let view = texture.create_view(&Default::default());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.blit_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.opacity.as_entire_binding(),
                },
            ],
        });
        self.source = Some((w, h, texture, bind));
    }
    /// Upload staging and draw the fullscreen blit for `region`.
    fn blit(
        &mut self,
        target: &wgpu::Texture,
        (width, height): (u32, u32),
        region: Region,
        opacity: f32,
        blend: Blend,
    ) -> Result<()> {
        let (left, top, right, bottom) = region;
        let rw = right - left;
        let rh = bottom - top;
        let mut op = [0u8; 16];
        op[..4].copy_from_slice(&opacity.to_le_bytes());
        self.queue.write_buffer(&self.opacity, 0, &op);
        let (w, h) = (width, height);
        self.ensure_source(w, h);
        let (_, _, source, bind) = self.source.as_ref().unwrap();
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: source,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: left,
                    y: top,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &self.staging,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(rw * 4),
                rows_per_image: Some(rh),
            },
            wgpu::Extent3d {
                width: rw,
                height: rh,
                depth_or_array_layers: 1,
            },
        );
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let target_view = target.create_view(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_scissor_rect(left, top, rw, rh);
            pass.set_pipeline(match blend {
                Blend::Normal => &self.pipeline,
                Blend::Lighter => &self.lighter_pipeline,
            });
            pass.set_bind_group(0, bind, &[]);
            pass.draw(0..3, 0..1);
        }
        // Submissions on one queue execute in order, and the next read() waits for
        // all of them, so there is no need to stall on every leaf.
        self.queue.submit(Some(encoder.finish()));
        // Letting hundreds of submissions and staging writes pile up before a poll is
        // far slower than waiting periodically, so drain the queue every few leaves.
        self.pending += 1;
        if self.pending >= SYNC_EVERY {
            self.pending = 0;
            let t = Instant::now();
            self.device.poll(wgpu::Maintain::Wait);
            self.gpu_wait += t.elapsed();
        }
        Ok(())
    }
    fn effect(&self, target: &wgpu::Texture, code: &str) -> Result<()> {
        self.device.push_error_scope(wgpu::ErrorFilter::Validation);
        let module = self
            .device
            .create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Film shader"),
                source: wgpu::ShaderSource::Wgsl(code.into()),
            });
        let layout = self
            .device
            .create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: None,
                bind_group_layouts: &[&self.layout],
                push_constant_ranges: &[],
            });
        let pipeline = self
            .device
            .create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: None,
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: "vs",
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                fragment: Some(wgpu::FragmentState {
                    module: &module,
                    entry_point: "fs",
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format: wgpu::TextureFormat::Rgba16Float,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                primitive: Default::default(),
                depth_stencil: None,
                multisample: Default::default(),
                multiview: None,
                cache: None,
            });
        if let Some(e) = block_on(self.device.pop_error_scope()) {
            bail!("Shader validation failed: {e}");
        }
        let size = target.size();
        let source = self.texture(
            size.width,
            size.height,
            wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            wgpu::TextureFormat::Rgba16Float,
            &[],
        );
        let mut commands = self.device.create_command_encoder(&Default::default());
        commands.copy_texture_to_texture(target.as_image_copy(), source.as_image_copy(), size);
        let source_view = source.create_view(&Default::default());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&source_view),
            }],
        });
        let target_view = target.create_view(&Default::default());
        {
            let mut pass = commands.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(commands.finish()));
        self.device.poll(wgpu::Maintain::Wait);
        Ok(())
    }
    fn read(&self, target: &wgpu::Texture, bpp: u32) -> Result<Vec<u8>> {
        let size = target.size();
        self.read_region(target, (0, 0), (size.width, size.height), bpp)
    }
    /// Read back only the `size` region at `origin` of `target`, row padding
    /// stripped. The queue is drained (poll Wait) before returning, as every
    /// readback here is a hard synchronisation point anyway.
    fn read_region(
        &self,
        target: &wgpu::Texture,
        origin: (u32, u32),
        size: (u32, u32),
        bpp: u32,
    ) -> Result<Vec<u8>> {
        let row = (size.0 * bpp + 255) & !255;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: (row * size.1) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut commands = self.device.create_command_encoder(&Default::default());
        commands.copy_texture_to_buffer(
            wgpu::ImageCopyTexture {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: origin.0,
                    y: origin.1,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyBuffer {
                buffer: &buffer,
                layout: wgpu::ImageDataLayout {
                    offset: 0,
                    bytes_per_row: Some(row),
                    rows_per_image: Some(size.1),
                },
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(commands.finish()));
        let (tx, rx) = mpsc::channel();
        buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
            let _ = tx.send(r);
        });
        self.device.poll(wgpu::Maintain::Wait);
        rx.recv()??;
        let bytes = buffer.slice(..).get_mapped_range();
        let mut out = Vec::with_capacity((size.0 * size.1 * bpp) as usize);
        for line in bytes.chunks_exact(row as usize) {
            out.extend_from_slice(&line[..(size.0 * bpp) as usize]);
        }
        drop(bytes);
        buffer.unmap();
        Ok(out)
    }
    /// Between-leaves backdrop blur (LUCENT-47): blur, in place on `target`,
    /// the rounded rect `rect` (x, y, width, height in device px) of whatever
    /// earlier leaves have composited so far, at Gaussian `sigma` (device px).
    /// Bounded by the region: the padded crop (rect plus kernel radius) is
    /// copied to a scratch texture, read back, converted to premultiplied
    /// sRGB8, blurred with the same `blur_backdrop_region` kernel the
    /// leaf-local form uses, uploaded, and mixed back over the target by the
    /// rounded-rect coverage in a scissored pass. Texels outside the rounded
    /// rect keep their exact f16 values (coverage zero copies the scratch
    /// texel); a sigma under 0.4 device px is an exact no-op, matching the
    /// leaf-local early return. Values above 1.0 in linear light (only
    /// reachable through additive leaves) clamp in the 8-bit crop, the same
    /// domain the leaf-local form works in.
    fn blur_target_region(
        &mut self,
        target: &wgpu::Texture,
        rect: [f32; 4],
        radius: f32,
        sigma: f32,
    ) -> Result<()> {
        let size = target.size();
        let (w, h) = (size.width, size.height);
        if !(sigma >= 0.4) || w == 0 || h == 0 {
            return Ok(());
        }
        // Region bbox clamped to the target, mirroring blur_backdrop_region.
        let whole = |v: f32| v.clamp(-1e9, 1e9);
        let rx0 = (whole(rect[0]).floor() as i64).clamp(0, w as i64);
        let ry0 = (whole(rect[1]).floor() as i64).clamp(0, h as i64);
        let rx1 = (whole(rect[0] + rect[2]).ceil() as i64).clamp(0, w as i64);
        let ry1 = (whole(rect[1] + rect[3]).ceil() as i64).clamp(0, h as i64);
        if rx1 <= rx0 || ry1 <= ry0 {
            return Ok(());
        }
        let pad = (3. * sigma).ceil() as i64 + 2;
        let cx0 = (rx0 - pad).max(0);
        let cy0 = (ry0 - pad).max(0);
        let cx1 = (rx1 + pad).min(w as i64);
        let cy1 = (ry1 + pad).min(h as i64);
        let (cw, ch) = ((cx1 - cx0) as u32, (cy1 - cy0) as u32);
        // Copy the crop aside so the writeback can sample the original while
        // rendering into the target.
        if !matches!(&self.backdrop_aux, Some((aw, ah, _)) if *aw == cw && *ah == ch) {
            self.backdrop_aux = Some((
                cw,
                ch,
                self.texture(
                    cw,
                    ch,
                    wgpu::TextureUsages::COPY_DST
                        | wgpu::TextureUsages::COPY_SRC
                        | wgpu::TextureUsages::TEXTURE_BINDING,
                    wgpu::TextureFormat::Rgba16Float,
                    &[],
                ),
            ));
        }
        let mut commands = self.device.create_command_encoder(&Default::default());
        commands.copy_texture_to_texture(
            wgpu::ImageCopyTexture {
                texture: target,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: cx0 as u32,
                    y: cy0 as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::ImageCopyTexture {
                texture: &self.backdrop_aux.as_ref().unwrap().2,
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y: 0, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        self.queue.submit(Some(commands.finish()));
        // Readback drains the queue (poll Wait inside), so the periodic sync
        // counter starts fresh from here.
        let f16bytes = {
            let aux = &self.backdrop_aux.as_ref().unwrap().2;
            self.read_region(aux, (0, 0), (cw, ch), 8)?
        };
        self.pending = 0;
        let mut crop = linear_premult_to_srgb8(&f16bytes);
        svg::blur_backdrop_region(
            &mut crop,
            cw,
            ch,
            sigma,
            [rect[0] - cx0 as f32, rect[1] - cy0 as f32, rect[2], rect[3]],
            radius,
        );
        // Upload the blurred crop into the shared source texture at its
        // frame position, then mix it back masked by the rounded rect.
        self.ensure_source(w, h);
        self.queue.write_texture(
            wgpu::ImageCopyTexture {
                texture: &self.source.as_ref().unwrap().2,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: cx0 as u32,
                    y: cy0 as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &crop,
            wgpu::ImageDataLayout {
                offset: 0,
                bytes_per_row: Some(cw * 4),
                rows_per_image: Some(ch),
            },
            wgpu::Extent3d {
                width: cw,
                height: ch,
                depth_or_array_layers: 1,
            },
        );
        let mut params = [0u8; 32];
        for (i, value) in [
            cx0 as f32, cy0 as f32, rect[0], rect[1], rect[2], rect[3], radius,
        ]
        .iter()
        .enumerate()
        {
            params[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        self.queue
            .write_buffer(&self.backdrop_params_buf, 0, &params);
        let aux_view = self
            .backdrop_aux
            .as_ref()
            .unwrap()
            .2
            .create_view(&Default::default());
        let source_view = self
            .source
            .as_ref()
            .unwrap()
            .2
            .create_view(&Default::default());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.backdrop_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&aux_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&source_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.backdrop_params_buf.as_entire_binding(),
                },
            ],
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let target_view = target.create_view(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Load,
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_scissor_rect(cx0 as u32, cy0 as u32, cw, ch);
            pass.set_pipeline(&self.backdrop_pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.pending += 1;
        if self.pending >= SYNC_EVERY {
            self.pending = 0;
            let t = Instant::now();
            self.device.poll(wgpu::Maintain::Wait);
            self.gpu_wait += t.elapsed();
        }
        Ok(())
    }
    /// Present the linear f16 `target` as sRGB8 through the exact transfer
    /// table, returning display bytes with no CPU conversion.
    fn present(&mut self, target: &wgpu::Texture, width: u32, height: u32) -> Result<Vec<u8>> {
        if !matches!(&self.preview_tex, Some((w, h, _)) if *w == width && *h == height) {
            self.preview_tex = Some((
                width,
                height,
                self.texture(
                    width,
                    height,
                    wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    wgpu::TextureFormat::Rgba8Unorm,
                    &[],
                ),
            ));
        }
        let (_, _, shown) = self.preview_tex.as_ref().unwrap();
        // Plain float view; pack2x16float recovers exact f16 bit patterns.
        let src_view = target.create_view(&Default::default());
        let lut_view = self.lut_tex.create_view(&Default::default());
        let bind = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.post_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&lut_view),
                },
            ],
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let shown_view = shown.create_view(&Default::default());
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &shown_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            pass.set_pipeline(&self.post_pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit(Some(encoder.finish()));
        self.read(shown, 4)
    }
}
pub(crate) struct Renderer {
    gpu: Gpu,
    fonts: FontSystem,
    swash: SwashCache,
    root: PathBuf,
    families: Vec<String>,
    prof: Profile,
    /// Frame-sized pixmap reused by every leaf; always fully transparent between leaves.
    scratch: Option<Pixmap>,
    /// Decoded still-image surfaces by canonical path.
    images: HashMap<PathBuf, Arc<Pixmap>>,
    /// Decoded video frames by (canonical path, presentation millisecond),
    /// capped at 64 entries; a looped clip would otherwise respawn ffmpeg
    /// for the same timestamps on every pass.
    video: HashMap<(PathBuf, i32), Arc<Pixmap>>,
    /// Pre-decoded short CFR clips by canonical path; None marks clips that
    /// failed the pre-decode criteria and keep per-timestamp seeks.
    clips: HashMap<PathBuf, Option<Arc<Clip>>>,
    /// Finished text-leaf rasters by rendering-state hash, captured before
    /// leaf opacity; static text then skips shaping replay and raster fills.
    text_cache: HashMap<u64, (Region, Vec<u8>)>,
    svg: Svg,
    svg_fonts: FontDb,
    encode_lut: Vec<u16>,
    /// LUCENT_VERIFY_BBOX: assert that leaves never draw outside their computed region.
    verify_bbox: bool,
}
impl Renderer {
    pub(crate) fn capabilities(&self) -> &Value {
        &self.gpu.info
    }
    /// Fonts shared with scripts (`__measure_text`) so layout and drawing agree.
    pub(crate) fn font_db(&self) -> FontDb {
        self.svg_fonts.clone()
    }
    /// Pre-decoded clip for `source`, or None when the clip is long, VFR or
    /// otherwise unsuitable. Load failures also yield None so rendering falls
    /// back to per-timestamp seeks instead of failing.
    fn clip(&mut self, source: &PathBuf) -> Option<Arc<Clip>> {
        if let Some(hit) = self.clips.get(source) {
            return hit.clone();
        }
        let predecoded = load_clip(source).ok().map(Arc::new);
        self.clips.insert(source.clone(), predecoded.clone());
        predecoded
    }
    /// Rendering-state hash for a text leaf: node content (including
    /// `letterSpacing`) plus the effective transform and output size.
    /// Opacity is applied later on the GPU, and masked text is never
    /// cached, so equal keys rasterise identically.
    fn text_key(n: &Value, transform: &Transform, width: u32, height: u32) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        serde_json::to_vec(n).unwrap_or_default().hash(&mut h);
        transform.sx.to_bits().hash(&mut h);
        transform.kx.to_bits().hash(&mut h);
        transform.ky.to_bits().hash(&mut h);
        transform.sy.to_bits().hash(&mut h);
        transform.tx.to_bits().hash(&mut h);
        transform.ty.to_bits().hash(&mut h);
        width.hash(&mut h);
        height.hash(&mut h);
        h.finish()
    }

    /// Shaped buffer for a text leaf. `letterSpacing` (design px) is added
    /// after every glyph, so the line width includes it exactly as
    /// `svg::measure_text` does. Cosmic Text takes tracking in em. Non-zero
    /// spacing turns ligatures off (as CSS does) so each character gets its
    /// own spacing; zero spacing leaves shaping untouched.
    fn text_buffer(fonts: &mut FontSystem, n: &Value, family: &str, text: &str) -> Buffer {
        let font_size = v(n, "size", 32.);
        let spacing = v(n, "letterSpacing", 0.);
        let mut buffer = Buffer::new(
            fonts,
            Metrics::new(font_size, v(n, "lineHeight", font_size * 1.2)),
        );
        buffer.set_size(fonts, n["wrapWidth"].as_f64().map(|x| x as f32), None);
        let mut features = cosmic_text::FontFeatures::new();
        if n["kerning"] == false {
            features.disable(cosmic_text::FeatureTag::KERNING);
        }
        if n["ligatures"] == false || spacing != 0. {
            features.disable(cosmic_text::FeatureTag::STANDARD_LIGATURES);
            features.disable(cosmic_text::FeatureTag::CONTEXTUAL_LIGATURES);
        }
        let mut attrs = Attrs::new()
            .family(Family::Name(family))
            .weight(cosmic_text::Weight(v(n, "weight", 400.) as u16))
            .style(if n["style"] == "italic" {
                cosmic_text::Style::Italic
            } else {
                cosmic_text::Style::Normal
            })
            .font_features(features);
        if spacing != 0. && font_size > 0. {
            attrs = attrs.letter_spacing(spacing / font_size);
        }
        buffer.set_text(fonts, text, &attrs, Shaping::Advanced);
        buffer.shape_until_scroll(fonts, false);
        buffer
    }

    pub(crate) fn new(root: &Path, manifest: &Value) -> Result<Self> {
        let mut db = cosmic_text::fontdb::Database::new();
        let mut families = vec![];
        for font in manifest["fonts"].as_array().into_iter().flatten() {
            let file = safe_asset(root, font["file"].as_str().context("font file")?)?;
            db.load_font_data(fs::read(file)?);
            families.push(font["family"].as_str().context("font family")?.to_owned());
        }
        let fonts = FontSystem::new_with_locale_and_db("en-US".into(), db);
        let svg_fonts = svg::load_fonts(root, manifest)?;
        Ok(Self {
            svg: Svg::new(
                svg_fonts.clone(),
                families.first().map_or("Inter", String::as_str),
            ),
            svg_fonts,
            gpu: Gpu::new()?,
            fonts,
            swash: SwashCache::new(),
            root: root.to_owned(),
            families,
            prof: Profile {
                enabled: env::var_os("LUCENT_PROFILE").is_some(),
                ..Default::default()
            },
            scratch: None,
            images: HashMap::new(),
            video: HashMap::new(),
            clips: HashMap::new(),
            text_cache: HashMap::new(),
            encode_lut: srgb_lut(),
            verify_bbox: env::var_os("LUCENT_VERIFY_BBOX").is_some(),
        })
    }
    fn node(
        &mut self,
        n: &Value,
        target: &wgpu::Texture,
        transform: Transform,
        opacity: f32,
        mask: Option<Rc<Mask>>,
    ) -> Result<()> {
        let size = target.size();
        let width = size.width;
        let height = size.height;
        let mut transform = transform;
        let translate = &n["translate"];
        transform = transform
            .pre_translate(
                translate[0].as_f64().unwrap_or(0.) as f32,
                translate[1].as_f64().unwrap_or(0.) as f32,
            )
            .pre_rotate(v(n, "rotate", 0.).to_degrees())
            .pre_scale(
                n["scale"][0].as_f64().unwrap_or(1.) as f32,
                n["scale"][1].as_f64().unwrap_or(1.) as f32,
            );
        let opacity = opacity * v(n, "opacity", 1.);
        let mut mask = mask;
        let feather = clip_feather_sigma(n)?;
        if feather > 0. && n["clip"].is_null() {
            bail!("clipFeather requires clip on the same node");
        }
        if let Some(clip) = n["clip"].as_array() {
            if clip.len() != 4 {
                bail!("clip needs x,y,width,height");
            }
            let rect = Rect::from_xywh(
                clip[0].as_f64().unwrap_or(0.) as f32,
                clip[1].as_f64().unwrap_or(0.) as f32,
                clip[2].as_f64().unwrap_or(0.) as f32,
                clip[3].as_f64().unwrap_or(0.) as f32,
            )
            .context("Invalid clip")?;
            let path = PathBuilder::from_rect(rect);
            let mut rect_mask = Mask::new(width, height).context("mask allocation")?;
            rect_mask.fill_path(&path, FillRule::Winding, true, transform);
            if feather > 0. {
                let scale = max_scale(transform);
                if scale.is_finite() && scale > 0. {
                    let sigma = feather * scale;
                    let radius = (3. * sigma).ceil() as i64;
                    if radius > MAX_BLUR_RADIUS {
                        bail!("clipFeather radius {radius}px exceeds the {MAX_BLUR_RADIUS}px limit");
                    }
                    if let Some(bounds) = rect.transform(transform) {
                        let whole = |v: f32| v.clamp(-1e9, 1e9);
                        let region = [
                            (whole(bounds.left()).floor() as i64 - radius).max(0),
                            (whole(bounds.top()).floor() as i64 - radius).max(0),
                            (whole(bounds.right()).ceil() as i64 + radius).min(width as i64),
                            (whole(bounds.bottom()).ceil() as i64 + radius).min(height as i64),
                        ];
                        feather_mask(&mut rect_mask, region, radius, sigma, width, height)?;
                    }
                }
            }
            if let Some(m) = &mut mask {
                // Intersect by coverage multiply, so an earlier feathered mask
                // keeps its softer edge instead of being blurred again.
                let dst = Rc::make_mut(m).data_mut();
                for (d, s) in dst.iter_mut().zip(rect_mask.data().iter()) {
                    *d = ((*d as u32 * *s as u32 + 127) / 255) as u8;
                }
            } else {
                mask = Some(Rc::new(rect_mask));
            }
        }
        let kind = n["type"].as_str().unwrap_or("group");
        if n.get("effect").is_some() {
            bail!("Use an explicit shader-wgsl node for native effects; portable effect capability unavailable");
        }
        let blend = Blend::parse(n)?;
        let leaf = ["rect", "circle", "path", "text", "image", "video"].contains(&kind);
        if !n["blend"].is_null() && !leaf {
            bail!("blend applies to rect, circle, path, text, image and video leaves only; a {kind} node cannot set it");
        }
        if !n["blur"].is_null() && !matches!(kind, "rect" | "circle" | "path" | "svg") {
            bail!("blur applies to rect, circle, path and svg leaves only; a {kind} node cannot set it");
        }
        if !n["shadow"].is_null() && !matches!(kind, "rect" | "circle" | "path") {
            bail!("shadow applies to rect, circle and path leaves only; a {kind} node cannot set it");
        }
        if (!n["backdropBlur"].is_null() || !n["backdropMarkup"].is_null()) && kind != "svg" {
            bail!("backdropBlur and backdropMarkup apply to svg leaves only; a {kind} node cannot set them");
        }
        let backdrop = backdrop_params(n)?;
        if !n["backdropMarkup"].is_null() && n["backdropMarkup"].as_str().is_none() {
            bail!("backdropMarkup must be a string");
        }
        if backdrop.is_some() == n["backdropMarkup"].is_null() {
            bail!("backdropBlur and backdropMarkup must be set together on an svg leaf");
        }
        if !n["compositorBackdropBlur"].is_null() && kind != "svg" {
            bail!("compositorBackdropBlur applies to svg leaves only; a {kind} node cannot set it");
        }
        let compositor_backdrop = backdrop_field_params(n, "compositorBackdropBlur")?;
        if compositor_backdrop.is_some() && (backdrop.is_some() || !n["backdropMarkup"].is_null()) {
            bail!("compositorBackdropBlur cannot be combined with backdropBlur or backdropMarkup on an svg leaf");
        }
        let blur = blur_sigma(n)?;
        let shadow = shadow_params(n)?;
        if !["group", "camera"].contains(&kind) {
            if kind == "shader" {
                self.gpu.effect(
                    target,
                    n["wgsl"].as_str().context(
                        "shader needs WGSL with vs/fs entry points and texture binding 0",
                    )?,
                )?;
            } else if kind == "svg" {
                let markup = n["markup"].as_str().context("svg markup")?;
                if let Some(dir) = env::var_os("LUCENT_DUMP_SVG") {
                    // Debug aid: keep the last document of every frame for offline experiments.
                    let _ = fs::write(Path::new(&dir).join("last.svg"), markup);
                }
                let t_svg = Instant::now();
                let ts = sk::Transform::from_row(
                    transform.sx,
                    transform.ky,
                    transform.kx,
                    transform.sy,
                    transform.tx,
                    transform.ty,
                );
                // The svg leaf blur runs on the rasterised document in device px, so
                // scale the design sigma by the transform stretch, as per-leaf blur does.
                let svg_blur = blur.map(|s| s * max_scale(transform));
                // Backdrop blur region is design rect under the same transform;
                // a rotated or sheared rect has no rounded-rect clip here.
                let backdrop = match (&backdrop, n["backdropMarkup"].as_str()) {
                    (Some(params), Some(backdrop_markup)) => {
                        if transform.kx != 0. || transform.ky != 0. || transform.sx <= 0. || transform.sy <= 0. {
                            bail!("backdropBlur needs an axis-aligned transform with positive scale");
                        }
                        if params.sigma * max_scale(transform) > MAX_BLUR_SIGMA {
                            bail!("backdropBlur sigma exceeds the {MAX_BLUR_SIGMA}px device limit");
                        }
                        let region = [
                            params.rect[0] * transform.sx + transform.tx,
                            params.rect[1] * transform.sy + transform.ty,
                            params.rect[2] * transform.sx,
                            params.rect[3] * transform.sy,
                        ];
                        Some((
                            backdrop_markup,
                            svg::Backdrop {
                                sigma: params.sigma * max_scale(transform),
                                region,
                                radius: params.radius * max_scale(transform),
                            },
                        ))
                    }
                    _ => None,
                };
                // Compositor backdrop (LUCENT-47): same parameter validation
                // and device-space conversion as the leaf-local form, but the
                // blur runs on the target (everything earlier leaves drew)
                // just before this leaf composites over it, below.
                let compositor = match &compositor_backdrop {
                    Some(params) => {
                        if transform.kx != 0.
                            || transform.ky != 0.
                            || transform.sx <= 0.
                            || transform.sy <= 0.
                        {
                            bail!("compositorBackdropBlur needs an axis-aligned transform with positive scale");
                        }
                        if params.sigma * max_scale(transform) > MAX_BLUR_SIGMA {
                            bail!("compositorBackdropBlur sigma exceeds the {MAX_BLUR_SIGMA}px device limit");
                        }
                        let region = [
                            params.rect[0] * transform.sx + transform.tx,
                            params.rect[1] * transform.sy + transform.ty,
                            params.rect[2] * transform.sx,
                            params.rect[3] * transform.sy,
                        ];
                        Some((
                            region,
                            params.radius * max_scale(transform),
                            params.sigma * max_scale(transform),
                        ))
                    }
                    None => None,
                };
                let pixels = self.svg.render(
                    markup,
                    ts,
                    width,
                    height,
                    n.get("grain"),
                    svg_blur,
                    backdrop.as_ref().map(|(m, b)| (*m, b)),
                )?;
                self.prof.add("svg-render", t_svg);
                if let Some((region, radius, sigma)) = compositor {
                    let t_backdrop = Instant::now();
                    self.gpu.blur_target_region(target, region, radius, sigma)?;
                    self.prof.add("compositor-backdrop", t_backdrop);
                }
                let t_composite = Instant::now();
                self.gpu.composite(
                    target,
                    pixels,
                    (width, height),
                    (0, 0, width, height),
                    opacity,
                    blend,
                )?;
                self.prof.add("composite", t_composite);
            } else {
                let t_alloc = Instant::now();
                let mut pix = match self.scratch.take() {
                    Some(p) if p.width() == width && p.height() == height => p,
                    _ => Pixmap::new(width, height).context("frame allocation")?,
                };
                self.prof.add("alloc", t_alloc);
                // Pixels this leaf can touch; everything else in `pix` stays transparent.
                let mut region: Option<Region> = None;
                let t_raster = Instant::now();
                let rgba = color(n["color"].as_str().unwrap_or("#ffffff"))?;
                // `fill` (colour or gradient) paints rect, circle and filled path leaves;
                // strokes and every other leaf use the flat `color`.
                let stroked = kind == "path" && n["stroke"].as_bool().unwrap_or(false);
                let filled = matches!(kind, "rect" | "circle" | "path") && !stroked;
                let paint = match filled.then(|| gradient::paint(n)).transpose()?.flatten() {
                    Some(paint) => paint,
                    None => {
                        let mut paint = Paint::default();
                        paint.set_color_rgba8(rgba[0], rgba[1], rgba[2], rgba[3]);
                        paint
                    }
                };
                let x = v(n, "x", 0.);
                let y = v(n, "y", 0.);
                if let Some(sigma) = blur {
                    let stroke_width = (kind == "path" && n["stroke"].as_bool().unwrap_or(false))
                        .then(|| v(n, "strokeWidth", 1.));
                    let geometry = leaf_geometry(n, kind)?;
                    let mut shadow_layer_data = None;
                    if let Some(sh) = &shadow {
                        // The shadow silhouette comes from the unblurred leaf
                        // alpha, so raster the geometry once without a mask,
                        // derive the layer, then clear before blurred_leaf draws
                        // the leaf itself into the same scratch.
                        match stroke_width {
                            Some(w) => pix.stroke_path(
                                &geometry,
                                &paint,
                                &Stroke {
                                    width: w,
                                    ..Default::default()
                                },
                                transform,
                                None,
                            ),
                            None => pix.fill_path(
                                &geometry,
                                &paint,
                                FillRule::Winding,
                                transform,
                                None,
                            ),
                        }
                        if let Some(source_box) =
                            geometry_source_box(&geometry, stroke_width, transform)
                        {
                            shadow_layer_data = shadow_layer(
                                pix.data(),
                                width,
                                height,
                                source_box,
                                sh,
                                transform,
                                mask.as_deref(),
                            )?;
                            let (x0, y0) = (source_box[0].max(0), source_box[1].max(0));
                            let (x1, y1) = (
                                source_box[2].min(width as i64),
                                source_box[3].min(height as i64),
                            );
                            let stride = width as usize * 4;
                            let data = pix.data_mut();
                            for yy in y0..y1 {
                                data[yy as usize * stride + x0 as usize * 4
                                    ..yy as usize * stride + x1 as usize * 4]
                                    .fill(0);
                            }
                        }
                    }
                    region = blurred_leaf(
                        &mut pix,
                        &geometry,
                        &paint,
                        stroke_width,
                        transform,
                        sigma,
                        mask.as_deref(),
                    )?;
                    if let Some((layer, sregion)) = &shadow_layer_data {
                        underlay_shadow(&mut pix, layer, *sregion);
                        region = union(region, Some(*sregion));
                    }
                } else {
                // With a shadow, the leaf raster stays unmasked so the shadow
                // silhouette follows the full leaf alpha. The clip mask is
                // applied to leaf and shadow together below.
                let raster_mask = if shadow.is_some() { None } else { mask.as_deref() };
                match kind {
                    "rect" => {
                        let r = Rect::from_xywh(x, y, v(n, "width", 0.), v(n, "height", 0.))
                            .context("Invalid rectangle")?;
                        pix.fill_rect(r, &paint, transform, raster_mask);
                        region = r
                            .transform(transform)
                            .and_then(|b| region_of(b, 2., width, height));
                    }
                    "circle" => {
                        let p = PathBuilder::from_circle(x, y, v(n, "radius", 0.))
                            .context("Invalid circle")?;
                        pix.fill_path(&p, &paint, FillRule::Winding, transform, raster_mask);
                        region = p
                            .bounds()
                            .transform(transform)
                            .and_then(|b| region_of(b, 2., width, height));
                    }
                    "path" => {
                        let p = path_commands(n)?;
                        let stroked = n["stroke"].as_bool().unwrap_or(false);
                        // A stroke reaches at most a miter limit (4) of half widths past the
                        // outline, and hairlines are widened to a pixel.
                        let pad = if stroked {
                            2. + 2. * v(n, "strokeWidth", 1.) * max_scale(transform)
                        } else {
                            2.
                        };
                        region = p
                            .bounds()
                            .transform(transform)
                            .and_then(|b| region_of(b, pad, width, height));
                        if stroked {
                            pix.stroke_path(
                                &p,
                                &paint,
                                &Stroke {
                                    width: v(n, "strokeWidth", 1.),
                                    ..Default::default()
                                },
                                transform,
                                raster_mask,
                            );
                        } else {
                            pix.fill_path(
                                &p,
                                &paint,
                                FillRule::Winding,
                                transform,
                                raster_mask,
                            );
                        }
                    }
                    "text" => {
                        let t_shape = Instant::now();
                        let family = n["font"].as_str().unwrap_or("Inter");
                        if !self.families.iter().any(|f| f == family) {
                            bail!("Undeclared font {family}");
                        }
                        let text = n["text"].as_str().context("text")?;
                        let buffer = Self::text_buffer(&mut self.fonts, n, family, text);
                        if buffer.layout_runs().flat_map(|run| run.glyphs).any(|g| {
                            g.glyph_id == 0
                                || self.fonts.db().face(g.font_id).is_none_or(|face| {
                                    !face.families.iter().any(|(name, _)| {
                                        name == family
                                            || n["fallback"].as_array().is_some_and(|f| {
                                                f.iter().any(|v| v.as_str() == Some(name))
                                            })
                                    })
                                })
                        }) {
                            bail!("Missing glyph in embedded font {family}");
                        }
                        self.prof.add("text-shape", t_shape);
                        let first_baseline =
                            buffer.layout_runs().next().map(|r| r.line_y).unwrap_or(0.);
                        let align = n["align"].as_str().unwrap_or("left");
                        let line_width =
                            buffer.layout_runs().next().map(|r| r.line_w).unwrap_or(0.);
                        let anchor = if align == "center" {
                            -line_width / 2.
                        } else if align == "right" {
                            -line_width
                        } else {
                            0.
                        };
                        // Static text with no clip mask reuses its finished
                        // raster; the key covers content, transform and
                        // size, and opacity applies later on the GPU.
                        let cache_key = mask
                            .is_none()
                            .then(|| Self::text_key(n, &transform, width, height));
                        if let Some((hit_region, hit_bytes)) = cache_key
                            .and_then(|k| self.text_cache.get(&k).cloned())
                        {
                            // Repopulate the scratch region; the shared
                            // tail composites and clears as usual.
                            let (l, t, r, b) = hit_region;
                            let stride = width as usize * 4;
                            let row_bytes = (r - l) as usize * 4;
                            let data = pix.data_mut();
                            for (row, y) in (t as usize..b as usize).enumerate() {
                                data[y * stride + l as usize * 4
                                    ..y * stride + r as usize * 4]
                                    .copy_from_slice(
                                        &hit_bytes[row * row_bytes..(row + 1) * row_bytes],
                                    );
                            }
                            region = union(region, Some(hit_region));
                        } else {
                            // cosmic-text emits one callback per pixel; batch
                            // consecutive same-colour pixels of a row into a
                            // single fill. Pixels are bit-identical to one
                            // fill per pixel, with far fewer raster calls.
                            let mut pending: Option<(i32, i32, i32, [u8; 4])> = None;
                            let mut flush = |pending: &mut Option<(i32, i32, i32, [u8; 4])>| {
                                if let Some((py, x0, x1, c)) = pending.take() {
                                    let mut p = Paint::default();
                                    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
                                    if let Some(r) = Rect::from_xywh(
                                        x + anchor + x0 as f32,
                                        y - first_baseline + py as f32,
                                        (x1 - x0) as f32,
                                        1.,
                                    ) {
                                        pix.fill_rect(r, &p, transform, mask.as_deref());
                                        region = union(
                                            region,
                                            r.transform(transform).and_then(|b| {
                                                region_of(b, 2., width, height)
                                            }),
                                        );
                                    }
                                }
                            };
                            buffer.draw(
                                &mut self.fonts,
                                &mut self.swash,
                                Color::rgba(rgba[0], rgba[1], rgba[2], rgba[3]),
                                |px, py, _w, _h, c| {
                                    let c = [c.r(), c.g(), c.b(), c.a()];
                                    match &mut pending {
                                        Some((ry, _, x1, rc))
                                            if *ry == py && *x1 == px && *rc == c =>
                                        {
                                            *x1 = px + 1
                                        }
                                        _ => {
                                            flush(&mut pending);
                                            pending = Some((py, px, px + 1, c));
                                        }
                                    }
                                },
                            );
                            flush(&mut pending);
                            // Store the finished region for identical frames.
                            if let (Some(k), Some(reg)) = (cache_key, region) {
                                let (l, t, r, b) = reg;
                                let stride = width as usize * 4;
                                let data = pix.data();
                                let mut bytes = Vec::with_capacity(
                                    ((r - l) * (b - t) * 4) as usize,
                                );
                                for y in t as usize..b as usize {
                                    bytes.extend_from_slice(
                                        &data[y * stride + l as usize * 4
                                            ..y * stride + r as usize * 4],
                                    );
                                }
                                if self.text_cache.len() >= 64 {
                                    self.text_cache.clear();
                                }
                                self.text_cache.insert(k, (reg, bytes));
                            }
                        }
                    }
                    "image" | "video" => {
                        let file = n["src"].as_str().context("image/video src")?;
                        let source = safe_asset(&self.root, file)?;
                        let src: Arc<Pixmap> = if kind == "video" {
                            let time = v(n, "sourceTime", 0.);
                            // Short CFR clips are fully decoded once; the index
                            // is the first frame covering the timestamp.
                            if let Some(clip) = self.clip(&source) {
                                let len = clip.frames.len() as i64;
                                let idx = ((time as f64 * clip.fps).floor() as i64)
                                    .clamp(0, len - 1)
                                    as usize;
                                clip.frames[idx].clone()
                            } else {
                                // Identical presentation times reuse one decoded frame.
                                let ms = (time * 1000.).round() as i32;
                                if let Some(hit) = self.video.get(&(source.clone(), ms)) {
                                    hit.clone()
                                } else {
                                let mut decoded = None;
                                // A requested timestamp can fall just after a VFR clip's last
                                // presentation timestamp. Walk back by less than a frame on
                                // normal sources and use the last decodable frame at clip end.
                                for step in 0..32 {
                                    let seek =
                                        (time - step as f32 / 120.).max(0.).to_string();
                                    let output = std::process::Command::new("ffmpeg")
                                        .args(["-v", "error", "-ss", &seek, "-i"])
                                        .arg(&source)
                                        .args([
                                            "-frames:v",
                                            "1",
                                            "-f",
                                            "image2pipe",
                                            "-c:v",
                                            "png",
                                            "-",
                                        ])
                                        .output()?;
                                    if !output.status.success() {
                                        bail!(
                                            "Video decode failed at {time:.6}s: {}",
                                            String::from_utf8_lossy(&output.stderr)
                                        );
                                    }
                                    if !output.stdout.is_empty() {
                                        decoded = Some(
                                            image::load_from_memory(&output.stdout)?
                                                .into_rgba8(),
                                        );
                                        break;
                                    }
                                }
                                let pixmap = Arc::new(rgba_to_pixmap(decoded.context(
                                    "No video frame near the requested presentation timestamp",
                                )?)?);
                                if self.video.len() >= 64 {
                                    self.video.clear();
                                }
                                self.video.insert((source, ms), pixmap.clone());
                                pixmap
                            }
                            }
                        } else if let Some(hit) = self.images.get(&source) {
                            hit.clone()
                        } else {
                            let pixmap = Arc::new(rgba_to_pixmap(
                                image::open(&source)?.into_rgba8(),
                            )?);
                            self.images.insert(source, pixmap.clone());
                            pixmap
                        };
                        let (iw, ih) = (src.width(), src.height());
                        let it = transform.pre_translate(x, y).pre_scale(
                            v(n, "width", iw as f32) / iw as f32,
                            v(n, "height", ih as f32) / ih as f32,
                        );
                        pix.draw_pixmap(
                            0,
                            0,
                            src.as_ref().as_ref(),
                            &Default::default(),
                            it,
                            mask.as_deref(),
                        );
                        region = Rect::from_xywh(0., 0., iw as f32, ih as f32)
                            .and_then(|b| b.transform(it))
                            .and_then(|b| region_of(b, 2., width, height));
                    }
                    other => bail!("Unsupported native operation {other}"),
                }
                if let Some(sh) = &shadow {
                    let stroke_width = (kind == "path" && n["stroke"].as_bool().unwrap_or(false))
                        .then(|| v(n, "strokeWidth", 1.));
                    let geometry = leaf_geometry(n, kind)?;
                    if let Some(source_box) = geometry_source_box(&geometry, stroke_width, transform) {
                        if let Some((layer, sregion)) = shadow_layer(
                            pix.data(),
                            width,
                            height,
                            source_box,
                            sh,
                            transform,
                            mask.as_deref(),
                        )? {
                            underlay_shadow(&mut pix, &layer, sregion);
                            region = union(region, Some(sregion));
                            if let (Some(m), Some(r)) = (&mask, region) {
                                apply_mask_region(&mut pix, r, m);
                            }
                        }
                    }
                }
                }
                self.prof.add(
                    if kind == "text" {
                        "raster-text"
                    } else {
                        "raster-other"
                    },
                    t_raster,
                );
                if let Some(region) = region {
                    if self.verify_bbox {
                        check_region(&pix, region, kind)?;
                    }
                    let t_composite = Instant::now();
                    self.gpu
                        .composite(target, pix.data(), (width, height), region, opacity, blend)?;
                    self.prof.add("composite", t_composite);
                    // Leave the scratch pixmap transparent for the next leaf.
                    let (left, top, right, bottom) = region;
                    let stride = width as usize * 4;
                    let data = pix.data_mut();
                    for y in top as usize..bottom as usize {
                        data[y * stride + left as usize * 4..y * stride + right as usize * 4]
                            .fill(0);
                    }
                } else if self.verify_bbox {
                    check_region(&pix, (0, 0, 0, 0), kind)?;
                }
                self.scratch = Some(pix);
            }
        }
        for child in n["children"].as_array().into_iter().flatten() {
            self.node(child, target, transform, opacity, mask.clone())?;
        }
        Ok(())
    }
    fn render_target(
        &mut self,
        graph: &Value,
        width: u32,
        height: u32,
        design: &Value,
        fit: &str,
    ) -> Result<wgpu::Texture> {
        if width == 0
            || height == 0
            || width > self.gpu.info["maxDimensions"].as_u64().unwrap_or(0) as u32
            || height > self.gpu.info["maxDimensions"].as_u64().unwrap_or(0) as u32
        {
            bail!("Requested dimensions exceed native adapter limit");
        }
        let target = self.gpu.texture(
            width,
            height,
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::COPY_SRC
                | wgpu::TextureUsages::TEXTURE_BINDING,
            wgpu::TextureFormat::Rgba16Float,
            &[],
        );
        let view = target.create_view(&Default::default());
        let bg = color(graph["background"].as_str().unwrap_or("#000000"))?;
        let mut encoder = self.gpu.device.create_command_encoder(&Default::default());
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: linear(bg[0] as f32 / 255.) as f64,
                            g: linear(bg[1] as f32 / 255.) as f64,
                            b: linear(bg[2] as f32 / 255.) as f64,
                            a: 1.,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
        }
        self.gpu.queue.submit(Some(encoder.finish()));
        let dw = v(design, "width", width as f32);
        let dh = v(design, "height", height as f32);
        let scale = if fit == "fill" {
            (width as f32 / dw).max(height as f32 / dh)
        } else {
            (width as f32 / dw).min(height as f32 / dh)
        };
        let transform = if fit == "stretch" {
            Transform::from_scale(width as f32 / dw, height as f32 / dh)
        } else {
            Transform::from_translate(
                (width as f32 - dw * scale) / 2.,
                (height as f32 - dh * scale) / 2.,
            )
            .pre_scale(scale, scale)
        };
        self.node(graph, &target, transform, 1., None)?;
        Ok(target)
    }
    fn render_linear(
        &mut self,
        graph: &Value,
        width: u32,
        height: u32,
        design: &Value,
        fit: &str,
    ) -> Result<Vec<u8>> {
        let target = self.render_target(graph, width, height, design, fit)?;
        let t_read = Instant::now();
        let bytes = self.gpu.read(&target, 8)?;
        self.prof.add("readback", t_read);
        // Frame stage order: bloom first, then frame post, then grain.
        let bytes = match graph.get("bloom") {
            Some(bloom) if !bloom.is_null() => apply_frame_bloom(bytes, bloom, width, height)?,
            _ => bytes,
        };
        let bytes = match graph.get("post") {
            Some(post) if !post.is_null() => apply_frame_post(bytes, post, width, height)?,
            _ => bytes,
        };
        if let Some(grain) = graph.get("grain") {
            apply_frame_grain(bytes, grain, width, height)
        } else {
            Ok(bytes)
        }
    }
    pub(crate) fn render(
        &mut self,
        graph: &Value,
        width: u32,
        height: u32,
        design: &Value,
        fit: &str,
    ) -> Result<Vec<u8>> {
        let bytes = self.render_linear(graph, width, height, design, fit)?;
        let mut values = vec![0f32; (width * height * 3) as usize];
        for (pixel, half) in values.chunks_exact_mut(3).zip(bytes.chunks_exact(8)) {
            for c in 0..3 {
                pixel[c] = f16::from_le_bytes([half[c * 2], half[c * 2 + 1]]).to_f32();
            }
        }
        encode_frame(&values, width, height)
    }
    /// Preview-only fast path: the linear working target is encoded to
    /// sRGB8 by a GPU presentation pass through the exact transfer table.
    /// No CPU conversion and no 16-bit readback; export pixels are untouched.
    pub(crate) fn preview(
        &mut self,
        graph: &Value,
        width: u32,
        height: u32,
        design: &Value,
        fit: &str,
    ) -> Result<Vec<u8>> {
        let target = self.render_target(graph, width, height, design, fit)?;
        let t_post = Instant::now();
        let out = self.gpu.present(&target, width, height)?;
        self.prof.add("preview-post", t_post);
        Ok(out)
    }
    pub(crate) fn sampled(
        &mut self,
        graphs: &[Value],
        width: u32,
        height: u32,
        design: &Value,
        fit: &str,
        ss: u32,
    ) -> Result<Vec<u8>> {
        if graphs.is_empty()
            || ss == 0
            || ss > 4
            || u64::from(width) * u64::from(height) * u64::from(ss * ss) > 33_554_432
        {
            bail!("Native sampling exceeds the 32-megapixel working-frame limit");
        }
        if graphs.len() == 1 && ss == 1 {
            let t_linear = Instant::now();
            let bytes = self.render_linear(&graphs[0], width, height, design, fit)?;
            self.prof.add("render_linear+readback", t_linear);
            let t_encode = Instant::now();
            let png = encode_frame_f16(&bytes, &self.encode_lut, width, height);
            self.prof.add("png-encode", t_encode);
            return png;
        }
        let mut sum = vec![0f32; (width * height * 3) as usize];
        let sw = width * ss;
        let weight = 1.0 / (graphs.len() as f32 * (ss * ss) as f32);
        for graph in graphs {
            let t_linear = Instant::now();
            let bytes = self.render_linear(graph, sw, height * ss, design, fit)?;
            self.prof.add("render_linear+readback", t_linear);
            let t_accumulate = Instant::now();
            for y in 0..height * ss {
                for x in 0..sw {
                    let src = ((y * sw + x) * 8) as usize;
                    let dst = (((y / ss) * width + x / ss) * 3) as usize;
                    for c in 0..3 {
                        sum[dst + c] +=
                            f16::from_le_bytes([bytes[src + c * 2], bytes[src + c * 2 + 1]])
                                .to_f32()
                                * weight;
                    }
                }
            }
            self.prof.add("accumulate", t_accumulate);
        }
        let t_encode = Instant::now();
        let png = encode_frame(&sum, width, height);
        self.prof.add("png-encode", t_encode);
        png
    }
    pub(crate) fn flush_profile(&mut self) {
        if self.prof.enabled {
            eprintln!("gpu-wait={:.1}ms", self.gpu.gpu_wait.as_secs_f64() * 1e3);
        }
        self.gpu.gpu_wait = Duration::ZERO;
        self.prof.flush();
    }
}
/// Frame-level bloom: bright pass with a soft luminance knee, separable
/// Gaussian blur at quarter resolution, bilinear upsample, then additive
/// composite over the linear frame. Operates once on the composited
/// RGBA16F frame before frame post, frame grain and sRGB encoding; alpha is untouched
/// and results are not clamped here (encoding clamps). Strength 0 returns
/// the input bytes unchanged after validation.
fn apply_frame_bloom(
    mut bytes: Vec<u8>,
    bloom: &Value,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let invalid = || anyhow::anyhow!("Invalid frame bloom parameters");
    let obj = bloom.as_object().ok_or_else(invalid)?;
    if obj.keys().any(|k| !["threshold", "strength", "radius"].contains(&k.as_str())) {
        return Err(invalid());
    }
    let num = |key: &str, default: f64| -> Result<f64> {
        match obj.get(key) {
            None => Ok(default),
            Some(v) => v.as_f64().ok_or_else(invalid),
        }
    };
    let (threshold, strength, radius) = (num("threshold", 0.75)?, num("strength", 0.6)?, num("radius", 16.)?);
    if !threshold.is_finite()
        || !(0.0..=1.0).contains(&threshold)
        || !strength.is_finite()
        || !(0.0..=4.0).contains(&strength)
        || !radius.is_finite()
        || !(0.0..=64.0).contains(&radius)
    {
        return Err(invalid());
    }
    if strength == 0. {
        return Ok(bytes);
    }
    let (threshold, strength, radius) = (threshold as f32, strength as f32, radius as f32);
    let decode = |data: &[u8], x: u32, y: u32| -> [f32; 3] {
        let i = (y * width + x) as usize * 8;
        [0, 1, 2].map(|c| f16::from_le_bytes([data[i + c * 2], data[i + c * 2 + 1]]).to_f32())
    };
    let knee = |lum: f32| -> f32 {
        if threshold >= 1. {
            return if lum >= 1. { 1. } else { 0. };
        }
        let t = ((lum - threshold) / (1. - threshold)).clamp(0., 1.);
        t * t * (3. - 2. * t)
    };
    let (qw, qh) = ((width + 3) / 4, (height + 3) / 4);
    let mut small = vec![0f32; (qw * qh * 3) as usize];
    for by in 0..qh {
        for bx in 0..qw {
            let mut acc = [0f32; 3];
            let mut count = 0f32;
            for dy in 0..4 {
                for dx in 0..4 {
                    let (x, y) = (bx * 4 + dx, by * 4 + dy);
                    if x >= width || y >= height {
                        continue;
                    }
                    let rgb = decode(&bytes, x, y);
                    let lum = rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722;
                    let k = knee(lum);
                    for c in 0..3 {
                        acc[c] += rgb[c] * k;
                    }
                    count += 1.;
                }
            }
            if count > 0. {
                let o = (by * qw + bx) as usize * 3;
                for c in 0..3 {
                    small[o + c] = acc[c] / count;
                }
            }
        }
    }
    let sigma = radius / 4.;
    let rq = (3. * sigma).ceil() as i64;
    let kernel: Vec<f32> = if rq == 0 {
        vec![1.]
    } else {
        let s = sigma as f64;
        let w: Vec<f64> = (-rq..=rq)
            .map(|i| (-((i * i) as f64) / (2. * s * s)).exp())
            .collect();
        let total: f64 = w.iter().sum();
        w.into_iter().map(|x| (x / total) as f32).collect()
    };
    let taps = 2 * rq as usize + 1;
    let work = (qw as u64 * qh as u64) * taps as u64 * 2 * 3;
    if work > MAX_BLUR_WORK {
        bail!("bloom needs {work} channel taps, above the {MAX_BLUR_WORK} limit");
    }
    let sample = |data: &[f32], x: i64, y: i64| -> [f32; 3] {
        let x = x.clamp(0, qw as i64 - 1) as usize;
        let y = y.clamp(0, qh as i64 - 1) as usize;
        let o = (y * qw as usize + x) * 3;
        [data[o], data[o + 1], data[o + 2]]
    };
    let mut mid = vec![0f32; small.len()];
    for y in 0..qh as i64 {
        for x in 0..qw as i64 {
            let mut acc = [0f32; 3];
            for (j, w) in kernel.iter().enumerate() {
                let s = sample(&small, x + j as i64 - rq, y);
                for c in 0..3 {
                    acc[c] += w * s[c];
                }
            }
            let o = (y as usize * qw as usize + x as usize) * 3;
            mid[o..o + 3].copy_from_slice(&acc);
        }
    }
    let mut blurred = vec![0f32; small.len()];
    for y in 0..qh as i64 {
        for x in 0..qw as i64 {
            let mut acc = [0f32; 3];
            for (k2, w) in kernel.iter().enumerate() {
                let s = sample(&mid, x, y + k2 as i64 - rq);
                for c in 0..3 {
                    acc[c] += w * s[c];
                }
            }
            let o = (y as usize * qw as usize + x as usize) * 3;
            blurred[o..o + 3].copy_from_slice(&acc);
        }
    }
    for y in 0..height {
        for x in 0..width {
            let qx = ((x as f32 + 0.5) / 4. - 0.5).clamp(0., (qw - 1) as f32);
            let qy = ((y as f32 + 0.5) / 4. - 0.5).clamp(0., (qh - 1) as f32);
            let (x0, y0) = (qx.floor() as i64, qy.floor() as i64);
            let (fx, fy) = (qx - x0 as f32, qy - y0 as f32);
            let mut bloom_rgb = [0f32; 3];
            for (dx, dy, wgt) in [
                (0i64, 0i64, (1. - fx) * (1. - fy)),
                (1, 0, fx * (1. - fy)),
                (0, 1, (1. - fx) * fy),
                (1, 1, fx * fy),
            ] {
                let s = sample(&blurred, x0 + dx, y0 + dy);
                for c in 0..3 {
                    bloom_rgb[c] += wgt * s[c];
                }
            }
            let i = (y * width + x) as usize * 8;
            for c in 0..3 {
                let v = decode(&bytes, x, y)[c] + bloom_rgb[c] * strength;
                bytes[i + c * 2..i + c * 2 + 2].copy_from_slice(&f16::from_f32(v).to_le_bytes());
            }
        }
    }
    Ok(bytes)
}

/// Frame-level post stack: chromatic aberration, then vignette. Runs after
/// bloom and before frame grain. Operates once
/// on the composited linear-light RGBA16F frame, before frame grain and before
/// sRGB encoding. Alpha is untouched. Distance is measured from the frame
/// center in texel space, normalized so a corner texel is near 1. Aberration
/// samples red and blue at plus and minus a radial offset of `amount` pixels
/// scaled by distance squared, with green sampled at the center. Vignette
/// mixes toward its color by `strength` times a smoothstep from `start` to the
/// corner distance. Zero amount and zero strength return the input unchanged
/// after validation.
fn apply_frame_post(
    mut bytes: Vec<u8>,
    post: &Value,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let invalid = || anyhow::anyhow!("Invalid frame post parameters");
    let obj = post.as_object().ok_or_else(invalid)?;
    if obj.keys().any(|k| k != "vignette" && k != "chromaticAberration") {
        return Err(invalid());
    }
    let mut amount = 0.0f32;
    if let Some(c) = obj.get("chromaticAberration") {
        let c = c.as_object().ok_or_else(invalid)?;
        if c.keys().any(|k| k != "amount") {
            return Err(invalid());
        }
        let a = c.get("amount").and_then(Value::as_f64).unwrap_or(4.0);
        if !a.is_finite() || !(0.0..=64.0).contains(&a) {
            return Err(invalid());
        }
        amount = a as f32;
    }
    let mut vignette: Option<(f32, f32, [f32; 3])> = None;
    if let Some(v) = obj.get("vignette") {
        let v = v.as_object().ok_or_else(invalid)?;
        if v.keys().any(|k| !["strength", "start", "color"].contains(&k.as_str())) {
            return Err(invalid());
        }
        let strength = v.get("strength").and_then(Value::as_f64).unwrap_or(0.4);
        let start = v.get("start").and_then(Value::as_f64).unwrap_or(0.55);
        let color_str = v.get("color").and_then(Value::as_str).unwrap_or("#000000");
        if !strength.is_finite()
            || !(0.0..=1.0).contains(&strength)
            || !start.is_finite()
            || start < 0.0
            || start >= 1.0
            || color_str.len() != 7
        {
            return Err(invalid());
        }
        let rgb8 = color(color_str).map_err(|_| invalid())?;
        vignette = Some((
            strength as f32,
            start as f32,
            [0, 1, 2].map(|i| linear(rgb8[i] as f32 / 255.0)),
        ));
    }
    let strength = vignette.map(|v| v.0).unwrap_or(0.0);
    if amount == 0.0 && strength == 0.0 {
        return Ok(bytes);
    }
    let (w, h) = (width as f32, height as f32);
    let aspect = w / h;
    let denom = (aspect * aspect + 1.0).sqrt();
    let src = if amount > 0.0 { bytes.clone() } else { Vec::new() };
    let sample = |data: &[u8], x: i32, y: i32, c: usize| -> f32 {
        let x = x.clamp(0, width as i32 - 1) as usize;
        let y = y.clamp(0, height as i32 - 1) as usize;
        let i = (y * width as usize + x) * 8 + c * 2;
        f16::from_le_bytes([data[i], data[i + 1]]).to_f32()
    };
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let dx = x as f32 + 0.5 - w / 2.0;
            let dy = y as f32 + 0.5 - h / 2.0;
            let nx = dx / (w / 2.0);
            let ny = dy / (h / 2.0);
            let dist = (((nx * aspect) * (nx * aspect) + ny * ny).sqrt() / denom).min(1.0);
            let ci = (y as usize * width as usize + x as usize) * 8;
            let alpha = if amount > 0.0 {
                sample(&src, x, y, 3)
            } else {
                f16::from_le_bytes([bytes[ci + 6], bytes[ci + 7]]).to_f32()
            };
            let mut rgb = [0.0f32; 3];
            if amount > 0.0 {
                let len = (dx * dx + dy * dy).sqrt();
                let scale = if len > 0.0 {
                    amount * dist * dist / len
                } else {
                    0.0
                };
                let ox = dx * scale;
                let oy = dy * scale;
                rgb[0] = sample(&src, (x as f32 + ox).round() as i32, (y as f32 + oy).round() as i32, 0);
                rgb[1] = sample(&src, x, y, 1);
                rgb[2] = sample(&src, (x as f32 - ox).round() as i32, (y as f32 - oy).round() as i32, 2);
            } else {
                for c in 0..3 {
                    rgb[c] = f16::from_le_bytes([bytes[ci + c * 2], bytes[ci + c * 2 + 1]]).to_f32();
                }
            }
            if let Some((s, start, color)) = vignette {
                if s > 0.0 {
                    let t = ((dist - start) / (1.0 - start)).clamp(0.0, 1.0);
                    let k = s * t * t * (3.0 - 2.0 * t);
                    for c in 0..3 {
                        rgb[c] += (color[c] * alpha - rgb[c]) * k;
                    }
                }
            }
            for c in 0..3 {
                bytes[ci + c * 2..ci + c * 2 + 2]
                    .copy_from_slice(&f16::from_f32(rgb[c]).to_le_bytes());
            }
        }
    }
    Ok(bytes)
}

/// Frame-level film grain, shared with the `svg` leaf routine: a small noise
/// canvas indexed by the output frame, scaled up without smoothing and blended
/// with `overlay` in linear light. Operates on the RGBA16F linear-light frame;
/// alpha is untouched. Opacity 0 returns the input bytes unchanged.
fn apply_frame_grain(
    mut bytes: Vec<u8>,
    grain: &Value,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    let opacity = grain["opacity"].as_f64().unwrap_or(0.055);
    let gw = grain["width"].as_u64().unwrap_or(320) as usize;
    let gh = grain["height"].as_u64().unwrap_or(180) as usize;
    let seed = grain["seed"]
        .as_i64()
        .context("grain seed must be an integer")?;
    let frame = grain["frame"]
        .as_i64()
        .context("grain frame must be an integer")?;
    if !opacity.is_finite()
        || !(0.0..=1.0).contains(&opacity)
        || gw == 0
        || gh == 0
        || gw > 4096
        || gh > 4096
        || gw.saturating_mul(gh) > 1_048_576
        || !(i32::MIN as i64..=i32::MAX as i64).contains(&seed)
        || !(0..=i32::MAX as i64).contains(&frame)
    {
        bail!("Invalid frame grain parameters");
    }
    if opacity == 0.0 {
        return Ok(bytes);
    }
    let seed = seed as i32;
    let frame = frame as i32;
    for (i, px) in bytes.chunks_exact_mut(8).enumerate() {
        let x = i % width as usize;
        let y = i / width as usize;
        let ni = (y * gh / height as usize) * gw + x * gw / width as usize;
        let n = (ni as i32)
            .wrapping_add(seed.wrapping_add(frame))
            .wrapping_mul(0x9E37_79B1_u32 as i32) as u32;
        let noise = (n >> 24) as f32 / 255.0;
        for c in 0..3 {
            let d = f16::from_le_bytes([px[c * 2], px[c * 2 + 1]]).to_f32();
            let overlay = if d <= 0.5 {
                2.0 * d * noise
            } else {
                1.0 - 2.0 * (1.0 - d) * (1.0 - noise)
            };
            px[c * 2..c * 2 + 2].copy_from_slice(
                &f16::from_f32(d + (overlay - d) * opacity as f32).to_le_bytes(),
            );
        }
    }
    Ok(bytes)
}

fn encode_frame(values: &[f32], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(values.len() / 3 * 4);
    for values in values.chunks_exact(3) {
        out.extend(values.iter().map(|v| (encoded(*v) * 65535.).round() as u16));
        out.push(65535);
    }
    png16(&out, width, height)
}
/// Encode straight from linear f16 RGBA bytes. Equivalent to `encode_frame` on a single
/// unscaled sample, because every value is exactly an f16 and `lut` maps each of the
/// 65,536 bit patterns through the same sRGB encoding.
fn encode_frame_f16(bytes: &[u8], lut: &[u16], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for px in bytes.chunks_exact(8) {
        for c in 0..3 {
            out.push(lut[u16::from_le_bytes([px[c * 2], px[c * 2 + 1]]) as usize]);
        }
        out.push(65535);
    }
    png16(&out, width, height)
}
pub(crate) fn srgb_lut() -> Vec<u16> {
    (0..=u16::MAX)
        .map(|bits| (encoded(f16::from_bits(bits).to_f32()) * 65535.).round() as u16)
        .collect()
}
/// Frames are intermediate data (cached, decoded again by the encoder), so favour speed
/// over file size; the pixels are identical at any compression level.
fn png16(samples: &[u16], width: u32, height: u32) -> Result<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    use image::ImageEncoder;
    let mut png = io::Cursor::new(vec![]);
    PngEncoder::new_with_quality(&mut png, CompressionType::Fast, FilterType::Sub).write_image(
        bytemuck::cast_slice(samples),
        width,
        height,
        image::ExtendedColorType::Rgba16,
    )?;
    Ok(png.into_inner())
}
pub fn capabilities() -> Result<()> {
    println!("{}", Gpu::new()?.info);
    Ok(())
}

pub(crate) fn validate_native_scenes(scenes: &Value, capabilities: &Value) -> Result<()> {
    let supported = capabilities["features"]
        .as_array()
        .context("native renderer features")?;
    for scene in scenes.as_array().context("film scenes")? {
        let id = scene["id"].as_str().unwrap_or("unknown");
        if scene["renderer"] == "browser-only" {
            bail!("Scene {id} is browser-only and cannot run in the native renderer");
        }
        for required in scene["requires"].as_array().into_iter().flatten() {
            let required = required.as_str().context("scene capability name")?;
            if !supported
                .iter()
                .any(|feature| feature.as_str() == Some(required))
            {
                bail!("Scene {id} requires unsupported native capability: {required}");
            }
        }
    }
    Ok(())
}

pub fn server(bundle: &str, manifest: &str) -> Result<()> {
    let manifest_path = Path::new(manifest).canonicalize()?;
    let root = manifest_path.parent().context("project root")?;
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let mut renderer = Renderer::new(root, &manifest)?;
    let (_runtime, context, deadline) = vm(bundle, Some(renderer.font_db()))?;

    let timeline=context.with(|ctx|ctx.eval::<String,_>("JSON.stringify({total:__film.duration,scenes:__film.scenes.map(s=>({id:s.id,start:s.start,dur:s.duration,renderer:s.renderer,requires:s.requires,dependencies:s.dependencies,caps:s.caps,implementation:String(s.frame)}))})"))?;
    let timeline_value: Value = serde_json::from_str(&timeline)?;
    validate_native_scenes(&timeline_value["scenes"], &renderer.gpu.info)?;
    let stdin = io::stdin();
    let mut stdout = io::BufWriter::new(io::stdout().lock());
    let header = json!({"timeline":timeline_value,"capabilities":renderer.gpu.info});
    let bytes = serde_json::to_vec(&header)?;
    stdout.write_all(&(bytes.len() as u32).to_le_bytes())?;
    stdout.write_all(&bytes)?;
    stdout.flush()?;
    for line in stdin.lock().lines() {
        let request: Value = serde_json::from_str(&line?)?;
        let time = request["time"].as_f64().context("timestamp")?;
        if !time.is_finite() {
            bail!("Invalid timestamp");
        }
        let mb = request["mb"].as_u64().unwrap_or(1) as u32;
        let ss = request["ss"].as_u64().unwrap_or(1) as u32;
        let fps = request["fps"].as_f64().unwrap_or(30.);
        let shutter = request["shutter"].as_f64().unwrap_or(0.5);
        // The output frame index, when the caller supplies one, so frame-keyed
        // effects (grain) follow the rendered frame rather than being re-derived
        // from the timestamp at some assumed rate. Absent means derive from time.
        let frame_arg = match request.get("frame") {
            Some(Value::Number(n)) => match n.as_i64() {
                Some(f) if f >= 0 => f.to_string(),
                _ => bail!("Invalid frame index"),
            },
            Some(_) => bail!("Invalid frame index"),
            None => "undefined".to_owned(),
        };
        if mb == 0
            || mb > 32
            || !fps.is_finite()
            || fps <= 0.
            || !shutter.is_finite()
            || !(0.0..=1.0).contains(&shutter)
        {
            bail!("Invalid sampling settings");
        }
        let total = context.with(|ctx| ctx.eval::<f64, _>("__film.duration"))?;
        let mut graphs = Vec::new();
        for sample in 0..mb {
            let t = (time
                + if mb > 1 {
                    (sample as f64 / (mb - 1) as f64 - 0.5) * shutter / fps
                } else {
                    0.
                })
            .clamp(0., (total - 1e-6).max(0.));
            *deadline.lock().unwrap() = Instant::now() + Duration::from_secs(5);
            let script = format!("JSON.stringify(__graph({t}, {fps}, {frame_arg}))");
            let t_js = Instant::now();
            let json = context.with(|ctx| ctx.eval::<String, _>(script))?;
            renderer.prof.add("js-frame", t_js);
            let t_parse = Instant::now();
            let mut graph: Value = serde_json::from_str(&json)?;
            renderer.prof.add("graph-parse", t_parse);
            prepare_clips(&mut graph, t as f32)?;
            graphs.push(graph);
        }
        let png = renderer.sampled(
            &graphs,
            request["width"].as_u64().context("width")? as u32,
            request["height"].as_u64().context("height")? as u32,
            &manifest["design"],
            request["fit"].as_str().unwrap_or("fit"),
            ss,
        )?;
        renderer.flush_profile();
        stdout.write_all(&(png.len() as u32).to_le_bytes())?;
        stdout.write_all(&png)?;
        stdout.flush()?;
    }
    Ok(())
}

pub(crate) fn prepare_clips(n: &mut Value, time: f32) -> Result<()> {
    let time = v(n, "time", time);
    if n["type"] == "video" {
        let rate = v(n, "rate", 1.);
        if !rate.is_finite() || rate <= 0. {
            bail!("Video rate must be positive");
        }
        let mut local = time.max(0.) * rate;
        if n["loop"].as_bool().unwrap_or(false) {
            let duration = v(n, "duration", 0.);
            if duration <= 0. {
                bail!("Loop requires a positive video duration");
            }
            local = local.rem_euclid(duration);
        }
        n["sourceTime"] = json!(v(n, "trim", 0.) + local);
    }
    for child in n["children"].as_array_mut().into_iter().flatten() {
        prepare_clips(child, time)?;
    }
    Ok(())
}

pub(crate) fn vm(
    bundle: &str,
    fonts: Option<FontDb>,
) -> Result<(Runtime, Context, Arc<Mutex<Instant>>)> {
    let runtime = Runtime::new()?;
    let deadline = Arc::new(Mutex::new(Instant::now() + Duration::from_secs(5)));
    let interrupt = deadline.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        Instant::now() > *interrupt.lock().unwrap()
    })));
    runtime.set_memory_limit(128 * 1024 * 1024);
    runtime.set_max_stack_size(1024 * 1024);
    let context = Context::full(&runtime)?;
    context.with(|ctx| -> rquickjs::Result<()> {
        ctx.eval::<(), _>(
            "Math.random=()=>{throw new Error('Use seeded engine RNG')};globalThis.Date=undefined;",
        )?;
        if let Some(fonts) = fonts {
            let glyph_fonts = fonts.clone();
            ctx.globals().set(
                "__has_glyph",
                rquickjs::Function::new(ctx.clone(), move |family: String, code: u32| {
                    svg::has_glyph(&glyph_fonts, &family, code)
                }),
            )?;
            // getComputedTextLength for scripts that lay text out themselves.
            ctx.globals().set(
                "__measure_text",
                rquickjs::Function::new(
                    ctx.clone(),
                    move |text: String, family: String, weight: f64, size: f64, spacing: f64| {
                        svg::measure_text(
                            &fonts,
                            &text,
                            &family,
                            weight as u16,
                            size as f32,
                            spacing as f32,
                        ) as f64
                    },
                ),
            )?;
        }
        ctx.eval::<(), _>(fs::read_to_string(bundle).unwrap_or_default())?;
        ctx.eval::<(), _>(
            "globalThis.__film=FilmBundle.default;globalThis.__graph=FilmBundle.graph;",
        )
    })?;
    Ok((runtime, context, deadline))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_fonts() -> FontSystem {
        let mut db = cosmic_text::fontdb::Database::new();
        db.load_font_data(
            fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/examples/conformance/DejaVuSans.ttf"
            ))
            .expect("conformance font"),
        );
        FontSystem::new_with_locale_and_db("en-US".into(), db)
    }

    fn line_width(fonts: &mut FontSystem, n: &Value) -> f32 {
        let text = n["text"].as_str().expect("text");
        let buffer = Renderer::text_buffer(fonts, n, "DejaVu Sans", text);
        buffer.layout_runs().next().map(|r| r.line_w).unwrap_or(0.)
    }

    #[test]
    fn spaced_line_is_wider_by_spacing_per_character() {
        let mut fonts = test_fonts();
        let text = "TRACKED TYPE";
        let chars = text.chars().count() as f32;
        let plain = json!({"type":"text","text":text,"font":"DejaVu Sans","size":28.0});
        let spaced =
            json!({"type":"text","text":text,"font":"DejaVu Sans","size":28.0,"letterSpacing":4.0});
        let (plain_w, spaced_w) = (
            line_width(&mut fonts, &plain),
            line_width(&mut fonts, &spaced),
        );
        assert!(spaced_w > plain_w, "spaced {spaced_w} vs plain {plain_w}");
        let expected = 4.0 * chars;
        assert!(
            (spaced_w - plain_w - expected).abs() < 1.0,
            "spaced {spaced_w} vs plain {plain_w}, expected +{expected}"
        );
    }

    #[test]
    fn zero_spacing_matches_absent_prop() {
        let mut fonts = test_fonts();
        let plain = json!({"type":"text","text":"TRACKED TYPE","font":"DejaVu Sans","size":28.0});
        let zero = json!({"type":"text","text":"TRACKED TYPE","font":"DejaVu Sans","size":28.0,"letterSpacing":0.0});
        assert_eq!(
            line_width(&mut fonts, &plain),
            line_width(&mut fonts, &zero)
        );
    }

    #[test]
    fn linear_premult_conversion_matches_srgb8_domain() {
        // Opaque white/black, a mid linear grey at full alpha (encoded 0.25 is
        // about 137/255), a half-alpha white (premultiplied: rgb bytes equal
        // the alpha byte), and a fully transparent texel with stray colour.
        let px = |rgba: [f32; 4]| {
            let mut out = Vec::new();
            for v in rgba {
                out.extend_from_slice(&f16::from_f32(v).to_le_bytes());
            }
            out
        };
        let mut bytes = Vec::new();
        for p in [
            [1., 1., 1., 1.],
            [0., 0., 0., 1.],
            [0.25, 0.25, 0.25, 1.],
            [0.5, 0.5, 0.5, 0.5],
            [0.75, 0., 0., 0.],
        ] {
            bytes.extend(px(p));
        }
        let out = linear_premult_to_srgb8(&bytes);
        let get = |i: usize| &out[i * 4..i * 4 + 4];
        assert_eq!(get(0), &[255, 255, 255, 255]);
        assert_eq!(get(1), &[0, 0, 0, 255]);
        assert!(
            get(2)[0] > 130 && get(2)[0] < 145,
            "encoded grey {:?}",
            get(2)
        );
        assert!(
            get(3).iter().all(|v| *v >= 127 && *v <= 128),
            "{:?}",
            get(3)
        );
        assert_eq!(get(4), &[0, 0, 0, 0]);
    }

    #[test]
    fn compositor_backdrop_params_share_strict_validation() {
        let good = json!({"compositorBackdropBlur": {"sigma": 3, "x": 1, "y": 2, "width": 30, "height": 20, "radius": 6}});
        assert!(backdrop_field_params(&good, "compositorBackdropBlur")
            .unwrap()
            .is_some());
        for bad in [
            json!({"compositorBackdropBlur": {"sigma": "3", "x": 1, "y": 2, "width": 30, "height": 20}}),
            json!({"compositorBackdropBlur": {"sigma": 3, "x": 1, "y": 2, "width": 30, "height": 20, "radius": "6"}}),
            json!({"compositorBackdropBlur": {"sigma": 3, "x": 1, "y": 2, "width": 30, "height": 20, "bogus": 1}}),
            json!({"compositorBackdropBlur": {"sigma": 3}}),
            json!({"compositorBackdropBlur": {"sigma": -1, "x": 1, "y": 2, "width": 30, "height": 20}}),
            json!({"compositorBackdropBlur": 3}),
        ] {
            let err = match backdrop_field_params(&bad, "compositorBackdropBlur") {
                Ok(_) => panic!("accepted hostile compositorBackdropBlur {bad}"),
                Err(e) => e,
            };
            assert!(err.to_string().contains("compositorBackdropBlur"), "{err}");
        }
        assert!(backdrop_field_params(&json!({}), "compositorBackdropBlur")
            .unwrap()
            .is_none());
        let null = json!({"compositorBackdropBlur": null});
        assert!(backdrop_field_params(&null, "compositorBackdropBlur")
            .unwrap()
            .is_none());
    }

    #[test]
    fn cache_key_covers_letter_spacing() {
        let plain = json!({"type":"text","text":"TRACKED TYPE","font":"DejaVu Sans","size":28.0});
        let spaced = json!({"type":"text","text":"TRACKED TYPE","font":"DejaVu Sans","size":28.0,"letterSpacing":4.0});
        let transform = Transform::identity();
        assert_ne!(
            Renderer::text_key(&plain, &transform, 640, 360),
            Renderer::text_key(&spaced, &transform, 640, 360)
        );
    }

    /// The render-to-encoder hand-off reads the fast f16 encoder when a frame
    /// is a single unscaled sample. It must produce exactly the PNG bytes of
    /// the reference f32 encoder, not merely a close match, because that PNG
    /// is both the cache entry and the encoder input.
    #[test]
    fn fast_f16_encode_is_byte_identical_to_reference() {
        let width = 256u32;
        let height = 256u32;
        let mut values = Vec::with_capacity((width * height * 3) as usize);
        let mut rgba = Vec::with_capacity((width * height * 8) as usize);
        for pixel in 0..width * height {
            for channel in 0..3 {
                // Cover every half bit pattern three times, including
                // subnormals, negative zero and non-finite values.
                let bits = ((pixel * 3 + channel) % 65536) as u16;
                values.push(f16::from_bits(bits).to_f32());
                rgba.extend_from_slice(&bits.to_le_bytes());
            }
            rgba.extend_from_slice(&f16::from_f32(1.).to_le_bytes());
        }
        let reference = encode_frame(&values, width, height).expect("reference encode");
        let fast = encode_frame_f16(&rgba, &srgb_lut(), width, height).expect("fast encode");
        assert_eq!(
            reference, fast,
            "fast f16 PNG must be byte-identical to the reference encoder"
        );
        let decoded_reference = image::load_from_memory(&reference)
            .expect("decode reference")
            .into_rgba16()
            .into_raw();
        let decoded_fast = image::load_from_memory(&fast)
            .expect("decode fast")
            .into_rgba16()
            .into_raw();
        assert_eq!(
            decoded_reference, decoded_fast,
            "decoded hand-off pixels must be identical"
        );
    }

    fn bloom_frame(width: u32, height: u32, px: impl Fn(u32, u32) -> [f32; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for y in 0..height {
            for x in 0..width {
                for v in px(x, y) {
                    bytes.extend_from_slice(&f16::from_f32(v).to_le_bytes());
                }
            }
        }
        bytes
    }

    fn post_frame(width: u32, height: u32, px: impl Fn(u32, u32) -> [f32; 4]) -> Vec<u8> {
        bloom_frame(width, height, px)
    }

    fn bloom_px(bytes: &[u8], width: u32, x: u32, y: u32) -> [f32; 3] {
        let i = (y * width + x) as usize * 8;
        [0, 1, 2].map(|c| f16::from_le_bytes([bytes[i + c * 2], bytes[i + c * 2 + 1]]).to_f32())
    }

    #[test]
    fn bloom_strength_zero_is_identity() {
        let frame = bloom_frame(16, 12, |x, y| {
            let v = ((x + y) % 5) as f32 / 5.;
            [v, v, v, 1.]
        });
        let post = json!({"threshold":0.5,"strength":0,"radius":8});
        assert_eq!(apply_frame_bloom(frame.clone(), &post, 16, 12).unwrap(), frame);
    }

    #[test]
    fn bloom_spreads_bright_pixels_and_respects_threshold() {
        let (w, h) = (64u32, 32u32);
        let frame = bloom_frame(w, h, |x, y| {
            let v = if x == 32 && y == 16 { 1. } else { 0. };
            [v, v, v, 1.]
        });
        let post = json!({"threshold":0,"strength":1,"radius":8});
        let out = apply_frame_bloom(frame, &post, w, h).unwrap();
        let center = bloom_px(&out, w, 32, 16);
        let near = bloom_px(&out, w, 36, 16);
        let far = bloom_px(&out, w, 0, 0);
        assert!(center[0] > 1., "center gains bloom {center:?}");
        assert!(near[0] > 0.001, "halo reaches neighbor {near:?}");
        assert_eq!(far, [0., 0., 0.], "far pixel untouched");
        // A mid grey frame stays below a high threshold, so nothing blooms.
        let grey = bloom_frame(w, h, |_, _| [0.5, 0.5, 0.5, 1.]);
        let high = json!({"threshold":0.9,"strength":1,"radius":8});
        assert_eq!(apply_frame_bloom(grey.clone(), &high, w, h).unwrap(), grey);
    }

    #[test]
    fn bloom_rejects_hostile_parameters() {
        let frame = bloom_frame(4, 4, |_, _| [0.5, 0.5, 0.5, 1.]);
        for post in [
            json!({"threshold":2}),
            json!({"strength":-1}),
            json!({"strength":5}),
            json!({"radius":65}),
            json!({"radius":"16"}),
            json!({"unknown":1}),
        ] {
            assert!(apply_frame_bloom(frame.clone(), &post, 4, 4).is_err(), "{post}");
        }
    }

    fn post_px(bytes: &[u8], width: u32, x: u32, y: u32) -> [f32; 4] {
        let i = (y * width + x) as usize * 8;
        [0, 1, 2, 3].map(|c| f16::from_le_bytes([bytes[i + c * 2], bytes[i + c * 2 + 1]]).to_f32())
    }

    #[test]
    fn frame_post_zero_is_identity_and_vignette_darkens_corners_only() {
        let (w, h) = (16u32, 16u32);
        let flat = post_frame(w, h, |_, _| [0.5, 0.5, 0.5, 1.0]);
        let zero = json!({"vignette":{"strength":0},"chromaticAberration":{"amount":0}});
        assert_eq!(apply_frame_post(flat.clone(), &zero, w, h).unwrap(), flat);
        let vig = json!({"vignette":{"strength":1,"start":0.5,"color":"#000000"}});
        let out = apply_frame_post(flat, &vig, w, h).unwrap();
        let center = post_px(&out, w, 8, 8);
        let corner = post_px(&out, w, 0, 0);
        assert!((center[0] - 0.5).abs() < 0.01, "center {center:?}");
        assert!(corner[0] < 0.1, "corner {corner:?}");
        assert_eq!(corner[3], 1.0);
    }

    #[test]
    fn frame_post_aberration_shifts_edge_channels_opposite() {
        let (w, h) = (32u32, 16u32);
        // White right of a vertical edge placed away from the center, where
        // the radial offset is large enough to sample across the edge.
        let frame = post_frame(w, h, |x, _| {
            let v = if x >= 24 { 1.0 } else { 0.0 };
            [v, v, v, 1.0]
        });
        let post = json!({"chromaticAberration":{"amount":6}});
        let out = apply_frame_post(frame, &post, w, h).unwrap();
        // The red sample lands right of the edge while the blue sample lands
        // left of it, so red rises first at this pixel.
        let edge = post_px(&out, w, 25, 8);
        let interior = post_px(&out, w, 28, 8);
        assert!(edge[0] > 0.9 && edge[2] < 0.1, "edge fringe {edge:?}");
        assert!(interior[0] > 0.9 && interior[2] > 0.9, "interior {interior:?}");
    }

    #[test]
    fn frame_post_rejects_hostile_parameters() {
        let flat = post_frame(4, 4, |_, _| [0.5, 0.5, 0.5, 1.0]);
        for post in [
            json!({"chromaticAberration":{"amount":65}}),
            json!({"chromaticAberration":{"amount":-1}}),
            json!({"vignette":{"strength":2}}),
            json!({"vignette":{"start":1}}),
            json!({"vignette":{"color":"red"}}),
            json!({"vignette":{"unknown":1}}),
            json!({"bloom":{}}),
            json!({"vignette":null}),
        ] {
            assert!(apply_frame_post(flat.clone(), &post, 4, 4).is_err(), "{post}");
        }
    }

    #[test]
    fn feather_mask_softens_only_near_the_edge() {
        let (w, h) = (64u32, 40u32);
        let mut mask = Mask::new(w, h).unwrap();
        let rect = Rect::from_xywh(16., 0., 32., 40.).unwrap();
        mask.fill_path(
            &PathBuilder::from_rect(rect),
            FillRule::Winding,
            true,
            Transform::identity(),
        );
        feather_mask(&mut mask, [7, 0, 57, 40], 9, 3., w, h).unwrap();
        let at = |x: u32, y: u32| mask.data()[(y * w + x) as usize] as i32;
        assert_eq!(at(32, 20), 255);
        assert_eq!(at(4, 20), 0);
        let edge = at(16, 20);
        assert!(edge > 100 && edge < 180, "edge {edge}");
        assert!(at(13, 20) < edge);
        assert!(at(13, 20) > 0);
    }

    #[test]
    fn scenes_requiring_letter_spacing_validate() {
        let scenes = json!([{"id":"kicker","renderer":"portable","requires":["text","text-letter-spacing"]}]);
        let with = json!({"features":["groups","text","text-letter-spacing"]});
        assert!(validate_native_scenes(&scenes, &with).is_ok());
        let without = json!({"features":["groups","text"]});
        assert!(validate_native_scenes(&scenes, &without).is_err());
    }
}
