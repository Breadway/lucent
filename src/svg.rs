//! SVG documents as a scene-graph leaf: the markup is parsed and rasterised by resvg, then
//! blended like any other leaf. Used to run DOM/SVG authored films (the Astra framework)
//! natively, with the SVG tree produced by the film's own TypeScript/JavaScript in QuickJS.
use anyhow::{bail, Context, Result};
use resvg::{tiny_skia as sk, usvg};
use serde_json::Value;
use std::{fs, path::Path, sync::Arc};
use usvg::fontdb;

/// Shared by the rasteriser and by the `__measure_text` binding exposed to film scripts, so
/// scripts lay text out with the same faces and shaper that later draw it.
pub(crate) type FontDb = Arc<fontdb::Database>;

pub(crate) fn load_fonts(root: &Path, manifest: &Value) -> Result<FontDb> {
    let mut db = fontdb::Database::new();
    for font in manifest["fonts"].as_array().into_iter().flatten() {
        let file = font["file"].as_str().context("font file")?;
        let path = root.join(file).canonicalize()?;
        if !path.starts_with(root) {
            bail!("Asset escapes project: {file}");
        }
        db.load_font_data(fs::read(path)?);
    }
    Ok(Arc::new(db))
}

/// Advance width of `text` in CSS pixels, as `SVGTextContentElement.getComputedTextLength`
/// reports it: shaped advances at `size`, plus `letter_spacing` after every character.
pub(crate) fn measure_text(
    db: &fontdb::Database,
    text: &str,
    family: &str,
    weight: u16,
    size: f32,
    letter_spacing: f32,
) -> f32 {
    let query = fontdb::Query {
        families: &[fontdb::Family::Name(family)],
        weight: fontdb::Weight(weight),
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let Some(id) = db.query(&query) else {
        return 0.;
    };
    let advance = db
        .with_face_data(id, |data, index| {
            let mut face = rustybuzz::Face::from_slice(data, index)?;
            // Variable faces: advances depend on the weight axis, exactly as when drawn.
            if face.is_variable() {
                face.set_variation(
                    rustybuzz::ttf_parser::Tag::from_bytes(b"wght"),
                    weight as f32,
                );
            }
            let mut buffer = rustybuzz::UnicodeBuffer::new();
            buffer.push_str(text);
            let shaped = rustybuzz::shape(&face, &[], buffer);
            let units: i32 = shaped.glyph_positions().iter().map(|p| p.x_advance).sum();
            Some(units as f32 * size / face.units_per_em() as f32)
        })
        .flatten()
        .unwrap_or(0.);
    advance + letter_spacing * text.chars().count() as f32
}

/// Whether the best face for `family` has a glyph for `code`. Scripts use this to split text
/// that the renderer would otherwise reshape wholesale in a fallback font once any one glyph
/// of a run is missing from the primary font.
pub(crate) fn has_glyph(db: &fontdb::Database, family: &str, code: u32) -> bool {
    let query = fontdb::Query {
        families: &[fontdb::Family::Name(family)],
        weight: fontdb::Weight::NORMAL,
        stretch: fontdb::Stretch::Normal,
        style: fontdb::Style::Normal,
    };
    let (Some(id), Some(ch)) = (db.query(&query), char::from_u32(code)) else {
        return false;
    };
    db.with_face_data(id, |data, index| {
        rustybuzz::Face::from_slice(data, index).is_some_and(|f| f.glyph_index(ch).is_some())
    })
    .unwrap_or(false)
}

/// Backdrop blur for one svg leaf, in device px: blur the already-rasterised
/// document inside `region` (x, y, width, height) clipped to the rounded rect
/// of `radius`, then render the accompanying markup over it. This is the
/// bounded form of a CSS `backdrop-filter` for a leaf whose frame-so-far is
/// in the same pixmap (the native Astra caption box): only the region-sized
/// crop is blurred, instead of re-rendering the document under it.
pub(crate) struct Backdrop {
    pub(crate) sigma: f32,
    pub(crate) region: [f32; 4],
    pub(crate) radius: f32,
}

pub(crate) struct Svg {
    options: usvg::Options<'static>,
    /// Frame-sized scratch surface, cleared before every document.
    pixmap: Option<sk::Pixmap>,
    /// Blurred copy of the last render, when a blur was requested.
    blurred: Vec<u8>,
}

impl Svg {
    pub(crate) fn new(fonts: FontDb, default_family: &str) -> Self {
        let options = usvg::Options {
            fontdb: fonts,
            font_family: default_family.to_owned(),
            ..Default::default()
        };
        Self {
            options,
            pixmap: None,
            blurred: Vec::new(),
        }
    }

    /// Rasterise `markup` into a `width` x `height` surface with `transform` as the root
    /// transform (design space to pixels). Returns premultiplied sRGB RGBA8. When `blur`
    /// is set (sigma in device px) the raster is blurred with the fast native pass after
    /// rendering, in place of an SVG filter (see `blur_rgba8`). When `backdrop` is set,
    /// the raster so far is blurred inside the backdrop region (see `Backdrop`) and
    /// `backdrop_markup` is then rendered over it into the same surface. Grain is
    /// applied last, after both blurs, so it stays sharp on blurred leaves, as in
    /// the browser where the grain canvas is drawn over the composited (already
    /// blurred) scene; the seed rule is unchanged, so unblurred leaves render
    /// exactly as before. Order: leaf blur, then backdrop blur and markup, then grain.
    pub(crate) fn render(
        &mut self,
        markup: &str,
        transform: sk::Transform,
        width: u32,
        height: u32,
        grain: Option<&Value>,
        blur: Option<f32>,
        backdrop: Option<(&str, &Backdrop)>,
    ) -> Result<&[u8]> {
        let tree = usvg::Tree::from_str(markup, &self.options)
            .map_err(|e| anyhow::anyhow!("Invalid SVG document: {e}"))?;
        let pixmap = match &mut self.pixmap {
            Some(p) if p.width() == width && p.height() == height => p,
            slot => slot.insert(sk::Pixmap::new(width, height).context("svg surface")?),
        };
        pixmap.fill(sk::Color::TRANSPARENT);
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        // Leaf blur first (LUCENT-43), copied back so the backdrop steps
        // below composite over the blurred raster in the same surface.
        if let Some(sigma) = blur.filter(|s| *s > 0.) {
            self.blurred = blur_rgba8(pixmap.data(), width, height, sigma);
            pixmap.data_mut().copy_from_slice(&self.blurred);
        }
        // Backdrop blur and caption markup next (LUCENT-42).
        if let Some((backdrop_markup, backdrop)) = backdrop {
            blur_backdrop_region(
                pixmap.data_mut(),
                width,
                height,
                backdrop.sigma,
                backdrop.region,
                backdrop.radius,
            );
            let tree = usvg::Tree::from_str(backdrop_markup, &self.options)
                .map_err(|e| anyhow::anyhow!("Invalid SVG backdrop document: {e}"))?;
            resvg::render(&tree, transform, &mut pixmap.as_mut());
        }
        // Grain last, over the finished leaf surface; seed rule unchanged.
        if let Some(grain) = grain {
            overlay_grain(pixmap.data_mut(), width as usize, height as usize, grain);
        }
        Ok(self.pixmap.as_ref().unwrap().data())
    }
}

/// Fast Gaussian blur of a premultiplied RGBA8 surface, for whole-document blur where
/// resvg's `feGaussianBlur` costs seconds per frame. Work is bounded by surface size,
/// independent of sigma: large sigmas blur at a reduced resolution (the bloom pass uses
/// the same idea), and every resolution runs three sliding box passes whose widths are
/// chosen to match the requested variance, which approximates a Gaussian well within
/// the tolerance the cross-backend blur checks already allow. Pixels outside the
/// surface are transparent. A sigma below 0.4 device px is under a texel and reads as
/// no blur. Returns an owned premultiplied copy with each colour channel clamped to
/// alpha.
pub(crate) fn blur_rgba8(data: &[u8], width: u32, height: u32, sigma: f32) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    if !(sigma >= 0.4) || w == 0 || h == 0 {
        return data.to_vec();
    }
    // Blur at reduced resolution for anything above a texel: a full-resolution
    // box pass costs tens of milliseconds at 1080p even for sigma 2, while the
    // reduced pass is sized by the surface, not the sigma. The reduced sigma
    // is variance-compensated: the downscale box (variance 1/12 in reduced
    // units) and the bilinear tent (1/6) contribute blur of their own, so the
    // box passes only supply the remainder of the requested variance.
    let factor = if sigma < 1.2 {
        1
    } else {
        ((sigma / 1.5).ceil() as usize).clamp(2, 8)
    };
    if factor == 1 {
        return box_gaussian(data, w, h, sigma);
    }
    let reduced = ((sigma * sigma) / (factor * factor) as f32 - 0.25)
        .max(0.01)
        .sqrt();
    let (sw, sh) = (w.div_ceil(factor), h.div_ceil(factor));
    let mut small = vec![0u8; sw * sh * 4];
    for y in 0..sh {
        for x in 0..sw {
            let mut acc = [0f32; 4];
            let mut count = 0f32;
            for dy in 0..factor {
                let sy = y * factor + dy;
                if sy >= h {
                    break;
                }
                for dx in 0..factor {
                    let sx = x * factor + dx;
                    if sx >= w {
                        break;
                    }
                    let i = (sy * w + sx) * 4;
                    for c in 0..4 {
                        acc[c] += data[i + c] as f32;
                    }
                    count += 1.;
                }
            }
            let o = (y * sw + x) * 4;
            for c in 0..4 {
                small[o + c] = (acc[c] / count + 0.5) as u8;
            }
        }
    }
    let small = gaussian_exact(&small, sw, sh, reduced);
    // Bilinear upsample back to full size, in premultiplied space. Per-axis
    // sample tables are built once: recomputing the coordinate division and
    // clamp for every texel costs more than the interpolation itself.
    let axis = |n: usize, sn: usize| -> Vec<(usize, usize, f32)> {
        (0..n)
            .map(|i| {
                let g = (i as f32 + 0.5) / factor as f32 - 0.5;
                let base = g.floor();
                let lo = (base as i64).clamp(0, sn as i64 - 1) as usize;
                let hi = (base as i64 + 1).clamp(0, sn as i64 - 1) as usize;
                (lo, hi, g - base)
            })
            .collect()
    };
    let xs = axis(w, sw);
    let ys = axis(h, sh);
    let sample = |xx: usize, yy: usize| -> [f32; 4] {
        let i = (yy * sw + xx) * 4;
        [0, 1, 2, 3].map(|c| small[i + c] as f32)
    };
    let mut out = vec![0u8; w * h * 4];
    for (y, &(y0, y1, fy)) in ys.iter().enumerate() {
        for (x, &(x0, x1, fx)) in xs.iter().enumerate() {
            let top = zip(sample(x0, y0), sample(x1, y0), fx);
            let bot = zip(sample(x0, y1), sample(x1, y1), fx);
            let v = zip(top, bot, fy);
            let o = (y * w + x) * 4;
            let a = (v[3] + 0.5) as u8;
            out[o + 3] = a;
            for c in 0..3 {
                out[o + c] = ((v[c] + 0.5) as u8).min(a);
            }
        }
    }
    out
}

