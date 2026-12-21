use fearless_simd::{Level, Simd, SimdBase, u8x16, u8x32, u16x8, u16x16};

// L1-tiled, vertical-first separable Hermite downscaler using Q8 non-negative integer weights
// (`sum(w) == 256`). Because Hermite has no negative weights, `255 * 256 + 128 = 65408 <= u16::MAX`,
// so both vertical and horizontal passes accumulate directly in `u16` SIMD lanes without `u32`.
// Tiling 4 output rows at a time (16 for luma) keeps the vertical intermediate inside L1D cache
// and eliminates multi-megabyte temporary allocations.

#[derive(Clone, Copy)]
struct Tap4 {
    start: u32,
    w: [u16; 4],
}

#[derive(Clone, Copy)]
struct TapSpan {
    start: u32,
    offset: u32,
    len: u16,
}

enum AxisPlan {
    Identity,
    Fixed4(Vec<Tap4>),
    General {
        spans: Vec<TapSpan>,
        weights: Vec<u16>,
    },
}

pub(crate) struct FastDownscalePlan {
    vert: AxisPlan,
    horiz: AxisPlan,
    src_w: usize,
    dst_w: usize,
    dst_h: usize,
}

#[inline]
fn hermite(x: f64) -> f64 {
    let t = x.abs();
    if t >= 1.0 {
        0.0
    } else {
        (2.0 * t - 3.0) * t * t + 1.0
    }
}

fn build_axis_plan(src_len: usize, dst_len: usize) -> Option<AxisPlan> {
    if src_len == dst_len {
        return Some(AxisPlan::Identity);
    }
    // Only handle downscaling up to 4x where Q8 weights stay accurate (`<= 8` taps).
    if dst_len > src_len || src_len > dst_len * 4 || src_len < 4 {
        return None;
    }

    let scale = src_len as f64 / dst_len as f64;
    let radius = scale;

    let mut spans = Vec::with_capacity(dst_len);
    let mut all_weights: Vec<u16> = Vec::with_capacity(dst_len * 4);
    let mut max_taps = 0_usize;

    let mut raw_f = Vec::with_capacity(20);
    let mut q_w = Vec::with_capacity(20);
    let mut fracs: Vec<(usize, f64)> = Vec::with_capacity(20);

    for d in 0..dst_len {
        let center = (d as f64 + 0.5) * scale - 0.5;
        let left = (center - radius).ceil().max(0.0) as usize;
        let right = (center + radius).floor().min((src_len - 1) as f64) as usize;

        raw_f.clear();
        let mut sum = 0.0;
        for s in left..=right {
            let w = hermite((s as f64 - center) / scale);
            raw_f.push(w);
            sum += w;
        }
        if sum <= 0.0 {
            let nearest = center.round().clamp(0.0, (src_len - 1) as f64) as usize;
            let offset = all_weights.len() as u32;
            all_weights.push(256);
            spans.push(TapSpan {
                start: nearest as u32,
                offset,
                len: 1,
            });
            max_taps = max_taps.max(1);
            continue;
        }

        // Largest-remainder quantization to exact sum 256.
        q_w.clear();
        fracs.clear();
        let mut q_sum = 0_u32;
        for (idx, &w) in raw_f.iter().enumerate() {
            let scaled = (w / sum) * 256.0;
            let fl = scaled.floor();
            let qi = fl as u16;
            q_w.push(qi);
            q_sum += u32::from(qi);
            fracs.push((idx, scaled - fl));
        }
        let rem = 256_u32.saturating_sub(q_sum) as usize;
        if rem > 0 {
            fracs.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
            for &(idx, _) in fracs.iter().take(rem) {
                q_w[idx] += 1;
            }
        }

        // Trim leading/trailing zero weights.
        let mut first = 0_usize;
        while first < q_w.len() && q_w[first] == 0 {
            first += 1;
        }
        let mut last = q_w.len();
        while last > first && q_w[last - 1] == 0 {
            last -= 1;
        }
        let trimmed = &q_w[first..last];
        let offset = all_weights.len() as u32;
        all_weights.extend_from_slice(trimmed);
        spans.push(TapSpan {
            start: (left + first) as u32,
            offset,
            len: trimmed.len() as u16,
        });
        max_taps = max_taps.max(trimmed.len());
    }

    if max_taps <= 4 {
        let mut taps = Vec::with_capacity(dst_len);
        for span in &spans {
            let ws = &all_weights[span.offset as usize..span.offset as usize + span.len as usize];
            let mut start = span.start as usize;
            let mut w = [0_u16; 4];
            if start + 4 <= src_len {
                for (i, &wt) in ws.iter().enumerate() {
                    w[i] = wt;
                }
            } else {
                // Shift start left so `start + 4 <= src_len` always holds with zero edge branches.
                let new_start = src_len - 4;
                let shift = start - new_start;
                start = new_start;
                for (i, &wt) in ws.iter().enumerate() {
                    w[shift + i] = wt;
                }
            }
            taps.push(Tap4 {
                start: start as u32,
                w,
            });
        }
        Some(AxisPlan::Fixed4(taps))
    } else {
        Some(AxisPlan::General {
            spans,
            weights: all_weights,
        })
    }
}

