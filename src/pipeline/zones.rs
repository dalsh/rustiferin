//! Per-zone pixel averaging: reduce each frame to one [`LedColor`] per configured zone.
//!
//! Zones are authored against `LedMatrixConfig::reference_{width,height}`; the actual
//! frame may differ (HiDPI scaling, user-chosen resolution mismatch). Scale factors are
//! computed once per frame and applied per zone; when the frame matches the reference
//! resolution the rescale is the identity transform.

use std::sync::LazyLock;

use crate::capture::{Frame, PixelFormat};
use crate::config::schema::{AveragingMode, LedMatrixConfig, LedZone};
use crate::pipeline::dominant::dominant_adv_pixels;
use crate::pipeline::LedColor;

/// sRGB EOTF (decode) lookup: byte -> linear-light value in `[0.0, 1.0]`.
///
/// Pixel values are stored gamma-encoded; arithmetic-averaging them directly
/// crushes the contribution of bright pixels (the canonical "averaging in
/// gamma space" bug). The pipeline linearises through this LUT, sums in
/// linear light, then re-encodes for the LED.
pub(super) static SRGB_DECODE: LazyLock<[f32; 256]> = LazyLock::new(|| {
    let mut t = [0f32; 256];
    for (i, slot) in t.iter_mut().enumerate() {
        let v = i as f32 / 255.0;
        *slot = if v <= 0.040_45 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        };
    }
    t
});