/// Separable exact Gaussian at reduced resolution, where the kernel is a
/// handful of taps and cost is trivial. Kernel shape matters at reduced
/// resolution: three box passes there leave a platykurtic kernel whose thin
/// strokes dissolve far more than a true Gaussian of the same variance (and
/// than resvg's five-box filter), while the exact kernel at the compensated
/// reduced sigma tracks the requested Gaussian closely. Premultiplied 8-bit
/// intermediates, transparent outside, as in blurred_leaf.
fn gaussian_exact(data: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    if w == 0 || h == 0 || !(sigma > 0.) {
        return data.to_vec();
    }
    let radius = (3. * sigma).ceil() as i64;
    let kernel = crate::native::gaussian_kernel(radius, sigma);
    let mut mid = vec![0u8; w * h * 4];
    // Horizontal.
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let mut acc = [0f32; 4];
            for (j, weight) in kernel.iter().enumerate() {
                let sx = x as i64 + j as i64 - radius;
                if sx < 0 || sx >= w as i64 {
                    continue;
                }
                let i = (row + sx as usize) * 4;
                for c in 0..4 {
                    acc[c] += weight * data[i + c] as f32;
                }
            }
            let o = (row + x) * 4;
            for c in 0..4 {
                mid[o + c] = (acc[c] + 0.5) as u8;
            }
        }
    }
    // Vertical, into the output with the premultiplied clamp.
    let mut out = vec![0u8; w * h * 4];
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0f32; 4];
            for (j, weight) in kernel.iter().enumerate() {
                let sy = y as i64 + j as i64 - radius;
                if sy < 0 || sy >= h as i64 {
                    continue;
                }
                let i = (sy as usize * w + x) * 4;
                for c in 0..4 {
                    acc[c] += weight * mid[i + c] as f32;
                }
            }
            let o = (y * w + x) * 4;
            let a = (acc[3] + 0.5) as u8;
            out[o + 3] = a;
            for c in 0..3 {
                out[o + c] = ((acc[c] + 0.5) as u8).min(a);
            }
        }
    }
    out
}