impl FastDownscalePlan {
    pub(crate) fn new(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Option<Self> {
        let (src_w, src_h, dst_w, dst_h) = (
            src_w as usize,
            src_h as usize,
            dst_w as usize,
            dst_h as usize,
        );
        if dst_w == 0 || dst_h == 0 || (src_w == dst_w && src_h == dst_h) || src_w * src_h < 32_768
        {
            return None;
        }
        let vert = build_axis_plan(src_h, dst_h)?;
        let horiz = build_axis_plan(src_w, dst_w)?;
        Some(Self {
            vert,
            horiz,
            src_w,
            dst_w,
            dst_h,
        })
    }

    pub(crate) fn resample<const N: usize>(&self, level: Level, src: &[u8]) -> Vec<u8> {
        self.resample_subrect::<N>(level, src, 0, 0, self.dst_w, self.dst_h)
    }

    pub(crate) fn resample_subrect<const N: usize>(
        &self,
        level: Level,
        src: &[u8],
        dx0: usize,
        dy0: usize,
        out_w: usize,
        out_h: usize,
    ) -> Vec<u8> {
        let src_stride = self.src_w * N;
        let dst_stride = out_w * N;
        let dx1 = dx0 + out_w;
        let dy1 = dy0 + out_h;

        // Vertical-only path (no horizontal resampling): run straight into output.
        if matches!(self.horiz, AxisPlan::Identity) {
            if dx0 == 0 && out_w == self.src_w {
                return match &self.vert {
                    AxisPlan::Identity => src[dy0 * src_stride..dy1 * src_stride].to_vec(),
                    AxisPlan::Fixed4(taps) => {
                        let mut out = vec![0_u8; src_stride * out_h];
                        fearless_simd::dispatch!(level, simd => {
                            vertical_fixed4_simd(simd, src, src_stride, &mut out, &taps[dy0..dy1]);
                        });
                        out
                    }
                    AxisPlan::General { spans, weights } => {
                        let mut out = vec![0_u8; src_stride * out_h];
                        fearless_simd::dispatch!(level, simd => {
                            vertical_general_simd(
                                simd,
                                src,
                                src_stride,
                                &mut out,
                                &spans[dy0..dy1],
                                weights,
                            );
                        });
                        out
                    }
                };
            }
            let mut out = Vec::with_capacity(dst_stride * out_h);
            match &self.vert {
                AxisPlan::Identity => {
                    for row in src[dy0 * src_stride..dy1 * src_stride].chunks_exact(src_stride) {
                        out.extend_from_slice(&row[dx0 * N..dx1 * N]);
                    }
                }
                AxisPlan::Fixed4(taps) => {
                    let mut strip = vec![0_u8; src_stride * 4];
                    fearless_simd::dispatch!(level, simd => {
                        for chunk in taps[dy0..dy1].chunks(4) {
                            let h = chunk.len();
                            vertical_fixed4_simd(
                                simd,
                                src,
                                src_stride,
                                &mut strip[..h * src_stride],
                                chunk,
                            );
                            for row in strip[..h * src_stride].chunks_exact(src_stride) {
                                out.extend_from_slice(&row[dx0 * N..dx1 * N]);
                            }
                        }
                    });
                }
                AxisPlan::General { spans, weights } => {
                    let mut strip = vec![0_u8; src_stride * 4];
                    fearless_simd::dispatch!(level, simd => {
                        for chunk in spans[dy0..dy1].chunks(4) {
                            let h = chunk.len();
                            vertical_general_simd(
                                simd,
                                src,
                                src_stride,
                                &mut strip[..h * src_stride],
                                chunk,
                                weights,
                            );
                            for row in strip[..h * src_stride].chunks_exact(src_stride) {
                                out.extend_from_slice(&row[dx0 * N..dx1 * N]);
                            }
                        }
                    });
                }
            }
            return out;
        }

        let mut out = vec![0_u8; dst_stride * out_h];

        // Horizontal-only path (no vertical resampling).
        if matches!(self.vert, AxisPlan::Identity) {
            let h_src = &src[dy0 * src_stride..dy1 * src_stride];
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if out_w * out_h >= 65_536 && out_h >= 16 {
                use rayon::prelude::*;
                let strip_h = if N == 1 { 16 } else { 4 };
                out.par_chunks_mut(dst_stride * strip_h)
                    .enumerate()
                    .for_each(|(strip_idx, out_chunk)| {
                        let y = strip_idx * strip_h;
                        let h = out_chunk.len() / dst_stride;
                        let src_chunk = &h_src[y * src_stride..(y + h) * src_stride];
                        fearless_simd::dispatch!(level, simd => {
                            run_horiz_simd::<_, N>(
                                simd,
                                src_chunk,
                                src_stride,
                                out_chunk,
                                dst_stride,
                                &self.horiz,
                                dx0,
                                dx1,
                            );
                        });
                    });
                return out;
            }
            fearless_simd::dispatch!(level, simd => {
                run_horiz_simd::<_, N>(simd, h_src, src_stride, &mut out, dst_stride, &self.horiz, dx0, dx1);
            });
            return out;
        }

        // L1-tiled vertical -> horizontal: process `strip_h` rows at a time so the intermediate
        // buffer stays hot in L1D cache instead of allocating tens of MB.
        let strip_h = if N == 1 { 16 } else { 4 };

        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if out_w * out_h >= 131_072 && out_h >= strip_h * 4 {
            use rayon::prelude::*;
            let threads = rayon::current_num_threads().max(1);
            let rows_per_task = (out_h / (threads * 2)).max(strip_h).div_ceil(strip_h) * strip_h;
            out.par_chunks_mut(dst_stride * rows_per_task)
                .enumerate()
                .for_each_init(
                    || vec![0_u8; src_stride * strip_h],
                    |strip, (task_idx, out_block)| {
                        let y_base = task_idx * rows_per_task;
                        let block_h = out_block.len() / dst_stride;
                        let mut y = 0_usize;
                        while y < block_h {
                            let h = (block_h - y).min(strip_h);
                            let v_out = &mut strip[..h * src_stride];
                            let out_chunk = &mut out_block[y * dst_stride..(y + h) * dst_stride];
                            fearless_simd::dispatch!(level, simd => {
                                match &self.vert {
                                    AxisPlan::Fixed4(v_taps) => {
                                        vertical_fixed4_simd(
                                            simd,
                                            src,
                                            src_stride,
                                            v_out,
                                            &v_taps[dy0 + y_base + y..dy0 + y_base + y + h],
                                        );
                                    }
                                    AxisPlan::General {
                                        spans: v_spans,
                                        weights: v_weights,
                                    } => {
                                        vertical_general_simd(
                                            simd,
                                            src,
                                            src_stride,
                                            v_out,
                                            &v_spans[dy0 + y_base + y..dy0 + y_base + y + h],
                                            v_weights,
                                        );
                                    }
                                    AxisPlan::Identity => unreachable!(),
                                }
                                run_horiz_simd::<_, N>(
                                    simd,
                                    v_out,
                                    src_stride,
                                    out_chunk,
                                    dst_stride,
                                    &self.horiz,
                                    dx0,
                                    dx1,
                                );
                            });
                            y += h;
                        }
                    },
                );
            return out;
        }

        let mut strip = vec![0_u8; src_stride * strip_h.min(out_h)];

        fearless_simd::dispatch!(level, simd => {
            match &self.vert {
                AxisPlan::Fixed4(v_taps) => {
                    let mut y = 0_usize;
                    while y < out_h {
                        let h = (out_h - y).min(strip_h);
                        let v_out = &mut strip[..h * src_stride];
                        vertical_fixed4_simd(
                            simd,
                            src,
                            src_stride,
                            v_out,
                            &v_taps[dy0 + y..dy0 + y + h],
                        );
                        run_horiz_simd::<_, N>(
                            simd,
                            v_out,
                            src_stride,
                            &mut out[y * dst_stride..(y + h) * dst_stride],
                            dst_stride,
                            &self.horiz,
                            dx0,
                            dx1,
                        );
                        y += h;
                    }
                }
                AxisPlan::General {
                    spans: v_spans,
                    weights: v_weights,
                } => {
                    let mut y = 0_usize;
                    while y < out_h {
                        let h = (out_h - y).min(strip_h);
                        let v_out = &mut strip[..h * src_stride];
                        vertical_general_simd(
                            simd,
                            src,
                            src_stride,
                            v_out,
                            &v_spans[dy0 + y..dy0 + y + h],
                            v_weights,
                        );
                        run_horiz_simd::<_, N>(
                            simd,
                            v_out,
                            src_stride,
                            &mut out[y * dst_stride..(y + h) * dst_stride],
                            dst_stride,
                            &self.horiz,
                            dx0,
                            dx1,
                        );
                        y += h;
                    }
                }
                AxisPlan::Identity => unreachable!(),
            }
        });

        out
    }

    pub(crate) fn source_row_range(&self, dy0: usize, dy1: usize) -> (usize, usize) {
        match &self.vert {
            AxisPlan::Identity => (dy0, dy1),
            AxisPlan::Fixed4(taps) => {
                let s0 = taps[dy0].start as usize;
                let s1 = taps[dy1 - 1].start as usize + 4;
                (s0, s1)
            }
            AxisPlan::General { spans, .. } => {
                let s0 = spans[dy0].start as usize;
                let last = spans[dy1 - 1];
                let s1 = last.start as usize + last.len as usize;
                (s0, s1)
            }
        }
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn run_horiz_simd<S: Simd, const N: usize>(
    simd: S,
    h_src: &[u8],
    src_stride: usize,
    out: &mut [u8],
    dst_stride: usize,
    horiz: &AxisPlan,
    dx0: usize,
    dx1: usize,
) {
    match horiz {
        AxisPlan::Fixed4(taps) => {
            let h_taps = &taps[dx0..dx1];
            match N {
                1 => horiz_fixed4_luma_simd(simd, h_src, src_stride, out, dst_stride, h_taps),
                3 => horiz_fixed4_rgb_simd(simd, h_src, src_stride, out, dst_stride, h_taps),
                4 => horiz_fixed4_rgba_simd(simd, h_src, src_stride, out, dst_stride, h_taps),
                _ => unreachable!(),
            }
        }
        AxisPlan::General { spans, weights } => {
            let h_spans = &spans[dx0..dx1];
            match N {
                1 => {
                    horiz_general_luma_simd(
                        simd, h_src, src_stride, out, dst_stride, h_spans, weights,
                    );
                }
                3 => {
                    horiz_general_rgb_simd(
                        simd, h_src, src_stride, out, dst_stride, h_spans, weights,
                    );
                }
                4 => {
                    horiz_general_rgba_simd(
                        simd, h_src, src_stride, out, dst_stride, h_spans, weights,
                    );
                }
                _ => unreachable!(),
            }
        }
        AxisPlan::Identity => unreachable!(),
    }
}

#[inline(always)]
fn vertical_fixed4_simd<S: Simd>(
    simd: S,
    src: &[u8],
    stride: usize,
    dst: &mut [u8],
    taps: &[Tap4],
) {
    let round = u16x16::splat(simd, 128);
    let simd_bytes = stride / 32 * 32;

    for (dst_row, tap) in dst.chunks_exact_mut(stride).zip(taps) {
        let s = tap.start as usize;
        let r0 = &src[s * stride..(s + 1) * stride];
        let r1 = &src[(s + 1) * stride..(s + 2) * stride];
        let r2 = &src[(s + 2) * stride..(s + 3) * stride];
        let r3 = &src[(s + 3) * stride..(s + 4) * stride];
        let [w0, w1, w2, w3] = tap.w;

        let (dst_simd, dst_tail) = dst_row.split_at_mut(simd_bytes);
        let (r0s, r0t) = r0.split_at(simd_bytes);
        let (r1s, r1t) = r1.split_at(simd_bytes);
        let (r2s, r2t) = r2.split_at(simd_bytes);
        let (r3s, r3t) = r3.split_at(simd_bytes);

        if w3 == 0 && w0 != 0 {
            if w2 == 0 {
                let vw0 = u16x16::splat(simd, w0);
                let vw1 = u16x16::splat(simd, w1);
                for ((out, a), b) in dst_simd
                    .as_chunks_mut::<32>()
                    .0
                    .iter_mut()
                    .zip(r0s.as_chunks::<32>().0)
                    .zip(r1s.as_chunks::<32>().0)
                {
                    let (l0, h0) = simd.widen_u8x32(u8x32::from_slice(simd, a));
                    let (l1, h1) = simd.widen_u8x32(u8x32::from_slice(simd, b));
                    let lo = (round + l0 * vw0 + l1 * vw1) >> 8;
                    let hi = (round + h0 * vw0 + h1 * vw1) >> 8;
                    simd.narrow_u16x16(lo, hi).store_slice(out);
                }
            } else {
                let vw0 = u16x16::splat(simd, w0);
                let vw1 = u16x16::splat(simd, w1);
                let vw2 = u16x16::splat(simd, w2);
                for (((out, a), b), c) in dst_simd
                    .as_chunks_mut::<32>()
                    .0
                    .iter_mut()
                    .zip(r0s.as_chunks::<32>().0)
                    .zip(r1s.as_chunks::<32>().0)
                    .zip(r2s.as_chunks::<32>().0)
                {
                    let (l0, h0) = simd.widen_u8x32(u8x32::from_slice(simd, a));
                    let (l1, h1) = simd.widen_u8x32(u8x32::from_slice(simd, b));
                    let (l2, h2) = simd.widen_u8x32(u8x32::from_slice(simd, c));
                    let lo = (round + l0 * vw0 + l1 * vw1 + l2 * vw2) >> 8;
                    let hi = (round + h0 * vw0 + h1 * vw1 + h2 * vw2) >> 8;
                    simd.narrow_u16x16(lo, hi).store_slice(out);
                }
            }
        } else {
            let vw0 = u16x16::splat(simd, w0);
            let vw1 = u16x16::splat(simd, w1);
            let vw2 = u16x16::splat(simd, w2);
            let vw3 = u16x16::splat(simd, w3);
            for ((((out, a), b), c), d) in dst_simd
                .as_chunks_mut::<32>()
                .0
                .iter_mut()
                .zip(r0s.as_chunks::<32>().0)
                .zip(r1s.as_chunks::<32>().0)
                .zip(r2s.as_chunks::<32>().0)
                .zip(r3s.as_chunks::<32>().0)
            {
                let (l0, h0) = simd.widen_u8x32(u8x32::from_slice(simd, a));
                let (l1, h1) = simd.widen_u8x32(u8x32::from_slice(simd, b));
                let (l2, h2) = simd.widen_u8x32(u8x32::from_slice(simd, c));
                let (l3, h3) = simd.widen_u8x32(u8x32::from_slice(simd, d));
                let lo = (round + l0 * vw0 + l1 * vw1 + l2 * vw2 + l3 * vw3) >> 8;
                let hi = (round + h0 * vw0 + h1 * vw1 + h2 * vw2 + h3 * vw3) >> 8;
                simd.narrow_u16x16(lo, hi).store_slice(out);
            }
        }

        for ((((out, &a), &b), &c), &d) in dst_tail.iter_mut().zip(r0t).zip(r1t).zip(r2t).zip(r3t) {
            *out = ((128
                + u32::from(a) * u32::from(w0)
                + u32::from(b) * u32::from(w1)
                + u32::from(c) * u32::from(w2)
                + u32::from(d) * u32::from(w3))
                >> 8) as u8;
        }
    }
}

#[inline(always)]
fn vertical_general_simd<S: Simd>(
    simd: S,
    src: &[u8],
    stride: usize,
    dst: &mut [u8],
    spans: &[TapSpan],
    weights: &[u16],
) {
    let round = u16x16::splat(simd, 128);
    let simd_bytes = stride / 32 * 32;

    for (dst_row, span) in dst.chunks_exact_mut(stride).zip(spans) {
        let start = span.start as usize;
        let ws = &weights[span.offset as usize..span.offset as usize + span.len as usize];

        let mut x = 0_usize;
        while x < simd_bytes {
            let mut lo = round;
            let mut hi = round;
            for (k, &w) in ws.iter().enumerate() {
                let vw = u16x16::splat(simd, w);
                let row_slice = &src[(start + k) * stride + x..(start + k) * stride + x + 32];
                let (l, h) = simd.widen_u8x32(u8x32::from_slice(simd, row_slice));
                lo += l * vw;
                hi += h * vw;
            }
            simd.narrow_u16x16(lo >> 8, hi >> 8)
                .store_slice(&mut dst_row[x..x + 32]);
            x += 32;
        }

        for bx in simd_bytes..stride {
            let mut acc = 128_u32;
            for (k, &w) in ws.iter().enumerate() {
                acc += u32::from(src[(start + k) * stride + bx]) * u32::from(w);
            }
            dst_row[bx] = (acc >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_fixed4_luma_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    taps: &[Tap4],
) {
    let round = u16x8::splat(simd, 128);
    let mut src_chunks = src.chunks_exact(src_stride * 16);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 16);

    for (s16, d16) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let rows: [&[u8]; 16] =
            core::array::from_fn(|i| &s16[i * src_stride..(i + 1) * src_stride]);

        for (x, tap) in taps.iter().enumerate() {
            let s = tap.start as usize;
            let [w0, w1, w2, w3] = tap.w;

            let mut acc_lo = round;
            let mut acc_hi = round;

            macro_rules! accum_tap {
                ($off:expr, $w:expr) => {{
                    let p = s + $off;
                    let bytes: [u8; 16] = [
                        rows[0][p],
                        rows[1][p],
                        rows[2][p],
                        rows[3][p],
                        rows[4][p],
                        rows[5][p],
                        rows[6][p],
                        rows[7][p],
                        rows[8][p],
                        rows[9][p],
                        rows[10][p],
                        rows[11][p],
                        rows[12][p],
                        rows[13][p],
                        rows[14][p],
                        rows[15][p],
                    ];
                    let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &bytes));
                    let vw = u16x8::splat(simd, $w);
                    acc_lo += lo * vw;
                    acc_hi += hi * vw;
                }};
            }

            if w0 != 0 {
                accum_tap!(0, w0);
            }
            if w1 != 0 {
                accum_tap!(1, w1);
            }
            if w2 != 0 {
                accum_tap!(2, w2);
            }
            if w3 != 0 {
                accum_tap!(3, w3);
            }

            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            for (r, &v) in out16.iter().enumerate() {
                d16[r * dst_stride + x] = v;
            }
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, tap) in o.iter_mut().zip(taps) {
            let s = tap.start as usize;
            let a = &r[s..s + 4];
            *p = ((128
                + u32::from(a[0]) * u32::from(tap.w[0])
                + u32::from(a[1]) * u32::from(tap.w[1])
                + u32::from(a[2]) * u32::from(tap.w[2])
                + u32::from(a[3]) * u32::from(tap.w[3]))
                >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_general_luma_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    spans: &[TapSpan],
    weights: &[u16],
) {
    let round = u16x8::splat(simd, 128);
    let mut src_chunks = src.chunks_exact(src_stride * 16);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 16);

    for (s16, d16) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let rows: [&[u8]; 16] =
            core::array::from_fn(|i| &s16[i * src_stride..(i + 1) * src_stride]);

        for (x, span) in spans.iter().enumerate() {
            let s = span.start as usize;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let mut acc_lo = round;
            let mut acc_hi = round;
            for (k, &w) in ws.iter().enumerate() {
                let p = s + k;
                let bytes: [u8; 16] = [
                    rows[0][p],
                    rows[1][p],
                    rows[2][p],
                    rows[3][p],
                    rows[4][p],
                    rows[5][p],
                    rows[6][p],
                    rows[7][p],
                    rows[8][p],
                    rows[9][p],
                    rows[10][p],
                    rows[11][p],
                    rows[12][p],
                    rows[13][p],
                    rows[14][p],
                    rows[15][p],
                ];
                let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &bytes));
                let vw = u16x8::splat(simd, w);
                acc_lo += lo * vw;
                acc_hi += hi * vw;
            }
            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            for (r, &v) in out16.iter().enumerate() {
                d16[r * dst_stride + x] = v;
            }
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, span) in o.iter_mut().zip(spans) {
            let s = span.start as usize;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let mut acc = 128_u32;
            for (&px, &w) in r[s..s + len].iter().zip(ws) {
                acc += u32::from(px) * u32::from(w);
            }
            *p = (acc >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_fixed4_rgb_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    taps: &[Tap4],
) {
    let round = u16x8::splat(simd, 128);
    // Number of taps where `(start + 3) * 3 + 4 <= src_stride` so 4-byte loads stay in-bounds.
    let safe_len = taps
        .iter()
        .rposition(|t| (t.start as usize + 3) * 3 + 4 <= src_stride)
        .map_or(0, |i| i + 1);

    let mut src_chunks = src.chunks_exact(src_stride * 4);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 4);

    for (s4, d4) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let r0 = &s4[0..src_stride];
        let r1 = &s4[src_stride..src_stride * 2];
        let r2 = &s4[src_stride * 2..src_stride * 3];
        let r3 = &s4[src_stride * 3..src_stride * 4];

        let (o0, rest) = d4.split_at_mut(dst_stride);
        let (o1, rest) = rest.split_at_mut(dst_stride);
        let (o2, o3) = rest.split_at_mut(dst_stride);

        let o0c = o0.as_chunks_mut::<3>().0;
        let o1c = o1.as_chunks_mut::<3>().0;
        let o2c = o2.as_chunks_mut::<3>().0;
        let o3c = o3.as_chunks_mut::<3>().0;

        for x in 0..safe_len {
            let tap = taps[x];
            let s = tap.start as usize * 3;
            let [w0, w1, w2, w3] = tap.w;

            let mut acc_lo = round;
            let mut acc_hi = round;

            macro_rules! accum_tap {
                ($byte_off:expr, $w:expr) => {{
                    let p = s + $byte_off;
                    let mut b = [0_u8; 16];
                    b[0..4].copy_from_slice(&r0[p..p + 4]);
                    b[4..8].copy_from_slice(&r1[p..p + 4]);
                    b[8..12].copy_from_slice(&r2[p..p + 4]);
                    b[12..16].copy_from_slice(&r3[p..p + 4]);
                    let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &b));
                    let vw = u16x8::splat(simd, $w);
                    acc_lo += lo * vw;
                    acc_hi += hi * vw;
                }};
            }

            if w0 != 0 {
                accum_tap!(0, w0);
            }
            if w1 != 0 {
                accum_tap!(3, w1);
            }
            if w2 != 0 {
                accum_tap!(6, w2);
            }
            if w3 != 0 {
                accum_tap!(9, w3);
            }

            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            o0c[x].copy_from_slice(&out16[0..3]);
            o1c[x].copy_from_slice(&out16[4..7]);
            o2c[x].copy_from_slice(&out16[8..11]);
            o3c[x].copy_from_slice(&out16[12..15]);
        }

        for x in safe_len..taps.len() {
            let tap = taps[x];
            let s = tap.start as usize * 3;
            let w0 = u32::from(tap.w[0]);
            let w1 = u32::from(tap.w[1]);
            let w2 = u32::from(tap.w[2]);
            let w3 = u32::from(tap.w[3]);
            for (r, p) in [
                (r0, &mut o0c[x]),
                (r1, &mut o1c[x]),
                (r2, &mut o2c[x]),
                (r3, &mut o3c[x]),
            ] {
                let a = &r[s..s + 12];
                p[0] = ((128
                    + u32::from(a[0]) * w0
                    + u32::from(a[3]) * w1
                    + u32::from(a[6]) * w2
                    + u32::from(a[9]) * w3)
                    >> 8) as u8;
                p[1] = ((128
                    + u32::from(a[1]) * w0
                    + u32::from(a[4]) * w1
                    + u32::from(a[7]) * w2
                    + u32::from(a[10]) * w3)
                    >> 8) as u8;
                p[2] = ((128
                    + u32::from(a[2]) * w0
                    + u32::from(a[5]) * w1
                    + u32::from(a[8]) * w2
                    + u32::from(a[11]) * w3)
                    >> 8) as u8;
            }
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, tap) in o.as_chunks_mut::<3>().0.iter_mut().zip(taps) {
            let s = tap.start as usize * 3;
            let w0 = u32::from(tap.w[0]);
            let w1 = u32::from(tap.w[1]);
            let w2 = u32::from(tap.w[2]);
            let w3 = u32::from(tap.w[3]);
            let a = &r[s..s + 12];
            p[0] = ((128
                + u32::from(a[0]) * w0
                + u32::from(a[3]) * w1
                + u32::from(a[6]) * w2
                + u32::from(a[9]) * w3)
                >> 8) as u8;
            p[1] = ((128
                + u32::from(a[1]) * w0
                + u32::from(a[4]) * w1
                + u32::from(a[7]) * w2
                + u32::from(a[10]) * w3)
                >> 8) as u8;
            p[2] = ((128
                + u32::from(a[2]) * w0
                + u32::from(a[5]) * w1
                + u32::from(a[8]) * w2
                + u32::from(a[11]) * w3)
                >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_general_rgb_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    spans: &[TapSpan],
    weights: &[u16],
) {
    let round = u16x8::splat(simd, 128);
    let safe_len = spans
        .iter()
        .rposition(|sp| (sp.start as usize + sp.len as usize - 1) * 3 + 4 <= src_stride)
        .map_or(0, |i| i + 1);

    let mut src_chunks = src.chunks_exact(src_stride * 4);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 4);

    for (s4, d4) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let r0 = &s4[0..src_stride];
        let r1 = &s4[src_stride..src_stride * 2];
        let r2 = &s4[src_stride * 2..src_stride * 3];
        let r3 = &s4[src_stride * 3..src_stride * 4];

        let (o0, rest) = d4.split_at_mut(dst_stride);
        let (o1, rest) = rest.split_at_mut(dst_stride);
        let (o2, o3) = rest.split_at_mut(dst_stride);

        let o0c = o0.as_chunks_mut::<3>().0;
        let o1c = o1.as_chunks_mut::<3>().0;
        let o2c = o2.as_chunks_mut::<3>().0;
        let o3c = o3.as_chunks_mut::<3>().0;

        for x in 0..safe_len {
            let span = spans[x];
            let s = span.start as usize * 3;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let mut acc_lo = round;
            let mut acc_hi = round;
            for (k, &w) in ws.iter().enumerate() {
                let p = s + k * 3;
                let mut b = [0_u8; 16];
                b[0..4].copy_from_slice(&r0[p..p + 4]);
                b[4..8].copy_from_slice(&r1[p..p + 4]);
                b[8..12].copy_from_slice(&r2[p..p + 4]);
                b[12..16].copy_from_slice(&r3[p..p + 4]);
                let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &b));
                let vw = u16x8::splat(simd, w);
                acc_lo += lo * vw;
                acc_hi += hi * vw;
            }
            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            o0c[x].copy_from_slice(&out16[0..3]);
            o1c[x].copy_from_slice(&out16[4..7]);
            o2c[x].copy_from_slice(&out16[8..11]);
            o3c[x].copy_from_slice(&out16[12..15]);
        }