/// sRGB OETF (encode): linear-light value in `[0.0, 1.0]` -> sRGB byte.
#[inline]
pub(super) fn srgb_encode(linear: f32) -> u8 {
    let l = linear.clamp(0.0, 1.0);
    let v = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (v * 255.0).round().clamp(0.0, 255.0) as u8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaledZone {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

pub fn scale_zone(
    zone: &LedZone,
    sx: f32,
    sy: f32,
    frame_width: u32,
    frame_height: u32,
) -> ScaledZone {
    let x = ((zone.x as f32) * sx).round() as u32;
    let y = ((zone.y as f32) * sy).round() as u32;
    let w_raw = ((zone.w as f32) * sx).round() as u32;
    let h_raw = ((zone.h as f32) * sy).round() as u32;
    let w = w_raw.min(frame_width.saturating_sub(x));
    let h = h_raw.min(frame_height.saturating_sub(y));
    ScaledZone { x, y, w, h }
}

/// Average the pixels inside each zone's scaled rectangle into `out[i]`.
///
/// Panics in debug mode if `out.len() != cfg.zones.len()`. In release the loop is bounded
/// by `cfg.zones.iter().zip(out.iter_mut())` so a mismatched output buffer simply ignores
/// the trailing entries, but the pipeline always sizes `scratch` to match.
pub fn average_zones(
    frame: &Frame,
    cfg: &LedMatrixConfig,
    subsample: u32,
    mode: AveragingMode,
    dominant_scratch: &mut Vec<[f32; 3]>,
    out: &mut [LedColor],
) {
    debug_assert_eq!(out.len(), cfg.zones.len());
    let step = subsample.max(1);
    let sx = frame.width as f32 / cfg.reference_width.max(1) as f32;
    let sy = frame.height as f32 / cfg.reference_height.max(1) as f32;
    for (zone, slot) in cfg.zones.iter().zip(out.iter_mut()) {
        let scaled = scale_zone(zone, sx, sy, frame.width, frame.height);
        *slot = if scaled.w == 0 || scaled.h == 0 {
            LedColor::default()
        } else {
            match mode {
                AveragingMode::Mean => average_pixels(frame, &scaled, step),
                AveragingMode::MeanSquared => mean_squared_pixels(frame, &scaled, step),
                AveragingMode::DominantAdv => {
                    dominant_adv_pixels(frame, &scaled, step, dominant_scratch)
                }
            }
        };
    }
}

/// Walk every `step`-th pixel in `zone`, decode it to linear light, and hand the
/// three channels to `f`. Returns the number of pixels visited. Rows that would
/// over-read a malformed `stride` are skipped rather than crashing.
fn fold_zone_linear<F: FnMut(f32, f32, f32)>(
    frame: &Frame,
    zone: &ScaledZone,
    step: u32,
    mut f: F,
) -> u32 {
    let (r_idx, g_idx, b_idx) = channel_offsets(frame.format);
    let stride = frame.stride as usize;
    let bytes_per_px = pixel_size(frame.format);
    let decode = &*SRGB_DECODE;

    let mut count: u32 = 0;
    let mut dy = 0u32;
    while dy < zone.h {
        let row_start = (zone.y + dy) as usize * stride;
        let mut dx = 0u32;
        while dx < zone.w {
            let px = row_start + (zone.x + dx) as usize * bytes_per_px;
            if px + bytes_per_px > frame.buf.len() {
                dx += step;
                continue;
            }
            f(
                decode[frame.buf[px + r_idx] as usize],
                decode[frame.buf[px + g_idx] as usize],
                decode[frame.buf[px + b_idx] as usize],
            );
            count += 1;
            dx += step;
        }
        dy += step;
    }
    count
}

fn average_pixels(frame: &Frame, zone: &ScaledZone, step: u32) -> LedColor {
    let mut sum_r = 0.0f32;
    let mut sum_g = 0.0f32;
    let mut sum_b = 0.0f32;
    let count = fold_zone_linear(frame, zone, step, |r, g, b| {
        sum_r += r;
        sum_g += g;
        sum_b += b;
    });
    if count == 0 {
        return LedColor::default();
    }
    let n = count as f32;
    LedColor {
        r: srgb_encode(sum_r / n),
        g: srgb_encode(sum_g / n),
        b: srgb_encode(sum_b / n),
    }
}

/// Root-mean-square of the linear-light channels. RMS >= arithmetic mean, so
/// zones with bright spots come out brighter than [`average_pixels`] would give.
/// Hyperion computes this on gamma-encoded bytes; we stay in linear light for
/// consistency with our `Mean` mode.
fn mean_squared_pixels(frame: &Frame, zone: &ScaledZone, step: u32) -> LedColor {
    let mut sum_r = 0.0f32;
    let mut sum_g = 0.0f32;
    let mut sum_b = 0.0f32;
    let count = fold_zone_linear(frame, zone, step, |r, g, b| {
        sum_r += r * r;
        sum_g += g * g;
        sum_b += b * b;
    });
    if count == 0 {
        return LedColor::default();
    }
    let n = count as f32;
    LedColor {
        r: srgb_encode((sum_r / n).sqrt()),
        g: srgb_encode((sum_g / n).sqrt()),
        b: srgb_encode((sum_b / n).sqrt()),
    }
}

pub(super) fn channel_offsets(format: PixelFormat) -> (usize, usize, usize) {
    match format {
        PixelFormat::Bgra | PixelFormat::Bgrx => (2, 1, 0),
        PixelFormat::Rgba => (0, 1, 2),
        PixelFormat::Xrgb => (1, 2, 3),
    }
}

/// Bytes per pixel for each supported [`PixelFormat`]. All variants are 4-byte
/// today, but keeping this next to [`channel_offsets`] means a future 3-byte
/// or 8-byte format can be added without an off-by-one in the inner loop.
pub(super) fn pixel_size(format: PixelFormat) -> usize {
    match format {
        PixelFormat::Bgra | PixelFormat::Bgrx | PixelFormat::Rgba | PixelFormat::Xrgb => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid_bgra(width: u32, height: u32, b: u8, g: u8, r: u8) -> Frame {
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = b;
            px[1] = g;
            px[2] = r;
            px[3] = 255;
        }
        Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
        }
    }

    fn full_zone(rw: u32, rh: u32) -> LedMatrixConfig {
        LedMatrixConfig {
            reference_width: rw,
            reference_height: rh,
            zones: vec![LedZone {
                x: 0,
                y: 0,
                w: rw,
                h: rh,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn solid_red_frame_averages_to_red() {
        let frame = solid_bgra(8, 8, 0, 0, 255);
        let cfg = full_zone(8, 8);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(255, 0, 0));
    }

    #[test]
    fn mean_squared_uniform_zone_matches_input() {
        // Every pixel identical -> RMS equals that value, same as the mean.
        let frame = solid_bgra(8, 8, 0, 0, 255);
        let cfg = full_zone(8, 8);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::MeanSquared,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(255, 0, 0));
    }

    #[test]
    fn mean_squared_all_black_is_black() {
        let frame = solid_bgra(8, 8, 0, 0, 0);
        let cfg = full_zone(8, 8);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::MeanSquared,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(0, 0, 0));
    }

    #[test]
    fn mean_squared_is_brighter_than_mean_on_high_contrast() {
        // Left half fully red, right half black. RMS weights the bright pixels
        // more than the arithmetic mean, so the red channel comes out higher
        // while the untouched channels stay zero.
        let mut frame = solid_bgra(8, 8, 0, 0, 0);
        for y in 0..8 {
            for x in 0..4 {
                let p = (y * 8 + x) * 4;
                frame.buf[p + 2] = 255;
            }
        }
        let cfg = full_zone(8, 8);

        let mut mean = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut mean,
        );
        let mut ms = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::MeanSquared,
            &mut Vec::new(),
            &mut ms,
        );

        assert!(
            ms[0].r > mean[0].r,
            "RMS red {} should exceed mean red {}",
            ms[0].r,
            mean[0].r
        );
        assert_eq!((ms[0].g, ms[0].b), (0, 0));
        assert_eq!((mean[0].g, mean[0].b), (0, 0));
    }

    #[test]
    fn two_halves_average_independently() {
        let mut frame = solid_bgra(8, 8, 0, 0, 0);
        for y in 0..8 {
            for x in 0..4 {
                let p = (y * 8 + x) * 4;
                frame.buf[p + 2] = 200; // left half red
            }
            for x in 4..8 {
                let p = (y * 8 + x) * 4;
                frame.buf[p] = 100; // right half blue
            }
        }
        let cfg = LedMatrixConfig {
            reference_width: 8,
            reference_height: 8,
            zones: vec![
                LedZone {
                    x: 0,
                    y: 0,
                    w: 4,
                    h: 8,
                },
                LedZone {
                    x: 4,
                    y: 0,
                    w: 4,
                    h: 8,
                },
            ],
            ..Default::default()
        };
        let mut out = vec![LedColor::default(); 2];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(200, 0, 0));
        assert_eq!(out[1], LedColor::new(0, 0, 100));
    }

    #[test]
    fn honors_stride_with_padding() {
        // 4×4 image, stride = 24 bytes (16 px + 8 padding bytes per row).
        let width = 4u32;
        let height = 4u32;
        let stride = 24u32;
        let mut buf = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let p = (y * stride + x * 4) as usize;
                buf[p] = 50; // B
                buf[p + 1] = 100; // G
                buf[p + 2] = 150; // R
            }
        }
        let frame = Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
        };
        let cfg = full_zone(width, height);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(150, 100, 50));
    }

    #[test]
    fn rescales_zones_2x_upscale() {
        // Author at 4×4, capture at 8×8. Zone (0,0,2,2) covers the top-left quarter
        // of the reference frame, which is the top-left 4×4 of the actual frame.
        let mut buf = vec![0u8; 8 * 8 * 4];
        // top-left 4x4 = red, rest = blue
        for y in 0..8 {
            for x in 0..8 {
                let p = (y * 8 + x) * 4;
                if x < 4 && y < 4 {
                    buf[p + 2] = 255;
                } else {
                    buf[p] = 255;
                }
            }
        }
        let frame = Frame {
            buf,
            width: 8,
            height: 8,
            stride: 32,
            format: PixelFormat::Bgra,
        };
        let cfg = LedMatrixConfig {
            reference_width: 4,
            reference_height: 4,
            zones: vec![LedZone {
                x: 0,
                y: 0,
                w: 2,
                h: 2,
            }],
            ..Default::default()
        };
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(255, 0, 0));
    }

    #[test]
    fn rescales_zones_collapsed_zone_emits_black() {
        // Heavy downscale: ref 100×100 with a 1×1 zone, actual 10×10 frame. Scale 0.1
        // makes the scaled width and height round to zero. Must emit black, not panic.
        let frame = solid_bgra(10, 10, 0, 0, 255);
        let cfg = LedMatrixConfig {
            reference_width: 100,
            reference_height: 100,
            zones: vec![LedZone {
                x: 0,
                y: 0,
                w: 1,
                h: 1,
            }],
            ..Default::default()
        };
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::default());
    }

    #[test]
    fn rgba_format_reads_red_in_byte_zero() {
        let width = 2u32;
        let height = 2u32;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = 200; // R
            px[1] = 100; // G
            px[2] = 50; // B
            px[3] = 255;
        }
        let frame = Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Rgba,
        };
        let cfg = full_zone(width, height);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(200, 100, 50));
    }

    #[test]
    fn xrgb_format_ignores_padding_byte() {
        let width = 2u32;
        let height = 2u32;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = 99; // padding (must be ignored)
            px[1] = 10; // R
            px[2] = 20; // G
            px[3] = 30; // B
        }
        let frame = Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Xrgb,
        };
        let cfg = full_zone(width, height);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        assert_eq!(out[0], LedColor::new(10, 20, 30));
    }

    /// Independent reference implementation of the linear-light average.
    ///
    /// Computes the sRGB EOTF (decode) per channel per pixel using direct `powf`,
    /// arithmetic-means the linear values, then re-encodes via the inverse OETF.
    /// Deliberately written from scratch, no LUT, no helper reuse, so the
    /// production code has to disagree with it if it diverges from the spec.
    fn scalar_reference(frame: &Frame, cfg: &LedMatrixConfig) -> Vec<LedColor> {
        fn srgb_to_linear(c: u8) -> f64 {
            let v = c as f64 / 255.0;
            if v <= 0.040_45 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        }
        fn linear_to_srgb(l: f64) -> u8 {
            let l = l.clamp(0.0, 1.0);
            let v = if l <= 0.003_130_8 {
                l * 12.92
            } else {
                1.055 * l.powf(1.0 / 2.4) - 0.055
            };
            (v * 255.0).round().clamp(0.0, 255.0) as u8
        }
        let (r_idx, g_idx, b_idx) = match frame.format {
            PixelFormat::Bgra | PixelFormat::Bgrx => (2usize, 1usize, 0usize),
            PixelFormat::Rgba => (0, 1, 2),
            PixelFormat::Xrgb => (1, 2, 3),
        };
        let sx = frame.width as f32 / cfg.reference_width.max(1) as f32;
        let sy = frame.height as f32 / cfg.reference_height.max(1) as f32;
        let mut out = Vec::with_capacity(cfg.zones.len());
        for zone in &cfg.zones {
            let x = ((zone.x as f32) * sx).round() as u32;
            let y = ((zone.y as f32) * sy).round() as u32;
            let w = (((zone.w as f32) * sx).round() as u32).min(frame.width.saturating_sub(x));
            let h = (((zone.h as f32) * sy).round() as u32).min(frame.height.saturating_sub(y));
            if w == 0 || h == 0 {
                out.push(LedColor::default());
                continue;
            }
            let mut sr = 0.0f64;
            let mut sg = 0.0f64;
            let mut sb = 0.0f64;
            for dy in 0..h {
                for dx in 0..w {
                    let p = ((y + dy) * frame.stride + (x + dx) * 4) as usize;
                    sr += srgb_to_linear(frame.buf[p + r_idx]);
                    sg += srgb_to_linear(frame.buf[p + g_idx]);
                    sb += srgb_to_linear(frame.buf[p + b_idx]);
                }
            }
            let n = (w as f64) * (h as f64);
            out.push(LedColor {
                r: linear_to_srgb(sr / n),
                g: linear_to_srgb(sg / n),
                b: linear_to_srgb(sb / n),
            });
        }
        out
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(100))]
        #[test]
        fn matches_scalar_reference(
            width in 8u32..64,
            height in 8u32..64,
            scale_idx in 0u32..3,
            seed in proptest::prelude::any::<u64>(),
        ) {
            // Deterministic LCG fill, keeps the property reproducible without dragging in rand.
            let stride = width * 4;
            let mut state = seed.wrapping_add(1);
            let mut buf = vec![0u8; (stride * height) as usize];
            for byte in buf.iter_mut() {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                *byte = (state >> 56) as u8;
            }
            let frame = Frame {
                buf,
                width,
                height,
                stride,
                format: PixelFormat::Bgra,
            };
            let (rw, rh) = match scale_idx {
                0 => (width, height),
                1 => (width / 2, height / 2),
                _ => (width * 2, height * 2),
            };
            let cfg = LedMatrixConfig {
                reference_width: rw.max(1),
                reference_height: rh.max(1),
                zones: vec![
                    LedZone { x: 0, y: 0, w: rw.max(1) / 2, h: rh.max(1) / 2 },
                    LedZone { x: rw.max(1) / 2, y: 0, w: rw.max(1) / 2, h: rh.max(1) / 2 },
                    LedZone { x: 0, y: rh.max(1) / 2, w: rw.max(1) / 2, h: rh.max(1) / 2 },
                    LedZone { x: rw.max(1) / 2, y: rh.max(1) / 2, w: rw.max(1) / 2, h: rh.max(1) / 2 },
                ],
                ..Default::default()
            };
            let mut out = vec![LedColor::default(); cfg.zones.len()];
            average_zones(&frame, &cfg, 1, AveragingMode::Mean, &mut Vec::new(), &mut out);
            let expected = scalar_reference(&frame, &cfg);
            // Allow ±1 byte per channel: the production code uses a 256-entry
            // decode LUT plus an f32 encode, while the reference uses direct f64
            // powf throughout. Rounding can diverge by one in the last place.
            for (got, want) in out.iter().zip(expected.iter()) {
                for (g, w) in [(got.r, want.r), (got.g, want.g), (got.b, want.b)] {
                    proptest::prop_assert!(
                        g.abs_diff(w) <= 1,
                        "channel diverged: got {g}, want {w} (full got={got:?}, want={want:?})"
                    );
                }
            }
        }
    }

    #[test]
    fn checkerboard_white_black_averages_to_linear_midgrey() {
        // Half the pixels pure white, half pure black. Plain sRGB arithmetic mean
        // would give ~128 ("perceptual half-light"); the correct linear-light
        // average is 0.5 in linear, which re-encodes to ~188 in sRGB. The exact
        // sRGB encoding of 0.5 is `1.055 * 0.5^(1/2.4) - 0.055 ≈ 0.7354 * 255 ≈ 188`.
        // This test fails on a gamma-space averaging implementation by ~60 bytes.
        let width = 4u32;
        let height = 4u32;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        for y in 0..height {
            for x in 0..width {
                let p = ((y * stride) + x * 4) as usize;
                let white = (x + y) % 2 == 0;
                let v = if white { 255 } else { 0 };
                buf[p] = v;
                buf[p + 1] = v;
                buf[p + 2] = v;
                buf[p + 3] = 255;
            }
        }
        let frame = Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
        };
        let cfg = full_zone(width, height);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        // ±1 byte tolerance for LUT/encode rounding.
        for ch in [out[0].r, out[0].g, out[0].b] {
            assert!(
                (187..=189).contains(&ch),
                "expected linear-midgrey ~188, got {ch} (full {:?}). Likely a gamma-space mean.",
                out[0]
            );
        }
    }

    #[test]
    fn one_bright_pixel_in_dark_zone_outweighs_naive_mean() {
        // 1 white pixel + 15 black pixels. Linear average = 1/16 = 0.0625 in linear,
        // which encodes to sRGB byte ≈ 71. Plain sRGB mean would give 255/16 ≈ 16.
        let width = 4u32;
        let height = 4u32;
        let stride = width * 4;
        let mut buf = vec![0u8; (stride * height) as usize];
        // exactly one white pixel
        let p = 0;
        buf[p] = 255;
        buf[p + 1] = 255;
        buf[p + 2] = 255;
        buf[p + 3] = 255;
        let frame = Frame {
            buf,
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
        };
        let cfg = full_zone(width, height);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        for ch in [out[0].r, out[0].g, out[0].b] {
            assert!(
                (68..=74).contains(&ch),
                "expected linear-light ~71, got {ch}. Likely a gamma-space mean."
            );
        }
    }

    #[test]
    fn solid_midgrey_is_preserved_through_round_trip() {
        // A uniform sRGB 128 frame must produce sRGB 128 out: linearize, average
        // (identity for a constant), re-encode round-trips to the same byte.
        let frame = solid_bgra(4, 4, 128, 128, 128);
        let cfg = full_zone(4, 4);
        let mut out = vec![LedColor::default(); 1];
        average_zones(
            &frame,
            &cfg,
            1,
            AveragingMode::Mean,
            &mut Vec::new(),
            &mut out,
        );
        // Round-trip tolerance: f32 LUT encode can differ from input by 1 byte.
        for ch in [out[0].r, out[0].g, out[0].b] {
            assert!((127..=129).contains(&ch), "round-trip drift: {ch}");
        }
    }

    #[test]
    fn scale_zone_clamps_against_frame_bounds() {
        let zone = LedZone {
            x: 3,
            y: 3,
            w: 2,
            h: 2,
        };
        // sx = sy = 1, frame is only 4×4 so the zone hangs over the edge by 1px.
        let scaled = scale_zone(&zone, 1.0, 1.0, 4, 4);
        assert_eq!(scaled.x, 3);
        assert_eq!(scaled.y, 3);
        assert_eq!(scaled.w, 1);
        assert_eq!(scaled.h, 1);
    }
}