fn zip(a: [f32; 4], b: [f32; 4], t: f32) -> [f32; 4] {
    std::array::from_fn(|i| a[i] + (b[i] - a[i]) * t)
}

/// Three box passes (horizontal then vertical each) approximating a Gaussian of the
/// given sigma, by the usual variance matching: box widths are picked so the summed
/// variance of the three boxes equals sigma squared. Sliding sums keep each pass
/// linear in surface size regardless of box width.
fn box_gaussian(data: &[u8], w: usize, h: usize, sigma: f32) -> Vec<u8> {
    // 8-bit intermediates, as in blurred_leaf: each pass rounds to bytes, which
    // keeps a full-frame blur at a few megabytes of traffic instead of tens.
    // Sliding sums are integer (a window of u8 sums fits u32 with room to spare)
    // and rounding is a truncating cast, not a libm round() per channel: at
    // 1080p those calls alone cost more than the rest of the pass together.
    if w == 0 || h == 0 {
        return data.to_vec();
    }
    let boxes = box_widths(sigma);
    let mut cur: Vec<u8> = data.to_vec();
    let mut tmp = vec![0u8; cur.len()];
    for radius in boxes {
        if radius == 0 {
            continue; // a width-1 box is the identity in both directions
        }
        let r = radius as usize;
        let inv = 1.0 / (2 * radius + 1) as f32;
        let avg = |acc: u32| (acc as f32 * inv + 0.5) as u8;
        // Horizontal.
        for y in 0..h {
            let row = y * w * 4;
            let src = &cur[row..row + w * 4];
            let mut acc = [0u32; 4];
            for px in src.chunks_exact(4).take((r + 1).min(w)) {
                for c in 0..4 {
                    acc[c] += px[c] as u32;
                }
            }
            let mut dst = tmp[row..row + w * 4].chunks_exact_mut(4);
            for (x, out) in dst.by_ref().enumerate() {
                out.copy_from_slice(&acc.map(avg));
                let leave = x.wrapping_sub(r);
                if leave < x {
                    let p = &src[leave * 4..leave * 4 + 4];
                    for c in 0..4 {
                        acc[c] -= p[c] as u32;
                    }
                }
                let enter = x + r + 1;
                if enter < w {
                    let p = &src[enter * 4..enter * 4 + 4];
                    for c in 0..4 {
                        acc[c] += p[c] as u32;
                    }
                }
            }
        }
        // Vertical, row-major with one accumulator per column: a column-at-a-time
        // walk strides through cache lines and costs ten times the horizontal pass.
        // The accumulator row stays cache-resident while the three row streams
        // (leaving, entering, output) run sequentially.
        {
            let mut acc = vec![0u32; w * 4];
            for y in 0..=(r.min(h.saturating_sub(1))) {
                let row = y * w * 4;
                for (a, px) in acc
                    .chunks_exact_mut(4)
                    .zip(tmp[row..row + w * 4].chunks_exact(4))
                {
                    for c in 0..4 {
                        a[c] += px[c] as u32;
                    }
                }
            }
            for y in 0..h {
                let row = y * w * 4;
                for (out, a) in cur[row..row + w * 4]
                    .chunks_exact_mut(4)
                    .zip(acc.chunks_exact(4))
                {
                    out.copy_from_slice(&std::array::from_fn::<u8, 4, _>(|i| avg(a[i])));
                }
                if y >= r {
                    let lrow = (y - r) * w * 4;
                    for (a, px) in acc
                        .chunks_exact_mut(4)
                        .zip(tmp[lrow..lrow + w * 4].chunks_exact(4))
                    {
                        for c in 0..4 {
                            a[c] -= px[c] as u32;
                        }
                    }
                }
                let enter = y + r + 1;
                if enter < h {
                    let erow = enter * w * 4;
                    for (a, px) in acc
                        .chunks_exact_mut(4)
                        .zip(tmp[erow..erow + w * 4].chunks_exact(4))
                    {
                        for c in 0..4 {
                            a[c] += px[c] as u32;
                        }
                    }
                }
            }
        }
    }
    // Per-pass rounding can lift a colour channel a level above alpha; clamp back
    // to keep premultiplied pixels valid.
    for i in (0..cur.len()).step_by(4) {
        let a = cur[i + 3];
        for c in 0..3 {
            cur[i + c] = cur[i + c].min(a);
        }
    }
    cur
}