        for x in safe_len..spans.len() {
            let span = spans[x];
            let s = span.start as usize * 3;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            for (r, p) in [
                (r0, &mut o0c[x]),
                (r1, &mut o1c[x]),
                (r2, &mut o2c[x]),
                (r3, &mut o3c[x]),
            ] {
                let (mut ar, mut ag, mut ab) = (128_u32, 128_u32, 128_u32);
                for (px, &w) in r[s..s + len * 3].as_chunks::<3>().0.iter().zip(ws) {
                    let w = u32::from(w);
                    ar += u32::from(px[0]) * w;
                    ag += u32::from(px[1]) * w;
                    ab += u32::from(px[2]) * w;
                }
                p[0] = (ar >> 8) as u8;
                p[1] = (ag >> 8) as u8;
                p[2] = (ab >> 8) as u8;
            }
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, span) in o.as_chunks_mut::<3>().0.iter_mut().zip(spans) {
            let s = span.start as usize * 3;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let (mut ar, mut ag, mut ab) = (128_u32, 128_u32, 128_u32);
            for (px, &w) in r[s..s + len * 3].as_chunks::<3>().0.iter().zip(ws) {
                let w = u32::from(w);
                ar += u32::from(px[0]) * w;
                ag += u32::from(px[1]) * w;
                ab += u32::from(px[2]) * w;
            }
            p[0] = (ar >> 8) as u8;
            p[1] = (ag >> 8) as u8;
            p[2] = (ab >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_fixed4_rgba_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    taps: &[Tap4],
) {
    let round = u16x8::splat(simd, 128);
    let mut src_chunks = src.chunks_exact(src_stride * 4);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 4);

    for (s4, d4) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let r0 = &s4[0..src_stride];
        let r1 = &s4[src_stride..src_stride * 2];
        let r2 = &s4[src_stride * 2..src_stride * 3];
        let r3 = &s4[src_stride * 3..src_stride * 4];

        let (o0, rest) = d4.split_at_mut(dst_stride);
        let (o1, rest) = rest.split_at_mut(dst_stride);
        let (o2, o3) = rest.split_at_mut(dst_stride);

        let o0c = o0.as_chunks_mut::<4>().0;
        let o1c = o1.as_chunks_mut::<4>().0;
        let o2c = o2.as_chunks_mut::<4>().0;
        let o3c = o3.as_chunks_mut::<4>().0;

        for (x, tap) in taps.iter().enumerate() {
            let s = tap.start as usize * 4;
            let [w0, w1, w2, w3] = tap.w;
            let mut acc_lo = round;
            let mut acc_hi = round;

            macro_rules! accum_tap {
                ($byte_off:expr, $w:expr) => {{
                    let p = s + $byte_off;
                    let mut b = [0_u8; 16];
                    b[0..4].copy_from_slice(&r0[p..p + 4]);
                    b[4..8].copy_from_slice(&r1[p..p + 4]);
                    b[8..12].copy_from_slice(&r2[p..p + 4]);
                    b[12..16].copy_from_slice(&r3[p..p + 4]);
                    let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &b));
                    let vw = u16x8::splat(simd, $w);
                    acc_lo += lo * vw;
                    acc_hi += hi * vw;
                }};
            }