/// Box widths (odd, at least 1) for the three passes approximating `sigma`: the first
/// `m` boxes take the smaller width, the rest the next odd width up.
fn box_widths(sigma: f32) -> [i64; 3] {
    let s2 = (sigma as f64) * (sigma as f64);
    let ideal = (12. * s2 / 3. + 1.).sqrt();
    let mut wl = ideal.floor() as i64;
    if wl % 2 == 0 {
        wl -= 1;
    }
    wl = wl.max(1);
    let wu = wl + 2;
    // Variance of a box of width w (discrete, centred) is (w*w - 1) / 12.
    let m = ((12. * s2 - 3. * (wl * wl) as f64 - 12. * wl as f64 - 9.) / (-4. * wl as f64 - 4.))
        .round()
        .clamp(0., 3.) as usize;
    let mut widths = [wu; 3];
    for slot in widths.iter_mut().take(m) {
        *slot = wl;
    }
    widths.map(|w| (w - 1) / 2)
}

/// Blur, in place, only the rounded-rect region `rect` (x, y, width, height in
/// device px) of a premultiplied RGBA8 surface. Only a crop expanded by the
/// kernel radius is extracted and blurred with `blur_rgba8`, so the cost is
/// proportional to the region, not the frame, and pixels outside the rounded
/// rect keep their original values exactly. The rect edge is antialiased over
/// one device px, matching a CSS border-radius clip. The compositor backdrop
/// pass (LUCENT-47) reuses this on a crop read back from the GPU target, in
/// crop-local coordinates, so both forms share one kernel and edge rule.
pub(crate) fn blur_backdrop_region(
    data: &mut [u8],
    width: u32,
    height: u32,
    sigma: f32,
    rect: [f32; 4],
    corner: f32,
) {
    if !(sigma >= 0.4) || width == 0 || height == 0 {
        return;
    }
    let (w, h) = (width as i64, height as i64);
    let whole = |v: f32| v.clamp(-1e9, 1e9);
    let rx0 = (whole(rect[0]).floor() as i64).clamp(0, w);
    let ry0 = (whole(rect[1]).floor() as i64).clamp(0, h);
    let rx1 = (whole(rect[0] + rect[2]).ceil() as i64).clamp(0, w);
    let ry1 = (whole(rect[1] + rect[3]).ceil() as i64).clamp(0, h);
    if rx1 <= rx0 || ry1 <= ry0 {
        return;
    }
    let pad = (3. * sigma).ceil() as i64 + 2;
    let cx0 = (rx0 - pad).max(0);
    let cy0 = (ry0 - pad).max(0);
    let cx1 = (rx1 + pad).min(w);
    let cy1 = (ry1 + pad).min(h);
    let (cw, ch) = ((cx1 - cx0) as usize, (cy1 - cy0) as usize);
    let mut crop = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src = ((cy0 as usize + y) * width as usize + cx0 as usize) * 4;
        crop[y * cw * 4..][..cw * 4].copy_from_slice(&data[src..][..cw * 4]);
    }
    let blurred = blur_rgba8(&crop, cw as u32, ch as u32, sigma);
    // Rounded-rect signed distance field parameters (device px).
    let r = corner.max(0.);
    let (ccx, ccy) = (rect[0] + rect[2] / 2., rect[1] + rect[3] / 2.);
    let (bx, by) = ((rect[2] / 2. - r).max(0.), (rect[3] / 2. - r).max(0.));
    for y in ry0..ry1 {
        for x in rx0..rx1 {
            let qx = (x as f32 + 0.5 - ccx).abs() - bx;
            let qy = (y as f32 + 0.5 - ccy).abs() - by;
            let sdf = (qx.max(0.).hypot(qy.max(0.)) + qx.max(qy).min(0.)) - r;
            let cov = (0.5 - sdf).clamp(0., 1.);
            if cov <= 0. {
                continue;
            }
            let o = (y as usize * width as usize + x as usize) * 4;
            let b = ((y - cy0) as usize * cw + (x - cx0) as usize) * 4;
            if cov >= 1. {
                data[o..o + 4].copy_from_slice(&blurred[b..b + 4]);
            } else {
                for c in 0..4 {
                    let v = data[o + c] as f32 * (1. - cov) + blurred[b + c] as f32 * cov;
                    data[o + c] = (v + 0.5).min(255.) as u8;
                }
            }
        }
    }
}

/// Film grain: a small noise canvas, scaled up without smoothing and blended with the
/// `overlay` mode at low opacity. The noise is a pure function of the seed, so frames
/// stay reproducible. Operates on a premultiplied RGBA8 surface in place; transparent
/// texels (all-zero) are unchanged by the overlay table.
fn overlay_grain(data: &mut [u8], w: usize, h: usize, grain: &Value) {
    let seed = (grain["seed"].as_i64().unwrap_or(0) as i32)
        .wrapping_add(grain["frame"].as_i64().unwrap_or(0) as i32);
    let opacity = grain["opacity"].as_f64().unwrap_or(0.055) as f32;
    let (gw, gh) = (
        grain["width"].as_u64().unwrap_or(320) as usize,
        grain["height"].as_u64().unwrap_or(180) as usize,
    );
    // Same hash as the original canvas version: Math.imul(i + seed, 2654435761) >>> 24.
    let noise: Vec<u8> = (0..gw * gh)
        .map(|i| {
            let v = (i as i32)
                .wrapping_add(seed)
                .wrapping_mul(0x9E37_79B1_u32 as i32);
            ((v as u32) >> 24) as u8
        })
        .collect();
    // Overlay of backdrop d and noise s, mixed in at `opacity`: both are 8-bit, so tabulate.
    let blend: Vec<u8> = (0..65536usize)
        .map(|i| {
            let (d, s) = ((i >> 8) as f32 / 255., (i & 255) as f32 / 255.);
            let o = if d <= 0.5 {
                2. * d * s
            } else {
                1. - 2. * (1. - d) * (1. - s)
            };
            ((d + (o - d) * opacity) * 255.).round().clamp(0., 255.) as u8
        })
        .collect();
    let columns: Vec<usize> = (0..w).map(|x| x * gw / w).collect();
    for y in 0..h {
        let row = &noise[(y * gh / h) * gw..][..gw];
        for (x, px) in data[y * w * 4..][..w * 4].chunks_exact_mut(4).enumerate() {
            let s = row[columns[x]] as usize;
            for c in &mut px[..3] {
                *c = blend[(*c as usize) << 8 | s];
            }
        }
    }
}