            if w0 != 0 {
                accum_tap!(0, w0);
            }
            if w1 != 0 {
                accum_tap!(4, w1);
            }
            if w2 != 0 {
                accum_tap!(8, w2);
            }
            if w3 != 0 {
                accum_tap!(12, w3);
            }

            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            o0c[x].copy_from_slice(&out16[0..4]);
            o1c[x].copy_from_slice(&out16[4..8]);
            o2c[x].copy_from_slice(&out16[8..12]);
            o3c[x].copy_from_slice(&out16[12..16]);
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, tap) in o.as_chunks_mut::<4>().0.iter_mut().zip(taps) {
            let s = tap.start as usize * 4;
            let w0 = u32::from(tap.w[0]);
            let w1 = u32::from(tap.w[1]);
            let w2 = u32::from(tap.w[2]);
            let w3 = u32::from(tap.w[3]);
            let a = &r[s..s + 16];
            p[0] = ((128
                + u32::from(a[0]) * w0
                + u32::from(a[4]) * w1
                + u32::from(a[8]) * w2
                + u32::from(a[12]) * w3)
                >> 8) as u8;
            p[1] = ((128
                + u32::from(a[1]) * w0
                + u32::from(a[5]) * w1
                + u32::from(a[9]) * w2
                + u32::from(a[13]) * w3)
                >> 8) as u8;
            p[2] = ((128
                + u32::from(a[2]) * w0
                + u32::from(a[6]) * w1
                + u32::from(a[10]) * w2
                + u32::from(a[14]) * w3)
                >> 8) as u8;
            p[3] = ((128
                + u32::from(a[3]) * w0
                + u32::from(a[7]) * w1
                + u32::from(a[11]) * w2
                + u32::from(a[15]) * w3)
                >> 8) as u8;
        }
    }
}

#[inline(always)]
fn horiz_general_rgba_simd<S: Simd>(
    simd: S,
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    spans: &[TapSpan],
    weights: &[u16],
) {
    let round = u16x8::splat(simd, 128);
    let mut src_chunks = src.chunks_exact(src_stride * 4);
    let mut dst_chunks = dst.chunks_exact_mut(dst_stride * 4);

    for (s4, d4) in src_chunks.by_ref().zip(dst_chunks.by_ref()) {
        let r0 = &s4[0..src_stride];
        let r1 = &s4[src_stride..src_stride * 2];
        let r2 = &s4[src_stride * 2..src_stride * 3];
        let r3 = &s4[src_stride * 3..src_stride * 4];

        let (o0, rest) = d4.split_at_mut(dst_stride);
        let (o1, rest) = rest.split_at_mut(dst_stride);
        let (o2, o3) = rest.split_at_mut(dst_stride);

        let o0c = o0.as_chunks_mut::<4>().0;
        let o1c = o1.as_chunks_mut::<4>().0;
        let o2c = o2.as_chunks_mut::<4>().0;
        let o3c = o3.as_chunks_mut::<4>().0;

        for (x, span) in spans.iter().enumerate() {
            let s = span.start as usize * 4;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let mut acc_lo = round;
            let mut acc_hi = round;
            for (k, &w) in ws.iter().enumerate() {
                let p = s + k * 4;
                let mut b = [0_u8; 16];
                b[0..4].copy_from_slice(&r0[p..p + 4]);
                b[4..8].copy_from_slice(&r1[p..p + 4]);
                b[8..12].copy_from_slice(&r2[p..p + 4]);
                b[12..16].copy_from_slice(&r3[p..p + 4]);
                let (lo, hi) = simd.widen_u8x16(u8x16::from_slice(simd, &b));
                let vw = u16x8::splat(simd, w);
                acc_lo += lo * vw;
                acc_hi += hi * vw;
            }
            let mut out16 = [0_u8; 16];
            simd.narrow_u16x8(acc_lo >> 8, acc_hi >> 8)
                .store_slice(&mut out16);
            o0c[x].copy_from_slice(&out16[0..4]);
            o1c[x].copy_from_slice(&out16[4..8]);
            o2c[x].copy_from_slice(&out16[8..12]);
            o3c[x].copy_from_slice(&out16[12..16]);
        }
    }

    for (r, o) in src_chunks
        .remainder()
        .chunks_exact(src_stride)
        .zip(dst_chunks.into_remainder().chunks_exact_mut(dst_stride))
    {
        for (p, span) in o.as_chunks_mut::<4>().0.iter_mut().zip(spans) {
            let s = span.start as usize * 4;
            let len = span.len as usize;
            let ws = &weights[span.offset as usize..span.offset as usize + len];
            let (mut ar, mut ag, mut ab, mut aa) = (128_u32, 128_u32, 128_u32, 128_u32);
            for (px, &w) in r[s..s + len * 4].as_chunks::<4>().0.iter().zip(ws) {
                let w = u32::from(w);
                ar += u32::from(px[0]) * w;
                ag += u32::from(px[1]) * w;
                ab += u32::from(px[2]) * w;
                aa += u32::from(px[3]) * w;
            }
            p[0] = (ar >> 8) as u8;
            p[1] = (ag >> 8) as u8;
            p[2] = (ab >> 8) as u8;
            p[3] = (aa >> 8) as u8;
        }
    }
}