/// `lucent svg-render file.svg manifest.json out.png`: parse and rasterise one document at its
/// own size, printing the time of each step.
pub(crate) fn render_file(svg: &str, manifest: &str, out: &str) -> Result<()> {
    use std::time::Instant;
    let manifest_path = Path::new(manifest).canonicalize()?;
    let root = manifest_path.parent().context("project root")?;
    let manifest: Value = serde_json::from_slice(&fs::read(&manifest_path)?)?;
    let fonts = load_fonts(root, &manifest)?;
    if std::env::var_os("LUCENT_FONT_LIST").is_some() {
        for face in fonts.faces() {
            println!(
                "face {:?} weight {} stretch {:?} style {:?} variable-source {:?}",
                face.families
                    .iter()
                    .map(|f| f.0.as_str())
                    .collect::<Vec<_>>(),
                face.weight.0,
                face.stretch,
                face.style,
                face.post_script_name
            );
        }
    }
    let renderer = Svg::new(fonts, "Inter");
    let markup = fs::read_to_string(svg)?;
    let (width, height) = (1920, 1080);
    let start = Instant::now();
    let tree = usvg::Tree::from_str(&markup, &renderer.options)
        .map_err(|e| anyhow::anyhow!("Invalid SVG document: {e}"))?;
    let parsed = start.elapsed();
    let mut pixmap = sk::Pixmap::new(width, height).context("surface")?;
    resvg::render(&tree, sk::Transform::identity(), &mut pixmap.as_mut());
    println!(
        "parse {parsed:.1?}, render {:.1?}",
        start.elapsed() - parsed
    );
    pixmap.save_png(out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(data: &[u8], w: usize, x: usize, y: usize) -> [u8; 4] {
        let i = (y * w + x) * 4;
        [data[i], data[i + 1], data[i + 2], data[i + 3]]
    }

    #[test]
    fn blur_tiny_sigma_is_identity_and_flat_field_is_preserved() {
        let (w, h) = (32usize, 24usize);
        let flat: Vec<u8> = (0..w * h).flat_map(|_| [90u8, 140, 200, 255]).collect();
        assert_eq!(blur_rgba8(&flat, w as u32, h as u32, 0.2), flat);
        // Interior of a flat opaque field stays put under a real blur; edges darken
        // toward the transparent outside.
        let out = blur_rgba8(&flat, w as u32, h as u32, 3.);
        assert_eq!(px(&out, w, 16, 12), [90, 140, 200, 255]);
        assert!(px(&out, w, 0, 0)[3] < 255);
    }

    #[test]
    fn blur_spreads_an_impulse_with_about_the_requested_variance() {
        let (w, h) = (161usize, 65usize);
        let mut data = vec![0u8; w * h * 4];
        // A 21x21 block rather than a lone texel: a lone texel blurred at sigma 10
        // peaks below half a level and rounds away entirely at 8 bits, and a block
        // smaller than the downscale factor quantises its centroid to the texel
        // grid. This block is centred at x=70, y=32 (its own variance is added
        // to the expected spread below).
        let mut mass = 0f64;
        for y in 22..43 {
            for x in 60..81 {
                data[(y * w + x) * 4 + 3] = 255;
                mass += 255.;
            }
        }
        for sigma in [1.5f32, 4., 10.] {
            let out = blur_rgba8(&data, w as u32, h as u32, sigma);
            let mut total = 0f64;
            let mut mean = 0f64;
            let mut var = 0f64;
            for y in 0..h {
                for x in 0..w {
                    let a = px(&out, w, x, y)[3] as f64;
                    total += a;
                    mean += a * x as f64;
                    var += a * (x as f64 - 70.).powi(2);
                }
            }
            mean /= total;
            var /= total;
            let sd = var.sqrt();
            assert!((mean - 70.).abs() < 0.5, "sigma {sigma}: mean {mean}");
            // Expected spread is the blur variance plus the block's own variance
            // ((21^2 - 1) / 12 for a uniform 21-wide block).
            let expected = ((sigma as f64).powi(2) + 440. / 12.).sqrt();
            assert!(
                (sd - expected).abs() < 0.15 * expected + 0.2,
                "sigma {sigma}: spread {sd}, expected {expected}"
            );
            // Per-texel 8-bit rounding drops the sub-half tail, so conservation
            // is loose; real surfaces sit far above that floor.
            assert!(
                (total - mass).abs() < 0.10 * mass,
                "sigma {sigma}: alpha conserved {total} of {mass}"
            );
        }
    }

    #[test]
    fn backdrop_region_blurs_inside_and_preserves_outside() {
        // Sharp vertical edge at x=32: black left, white right, fully opaque.
        let (w, h) = (64usize, 48usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let v = if x >= 32 { 255 } else { 0 };
                data[i] = v;
                data[i + 1] = v;
                data[i + 2] = v;
                data[i + 3] = 255;
            }
        }
        let original = data.clone();
        // Region covers the edge in the middle rows, with a rounded corner.
        blur_backdrop_region(&mut data, w as u32, h as u32, 3., [16., 12., 32., 24.], 6.);
        // Inside the region the edge softens: both sides move toward mid grey.
        assert!(
            px(&data, w, 29, 24)[0] > 10,
            "left of edge {:?}",
            px(&data, w, 29, 24)
        );
        assert!(
            px(&data, w, 34, 24)[0] < 245,
            "right of edge {:?}",
            px(&data, w, 34, 24)
        );
        // Outside the region rows the surface is byte-identical.
        assert_eq!(px(&data, w, 32, 4), px(&original, w, 32, 4));
        assert_eq!(px(&data, w, 32, 44), px(&original, w, 32, 44));
        // Inside the bounding box but outside the rounded corner (top-left):
        // unchanged, while the straight top edge row just inside is blurred.
        assert_eq!(px(&data, w, 17, 13), px(&original, w, 17, 13));
        // A zero-ish sigma leaves the surface alone, and an off-frame region too.
        let mut untouched = original.clone();
        blur_backdrop_region(
            &mut untouched,
            w as u32,
            h as u32,
            0.2,
            [16., 12., 32., 24.],
            6.,
        );
        assert_eq!(untouched, original);
        blur_backdrop_region(
            &mut untouched,
            w as u32,
            h as u32,
            3.,
            [-500., -500., 10., 10.],
            0.,
        );
        assert_eq!(untouched, original);
    }

    #[test]
    fn blur_keeps_premultiplied_invariant() {
        let (w, h) = (24usize, 18usize);
        let mut data = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                data[i] = 200;
                data[i + 1] = 100;
                data[i + 2] = 50;
                data[i + 3] = 200;
            }
        }
        for sigma in [0.5f32, 3., 20., 128.] {
            let out = blur_rgba8(&data, w as u32, h as u32, sigma);
            for p in out.chunks_exact(4) {
                assert!(p[..3].iter().all(|c| *c <= p[3]), "sigma {sigma}: {p:?}");
            }
        }
    }
}
