use alloc::vec;
use alloc::vec::Vec;

use super::build::{Decomposition, SubBand};
use super::codestream::WaveletTransform;
use super::decode::{DecompositionStorage, TileDecodeContext};
use super::rect::IntRect;
use crate::cancel::Cancel;
use crate::error::Result;
use crate::j2c::Header;
use crate::math::{self, Level, SIMD_WIDTH, Simd, dispatch, f32x8};

pub(crate) struct IDWTOutput {
    pub(crate) coefficients: Vec<f32>,
    pub(crate) rect: IntRect,
}

impl Default for IDWTOutput {
    fn default() -> Self {
        Self {
            coefficients: vec![],
            rect: IntRect::from_ltrb(0, 0, u32::MAX, u32::MAX),
        }
    }
}

struct IDWTTempOutput {
    rect: IntRect,
}

pub(crate) fn apply(
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    tile_ctx: &mut TileDecodeContext,
    component_idx: usize,
    header: &Header,
    transform: WaveletTransform,
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<bool> {
    let tile_decompositions = &storage.tile_decompositions[component_idx];

    let mut decompositions = &storage.decompositions[tile_decompositions.decompositions.clone()];
    decompositions = &decompositions[..decompositions
        .len()
        .saturating_sub(header.skipped_resolution_levels as usize)];
    let ll_sub_band = &storage.sub_bands[tile_decompositions.first_ll_sub_band];

    let (scratch_buf, output) = (&mut tile_ctx.idwt_scratch_buffer, &mut tile_ctx.idwt_output);

    let estimate_buffer_size = |decomposition: &Decomposition| {
        let total_width = decomposition.rect.width() as usize;
        let total_height = decomposition.rect.height() as usize;

        let min = total_width * total_height;
        // Sub-bands can be offset by one sample.
        let max = (total_width + 1) * (total_height + 1);

        (min, max)
    };

    if decompositions.is_empty() {
        output.coefficients.clear();
        output
            .coefficients
            .extend_from_slice(&sub_band_coefficients[ll_sub_band.coefficients.clone()]);

        output.rect = ll_sub_band.rect;

        return Ok(false);
    }

    let (s_min, s_max) = estimate_buffer_size(decompositions.last().unwrap());
    // Reserve SIMD padding so `SimdBuffer::new` takes ownership without reallocating.
    if output.coefficients.capacity() < s_max + SIMD_WIDTH {
        output
            .coefficients
            .reserve_exact(s_max + SIMD_WIDTH - output.coefficients.len());
    }
    let _ = s_min;

    if decompositions.len() > 1 {
        // The scratch buffer never holds more than the second-to-last decomposition.
        let (s_min, s_max) = estimate_buffer_size(&decompositions[decompositions.len() - 2]);

        if scratch_buf.len() < s_min {
            scratch_buf.reserve_exact(s_max - scratch_buf.len());
        }
    }

    // Start with the buffer that makes the last decomposition land in `coefficients`.
    let mut use_scratch = decompositions.len().is_multiple_of(2);
    let last_idx = decompositions.len() - 1;

    let (mut temp_output, mut offset_applied) = filter_2d(
        IDWTInput::from_sub_band(ll_sub_band, sub_band_coefficients),
        if use_scratch {
            scratch_buf
        } else {
            &mut output.coefficients
        },
        &decompositions[0],
        transform,
        storage,
        sub_band_coefficients,
        if last_idx == 0 { final_offset } else { 0.0 },
        cancel,
    )?;

    for (step, decomposition) in decompositions.iter().enumerate().skip(1) {
        use_scratch = !use_scratch;
        let step_offset = if step == last_idx { final_offset } else { 0.0 };

        let (out_meta, applied) = if use_scratch {
            filter_2d(
                IDWTInput::from_output(&output.coefficients),
                scratch_buf,
                decomposition,
                transform,
                storage,
                sub_band_coefficients,
                step_offset,
                cancel,
            )?
        } else {
            filter_2d(
                IDWTInput::from_output(scratch_buf),
                &mut output.coefficients,
                decomposition,
                transform,
                storage,
                sub_band_coefficients,
                step_offset,
                cancel,
            )?
        };
        temp_output = out_meta;
        offset_applied = applied;
    }

    output.rect = temp_output.rect;

    Ok(offset_applied)
}

struct IDWTInput<'a> {
    coefficients: &'a [f32],
}

impl<'a> IDWTInput<'a> {
    fn from_sub_band(sub_band: &'a SubBand, sub_band_coefficients: &'a [f32]) -> Self {
        IDWTInput {
            coefficients: &sub_band_coefficients[sub_band.coefficients.clone()],
        }
    }

    fn from_output(coefficients: &'a [f32]) -> Self {
        IDWTInput { coefficients }
    }
}

fn filter_2d(
    input: IDWTInput<'_>,
    coefficients: &mut Vec<f32>,
    decomposition: &Decomposition,
    transform: WaveletTransform,
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<(IDWTTempOutput, bool)> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        let width = decomposition.rect.width() as usize;
        let height = decomposition.rect.height() as usize;
        if width * height >= 262_144 && height >= 256 {
            assert!(coefficients.capacity() >= width * height);
            cancel.resize(coefficients, width * height)?;
            filter_fused_2d_parallel(
                input,
                coefficients,
                decomposition,
                transform,
                storage,
                sub_band_coefficients,
                final_offset,
                cancel,
            )?;
            return Ok((
                IDWTTempOutput {
                    rect: decomposition.rect,
                },
                final_offset != 0.0,
            ));
        }
    }

    let applied = dispatch!(Level::new(), simd => {
        filter_2d_inner(simd, input, coefficients, decomposition, transform, storage, sub_band_coefficients, final_offset, cancel)
    })?;

    Ok((
        IDWTTempOutput {
            rect: decomposition.rect,
        },
        applied,
    ))
}

#[inline(always)]
fn filter_2d_inner<S: Simd>(
    simd: S,
    input: IDWTInput<'_>,
    coefficients: &mut Vec<f32>,
    decomposition: &Decomposition,
    transform: WaveletTransform,
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<bool> {
    let width = decomposition.rect.width() as usize;
    let height = decomposition.rect.height() as usize;

    assert!(coefficients.capacity() >= width * height);

    // No clearing needed: interleaving overwrites every sample.
    cancel.resize(coefficients, width * height)?;

    if width == 0 || height == 0 {
        return Ok(false);
    }

    if height == 1 {
        interleave_and_filter_horizontal(
            simd,
            input,
            coefficients,
            decomposition,
            transform,
            storage,
            sub_band_coefficients,
            cancel,
        )?;
        filter_vertical(simd, coefficients, decomposition.rect, transform, cancel)?;
        return Ok(false);
    }

    filter_fused_2d(
        simd,
        input,
        coefficients,
        decomposition,
        transform,
        storage,
        sub_band_coefficients,
        final_offset,
        cancel,
    )?;
    Ok(final_offset != 0.0)
}

#[inline(always)]
fn interleave_and_filter_horizontal<S: Simd>(
    simd: S,
    input: IDWTInput<'_>,
    coefficients: &mut [f32],
    decomposition: &Decomposition,
    transform: WaveletTransform,
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    cancel: Cancel<'_>,
) -> Result<()> {
    let IntRect {
        x0: u0,
        x1: u1,
        y0: v0,
        ..
    } = decomposition.rect;
    let width = decomposition.rect.width() as usize;

    let ll = input.coefficients;
    let [hl, lh, hh] = decomposition
        .sub_bands
        .map(|idx| &sub_band_coefficients[storage.sub_bands[idx].coefficients.clone()]);

    let num_low = (u1.div_ceil(2) - u0.div_ceil(2)) as usize;
    let num_high = (u1 / 2 - u0 / 2) as usize;
    let mut filter = HorizontalFilter::new(transform, u0.is_multiple_of(2), num_low, num_high);

    let (first_low_row, first_high_row) = if v0.is_multiple_of(2) { (0, 1) } else { (1, 0) };
    filter.filter_rows(
        simd,
        ll,
        hl,
        coefficients
            .chunks_exact_mut(width)
            .skip(first_low_row)
            .step_by(2),
        cancel,
    )?;
    filter.filter_rows(
        simd,
        lh,
        hh,
        coefficients
            .chunks_exact_mut(width)
            .skip(first_high_row)
            .step_by(2),
        cancel,
    )
}

struct HorizontalFilter {
    transform: WaveletTransform,
    low_first: bool,
    num_low: usize,
    num_high: usize,
    low: Vec<f32>,
    high: Vec<f32>,
}

impl HorizontalFilter {
    fn new(transform: WaveletTransform, low_first: bool, num_low: usize, num_high: usize) -> Self {
        Self {
            transform,
            low_first,
            num_low,
            num_high,
            low: vec![0.0; num_low + 2],
            high: vec![0.0; num_high + 2],
        }
    }

    #[inline(always)]
    fn filter_single_row<S: Simd>(
        &mut self,
        simd: S,
        low_row: &[f32],
        high_row: &[f32],
        out_row: &mut [f32],
        extra_scale: Option<f32>,
    ) -> Result<()> {
        match (self.transform, extra_scale) {
            (WaveletTransform::Irreversible97, Some(row_scale))
                if self.num_low + self.num_high > 1 =>
            {
                const KAPPA: f32 = 1.230_174_1;
                const INV_KAPPA: f32 = 1.0 / KAPPA;
                copy_scaled(
                    simd,
                    &mut self.low[1..=self.num_low],
                    low_row,
                    KAPPA * row_scale,
                );
                copy_scaled(
                    simd,
                    &mut self.high[1..=self.num_high],
                    high_row,
                    INV_KAPPA * row_scale,
                );
                filter_97i_lift_only(simd, self)?;
            }
            _ => {
                self.low[1..=self.num_low].copy_from_slice(low_row);
                self.high[1..=self.num_high].copy_from_slice(high_row);
                filter_1d(simd, self.transform, self)?;
                if let Some(row_scale) = extra_scale {
                    self.scale_low(simd, row_scale)?;
                    self.scale_high(simd, row_scale)?;
                }
            }
        }

        let low = &self.low[1..=self.num_low];
        let high = &self.high[1..=self.num_high];

        if self.low_first {
            interleave_row(simd, low, high, out_row);
        } else {
            interleave_row(simd, high, low, out_row);
        }

        Ok(())
    }

    #[inline(always)]
    fn filter_rows<'a, S: Simd>(
        &mut self,
        simd: S,
        low_band: &[f32],
        high_band: &[f32],
        rows: impl Iterator<Item = &'a mut [f32]>,
        cancel: Cancel<'_>,
    ) -> Result<()> {
        for (v, row) in rows.enumerate() {
            cancel.check()?;

            self.low[1..=self.num_low]
                .copy_from_slice(&low_band[v * self.num_low..][..self.num_low]);
            self.high[1..=self.num_high]
                .copy_from_slice(&high_band[v * self.num_high..][..self.num_high]);

            filter_1d(simd, self.transform, self)?;

            let low = &self.low[1..=self.num_low];
            let high = &self.high[1..=self.num_high];

            if self.low_first {
                interleave_row(simd, low, high, row);
            } else {
                interleave_row(simd, high, low, row);
            }
        }

        Ok(())
    }
}

impl<S: Simd> Lifting<S> for HorizontalFilter {
    #[inline(always)]
    fn num_samples(&self) -> usize {
        self.num_low + self.num_high
    }

    #[inline(always)]
    fn scale_low(&mut self, simd: S, factor: f32) -> Result<()> {
        scale(simd, &mut self.low[1..=self.num_low], factor);

        Ok(())
    }

    #[inline(always)]
    fn scale_high(&mut self, simd: S, factor: f32) -> Result<()> {
        scale(simd, &mut self.high[1..=self.num_high], factor);

        Ok(())
    }

    #[inline(always)]
    fn lift_low(
        &mut self,
        simd: S,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) -> Result<()> {
        let offset = usize::from(self.low_first);
        lift_band(
            simd,
            &mut self.low,
            &mut self.high,
            offset,
            f_simd,
            f_scalar,
        );

        Ok(())
    }

    #[inline(always)]
    fn lift_high(
        &mut self,
        simd: S,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) -> Result<()> {
        let offset = usize::from(!self.low_first);
        lift_band(
            simd,
            &mut self.high,
            &mut self.low,
            offset,
            f_simd,
            f_scalar,
        );

        Ok(())
    }
}

// Both bands have one sample of padding on each side.
#[inline(always)]
fn lift_band<S: Simd>(
    simd: S,
    target: &mut [f32],
    source: &mut [f32],
    offset: usize,
    f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
    f_scalar: impl Fn(f32, f32, f32) -> f32,
) {
    let last = source.len() - 1;
    source[0] = source[1];
    source[last] = source[last - 1];

    let len = target.len() - 2;
    let target = &mut target[1..][..len];
    let left = &source[1 - offset..][..len];
    let right = &source[2 - offset..][..len];

    lift_samples(simd, target, left, right, f_simd, f_scalar);
}

#[inline(always)]
fn interleave_row<S: Simd>(simd: S, first: &[f32], second: &[f32], output: &mut [f32]) {
    let num_pairs = first.len().min(second.len());
    let (first_chunks, first_rest) = first[..num_pairs].as_chunks::<SIMD_WIDTH>();
    let (second_chunks, second_rest) = second[..num_pairs].as_chunks::<SIMD_WIDTH>();
    let (output_chunks, output_rest) =
        output[..num_pairs * 2].as_chunks_mut::<{ 2 * SIMD_WIDTH }>();

    for ((f, s), out) in first_chunks.iter().zip(second_chunks).zip(output_chunks) {
        let f = f32x8::from_slice(simd, f);
        let s = f32x8::from_slice(simd, s);
        let (low, high) = out.split_at_mut(SIMD_WIDTH);
        f.zip_low(s).store(low);
        f.zip_high(s).store(high);
    }

    let (output_pairs, _) = output_rest.as_chunks_mut::<2>();
    for ((f, s), out) in first_rest.iter().zip(second_rest).zip(output_pairs) {
        *out = [*f, *s];
    }

    if first.len() > num_pairs {
        output[num_pairs * 2] = first[num_pairs];
    }
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
#[allow(clippy::too_many_arguments)]
fn filter_fused_2d_parallel(
    input: IDWTInput<'_>,
    coefficients: &mut [f32],
    decomposition: &Decomposition,
    transform: WaveletTransform,
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<()> {
    use rayon::prelude::*;

    let IntRect {
        x0: u0,
        x1: u1,
        y0: v0,
        ..
    } = decomposition.rect;
    let width = decomposition.rect.width() as usize;
    let height = decomposition.rect.height() as usize;
    let low_first = v0.is_multiple_of(2);
    let h_low_first = u0.is_multiple_of(2);

    let ll = input.coefficients;
    let [hl, lh, hh] = decomposition
        .sub_bands
        .map(|idx| &sub_band_coefficients[storage.sub_bands[idx].coefficients.clone()]);

    let num_low = (u1.div_ceil(2) - u0.div_ceil(2)) as usize;
    let num_high = (u1 / 2 - u0 / 2) as usize;
    let halo = match transform {
        WaveletTransform::Reversible53 => 3_usize,
        WaveletTransform::Irreversible97 => 5_usize,
    };
    const BAND_ROWS: usize = 128;

    coefficients
        .par_chunks_mut(BAND_ROWS * width)
        .enumerate()
        .try_for_each_init(
            || {
                (
                    HorizontalFilter::new(transform, h_low_first, num_low, num_high),
                    Vec::<f32>::new(),
                )
            },
            |(hfilter, band_buf), (band_idx, out_band)| {
                let y0 = band_idx * BAND_ROWS;
                let out_rows = out_band.len() / width;
                let y1 = y0 + out_rows;
                let r_start = y0.saturating_sub(halo);
                let r_end = (y1 + halo).min(height);
                let band_h = r_end - r_start;
                let band_low_first = r_start.is_multiple_of(2) == low_first;
                let (low_v0, high_v0) = if low_first {
                    (r_start.div_ceil(2), r_start / 2)
                } else {
                    (r_start / 2, r_start.div_ceil(2))
                };

                let needed = band_h * width;
                if band_buf.len() < needed {
                    band_buf.resize(needed, 0.0);
                }
                let buf = &mut band_buf[..needed];

                dispatch!(Level::new(), simd => {
                    filter_fused_2d_core(
                        simd,
                        hfilter,
                        buf,
                        width,
                        band_h,
                        band_low_first,
                        num_low,
                        num_high,
                        &ll[low_v0 * num_low..],
                        &hl[low_v0 * num_high..],
                        &lh[high_v0 * num_low..],
                        &hh[high_v0 * num_high..],
                        transform,
                        final_offset,
                        cancel,
                    )
                })?;

                let copy_start = (y0 - r_start) * width;
                out_band.copy_from_slice(&buf[copy_start..copy_start + out_rows * width]);
                Ok(())
            },
        )
}

#[inline(always)]
fn filter_fused_2d<S: Simd>(
    simd: S,
    input: IDWTInput<'_>,
    coefficients: &mut [f32],
    decomposition: &Decomposition,
    transform: WaveletTransform,
    storage: &DecompositionStorage<'_>,
    sub_band_coefficients: &[f32],
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<()> {
    let IntRect {
        x0: u0,
        x1: u1,
        y0: v0,
        ..
    } = decomposition.rect;
    let width = decomposition.rect.width() as usize;
    let height = decomposition.rect.height() as usize;
    let low_first = v0.is_multiple_of(2);

    let ll = input.coefficients;
    let [hl, lh, hh] = decomposition
        .sub_bands
        .map(|idx| &sub_band_coefficients[storage.sub_bands[idx].coefficients.clone()]);

    let num_low = (u1.div_ceil(2) - u0.div_ceil(2)) as usize;
    let num_high = (u1 / 2 - u0 / 2) as usize;
    let mut hfilter = HorizontalFilter::new(transform, u0.is_multiple_of(2), num_low, num_high);

    filter_fused_2d_core(
        simd,
        &mut hfilter,
        coefficients,
        width,
        height,
        low_first,
        num_low,
        num_high,
        ll,
        hl,
        lh,
        hh,
        transform,
        final_offset,
        cancel,
    )
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn filter_fused_2d_core<S: Simd>(
    simd: S,
    hfilter: &mut HorizontalFilter,
    coefficients: &mut [f32],
    width: usize,
    height: usize,
    low_first: bool,
    num_low: usize,
    num_high: usize,
    ll: &[f32],
    hl: &[f32],
    lh: &[f32],
    hh: &[f32],
    transform: WaveletTransform,
    final_offset: f32,
    cancel: Cancel<'_>,
) -> Result<()> {
    #[inline(always)]
    fn is_low_row(r: usize, low_first: bool) -> bool {
        r.is_multiple_of(2) == low_first
    }

    #[inline(always)]
    fn lift_single_row<S: Simd>(
        simd: S,
        coefficients: &mut [f32],
        width: usize,
        height: usize,
        row: usize,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) {
        let above = if row == 0 { 1 } else { row - 1 };
        let below = if row == height - 1 {
            height - 2
        } else {
            row + 1
        };

        let (rows_before, rest) = coefficients.split_at_mut(row * width);
        let (current, rows_after) = rest.split_at_mut(width);
        let neighbor = |r: usize| {
            if r < row {
                &rows_before[r * width..][..width]
            } else {
                &rows_after[(r - row - 1) * width..][..width]
            }
        };

        lift_samples(
            simd,
            current,
            neighbor(above),
            neighbor(below),
            &f_simd,
            &f_scalar,
        );
    }

    let mut low_v = 0_usize;
    let mut high_v = 0_usize;
    let has_offset = final_offset != 0.0;
    let off_v = f32x8::splat(simd, final_offset);

    match transform {
        WaveletTransform::Reversible53 => {
            for t in 0..height + 1 {
                cancel.check()?;

                if t < height {
                    let row = &mut coefficients[t * width..(t + 1) * width];
                    if is_low_row(t, low_first) {
                        hfilter.filter_single_row(
                            simd,
                            &ll[low_v * num_low..][..num_low],
                            &hl[low_v * num_high..][..num_high],
                            row,
                            None,
                        )?;
                        low_v += 1;
                    } else {
                        hfilter.filter_single_row(
                            simd,
                            &lh[high_v * num_low..][..num_low],
                            &hh[high_v * num_high..][..num_high],
                            row,
                            None,
                        )?;
                        high_v += 1;
                    }
                }

                if t >= 1 {
                    let r0 = t - 1;
                    if is_low_row(r0, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r0,
                            #[inline(always)]
                            |s, left, right| s - ((left + right + 2.0) * 0.25).floor(),
                            #[inline(always)]
                            |s, left, right| {
                                s - math::floor_f32(math::mul_add(left + right, 0.25, 0.5))
                            },
                        );
                    }
                }

                if t >= 2 {
                    let r1 = t - 2;
                    if !is_low_row(r1, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r1,
                            #[inline(always)]
                            |s, left, right| s + ((left + right) * 0.5).floor() + off_v,
                            #[inline(always)]
                            |s, left, right| {
                                s + math::floor_f32((left + right) * 0.5) + final_offset
                            },
                        );
                    }
                }

                if has_offset && t >= 3 {
                    let r2 = t - 3;
                    if is_low_row(r2, low_first) {
                        add_offset(
                            simd,
                            &mut coefficients[r2 * width..(r2 + 1) * width],
                            final_offset,
                        );
                    }
                }
            }
            // Finalize last high row if `height - 1` is high (not reached at `t = height`).
            if !is_low_row(height - 1, low_first) {
                lift_single_row(
                    simd,
                    coefficients,
                    width,
                    height,
                    height - 1,
                    #[inline(always)]
                    |s, left, right| s + ((left + right) * 0.5).floor() + off_v,
                    #[inline(always)]
                    |s, left, right| s + math::floor_f32((left + right) * 0.5) + final_offset,
                );
            }
            if has_offset {
                for r in height.saturating_sub(2)..height {
                    if is_low_row(r, low_first) {
                        add_offset(
                            simd,
                            &mut coefficients[r * width..(r + 1) * width],
                            final_offset,
                        );
                    }
                }
            }
        }
        WaveletTransform::Irreversible97 => {
            const NEG_ALPHA: f32 = 1.586_134_3;
            const NEG_BETA: f32 = 0.052_980_117;
            const NEG_GAMMA: f32 = -0.882_911_1;
            const NEG_DELTA: f32 = -0.443_506_87;
            const KAPPA: f32 = 1.230_174_1;
            const INV_KAPPA: f32 = 1.0 / KAPPA;

            let neg_alpha = f32x8::splat(simd, NEG_ALPHA);
            let neg_beta = f32x8::splat(simd, NEG_BETA);
            let neg_gamma = f32x8::splat(simd, NEG_GAMMA);
            let neg_delta = f32x8::splat(simd, NEG_DELTA);

            for t in 0..height + 4 {
                cancel.check()?;

                if t < height {
                    let row = &mut coefficients[t * width..(t + 1) * width];
                    if is_low_row(t, low_first) {
                        hfilter.filter_single_row(
                            simd,
                            &ll[low_v * num_low..][..num_low],
                            &hl[low_v * num_high..][..num_high],
                            row,
                            Some(KAPPA),
                        )?;
                        low_v += 1;
                    } else {
                        hfilter.filter_single_row(
                            simd,
                            &lh[high_v * num_low..][..num_low],
                            &hh[high_v * num_high..][..num_high],
                            row,
                            Some(INV_KAPPA),
                        )?;
                        high_v += 1;
                    }
                }

                if t >= 1 && t - 1 < height {
                    let r1 = t - 1;
                    if is_low_row(r1, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r1,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_delta, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_DELTA, s),
                        );
                    }
                }

                if t >= 2 && t - 2 < height {
                    let r2 = t - 2;
                    if !is_low_row(r2, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r2,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_gamma, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_GAMMA, s),
                        );
                    }
                }

                if t >= 3 && t - 3 < height {
                    let r3 = t - 3;
                    if is_low_row(r3, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r3,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_beta, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_BETA, s),
                        );
                    }
                }

                if t >= 4 {
                    let r4 = t - 4;
                    if !is_low_row(r4, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r4,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_alpha, s) + off_v,
                            #[inline(always)]
                            |s, left, right| {
                                math::mul_add(left + right, NEG_ALPHA, s) + final_offset
                            },
                        );
                    }
                }

                if has_offset && t >= 5 {
                    let r5 = t - 5;
                    if is_low_row(r5, low_first) {
                        add_offset(
                            simd,
                            &mut coefficients[r5 * width..(r5 + 1) * width],
                            final_offset,
                        );
                    }
                }
            }

            if has_offset && is_low_row(height - 1, low_first) {
                add_offset(
                    simd,
                    &mut coefficients[(height - 1) * width..height * width],
                    final_offset,
                );
            }
        }
    }

    Ok(())
}

#[inline(always)]
fn filter_vertical<S: Simd>(
    simd: S,
    coefficients: &mut [f32],
    rect: IntRect,
    transform: WaveletTransform,
    cancel: Cancel<'_>,
) -> Result<()> {
    let width = rect.width() as usize;
    let height = rect.height() as usize;
    let low_first = rect.y0.is_multiple_of(2);

    if height == 1 {
        if !low_first {
            scale(simd, &mut coefficients[..width], 0.5);
        }
        return Ok(());
    }

    #[inline(always)]
    fn is_low_row(r: usize, low_first: bool) -> bool {
        r.is_multiple_of(2) == low_first
    }

    #[inline(always)]
    fn lift_single_row<S: Simd>(
        simd: S,
        coefficients: &mut [f32],
        width: usize,
        height: usize,
        row: usize,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) {
        let above = if row == 0 { 1 } else { row - 1 };
        let below = if row == height - 1 {
            height - 2
        } else {
            row + 1
        };

        let (rows_before, rest) = coefficients.split_at_mut(row * width);
        let (current, rows_after) = rest.split_at_mut(width);
        let neighbor = |r: usize| {
            if r < row {
                &rows_before[r * width..][..width]
            } else {
                &rows_after[(r - row - 1) * width..][..width]
            }
        };

        lift_samples(
            simd,
            current,
            neighbor(above),
            neighbor(below),
            &f_simd,
            &f_scalar,
        );
    }

    // Row-pipelined wavefront keeps the active lifting window inside L1 cache instead of
    // streaming the entire image through DRAM once per lifting step.
    match transform {
        WaveletTransform::Reversible53 => {
            for t in 0..height + 1 {
                cancel.check()?;

                if t < height && is_low_row(t, low_first) {
                    lift_single_row(
                        simd,
                        coefficients,
                        width,
                        height,
                        t,
                        #[inline(always)]
                        |s, left, right| s - ((left + right + 2.0) * 0.25).floor(),
                        #[inline(always)]
                        |s, left, right| {
                            s - math::floor_f32(math::mul_add(left + right, 0.25, 0.5))
                        },
                    );
                }

                if t >= 1 {
                    let r1 = t - 1;
                    if !is_low_row(r1, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r1,
                            #[inline(always)]
                            |s, left, right| s + ((left + right) * 0.5).floor(),
                            #[inline(always)]
                            |s, left, right| s + math::floor_f32((left + right) * 0.5),
                        );
                    }
                }
            }
        }
        WaveletTransform::Irreversible97 => {
            const NEG_ALPHA: f32 = 1.586_134_3;
            const NEG_BETA: f32 = 0.052_980_117;
            const NEG_GAMMA: f32 = -0.882_911_1;
            const NEG_DELTA: f32 = -0.443_506_87;
            const KAPPA: f32 = 1.230_174_1;
            const INV_KAPPA: f32 = 1.0 / KAPPA;

            let neg_alpha = f32x8::splat(simd, NEG_ALPHA);
            let neg_beta = f32x8::splat(simd, NEG_BETA);
            let neg_gamma = f32x8::splat(simd, NEG_GAMMA);
            let neg_delta = f32x8::splat(simd, NEG_DELTA);

            for t in 0..height + 4 {
                cancel.check()?;

                if t < height {
                    let factor = if is_low_row(t, low_first) {
                        KAPPA
                    } else {
                        INV_KAPPA
                    };
                    scale(simd, &mut coefficients[t * width..(t + 1) * width], factor);
                }

                if t >= 1 && t - 1 < height {
                    let r1 = t - 1;
                    if is_low_row(r1, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r1,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_delta, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_DELTA, s),
                        );
                    }
                }

                if t >= 2 && t - 2 < height {
                    let r2 = t - 2;
                    if !is_low_row(r2, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r2,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_gamma, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_GAMMA, s),
                        );
                    }
                }

                if t >= 3 && t - 3 < height {
                    let r3 = t - 3;
                    if is_low_row(r3, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r3,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_beta, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_BETA, s),
                        );
                    }
                }

                if t >= 4 {
                    let r4 = t - 4;
                    if !is_low_row(r4, low_first) {
                        lift_single_row(
                            simd,
                            coefficients,
                            width,
                            height,
                            r4,
                            #[inline(always)]
                            |s, left, right| (left + right).mul_add(neg_alpha, s),
                            #[inline(always)]
                            |s, left, right| math::mul_add(left + right, NEG_ALPHA, s),
                        );
                    }
                }
            }
        }
    }

    Ok(())
}

trait Lifting<S: Simd> {
    fn num_samples(&self) -> usize;

    fn scale_low(&mut self, simd: S, factor: f32) -> Result<()>;

    fn scale_high(&mut self, simd: S, factor: f32) -> Result<()>;

    fn lift_low(
        &mut self,
        simd: S,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) -> Result<()>;

    fn lift_high(
        &mut self,
        simd: S,
        f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
        f_scalar: impl Fn(f32, f32, f32) -> f32,
    ) -> Result<()>;
}

#[inline(always)]
fn filter_1d<S: Simd>(
    simd: S,
    transform: WaveletTransform,
    signal: &mut impl Lifting<S>,
) -> Result<()> {
    if signal.num_samples() == 1 {
        return signal.scale_high(simd, 0.5);
    }

    match transform {
        WaveletTransform::Reversible53 => filter_53r(simd, signal),
        WaveletTransform::Irreversible97 => filter_97i(simd, signal),
    }
}

#[inline(always)]
fn filter_53r<S: Simd>(simd: S, signal: &mut impl Lifting<S>) -> Result<()> {
    signal.lift_low(
        simd,
        #[inline(always)]
        |s, left, right| s - ((left + right + 2.0) * 0.25).floor(),
        #[inline(always)]
        |s, left, right| s - math::floor_f32(math::mul_add(left + right, 0.25, 0.5)),
    )?;

    signal.lift_high(
        simd,
        #[inline(always)]
        |s, left, right| s + ((left + right) * 0.5).floor(),
        #[inline(always)]
        |s, left, right| s + math::floor_f32((left + right) * 0.5),
    )?;

    Ok(())
}

#[inline(always)]
fn filter_97i_lift_only<S: Simd>(simd: S, signal: &mut impl Lifting<S>) -> Result<()> {
    const NEG_ALPHA: f32 = 1.586_134_3;
    const NEG_BETA: f32 = 0.052_980_117;
    const NEG_GAMMA: f32 = -0.882_911_1;
    const NEG_DELTA: f32 = -0.443_506_87;

    let neg_alpha = f32x8::splat(simd, NEG_ALPHA);
    let neg_beta = f32x8::splat(simd, NEG_BETA);
    let neg_gamma = f32x8::splat(simd, NEG_GAMMA);
    let neg_delta = f32x8::splat(simd, NEG_DELTA);

    signal.lift_low(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_delta, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_DELTA, s),
    )?;

    signal.lift_high(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_gamma, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_GAMMA, s),
    )?;

    signal.lift_low(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_beta, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_BETA, s),
    )?;

    signal.lift_high(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_alpha, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_ALPHA, s),
    )?;

    Ok(())
}

#[inline(always)]
fn copy_scaled<S: Simd>(simd: S, dst: &mut [f32], src: &[f32], factor: f32) {
    if (factor - 1.0).abs() <= 1e-6 {
        dst.copy_from_slice(src);
        return;
    }
    let factor_simd = f32x8::splat(simd, factor);
    let (dst_chunks, dst_rest) = dst.as_chunks_mut::<SIMD_WIDTH>();
    let (src_chunks, src_rest) = src.as_chunks::<SIMD_WIDTH>();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        (f32x8::from_slice(simd, s) * factor_simd).store(d);
    }
    for (d, &s) in dst_rest.iter_mut().zip(src_rest) {
        *d = s * factor;
    }
}

#[inline(always)]
fn add_offset<S: Simd>(simd: S, samples: &mut [f32], offset: f32) {
    let offset_simd = f32x8::splat(simd, offset);
    let (chunks, rest) = samples.as_chunks_mut::<SIMD_WIDTH>();
    for chunk in chunks {
        (f32x8::from_slice(simd, chunk) + offset_simd).store(chunk);
    }
    for sample in rest {
        *sample += offset;
    }
}

#[inline(always)]
fn filter_97i<S: Simd>(simd: S, signal: &mut impl Lifting<S>) -> Result<()> {
    const NEG_ALPHA: f32 = 1.586_134_3;
    const NEG_BETA: f32 = 0.052_980_117;
    const NEG_GAMMA: f32 = -0.882_911_1;
    const NEG_DELTA: f32 = -0.443_506_87;
    const KAPPA: f32 = 1.230_174_1;
    const INV_KAPPA: f32 = 1.0 / KAPPA;

    let neg_alpha = f32x8::splat(simd, NEG_ALPHA);
    let neg_beta = f32x8::splat(simd, NEG_BETA);
    let neg_gamma = f32x8::splat(simd, NEG_GAMMA);
    let neg_delta = f32x8::splat(simd, NEG_DELTA);

    signal.scale_low(simd, KAPPA)?;
    signal.scale_high(simd, INV_KAPPA)?;

    signal.lift_low(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_delta, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_DELTA, s),
    )?;

    signal.lift_high(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_gamma, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_GAMMA, s),
    )?;

    signal.lift_low(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_beta, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_BETA, s),
    )?;

    signal.lift_high(
        simd,
        #[inline(always)]
        |s, left, right| (left + right).mul_add(neg_alpha, s),
        #[inline(always)]
        |s, left, right| math::mul_add(left + right, NEG_ALPHA, s),
    )?;

    Ok(())
}

#[inline(always)]
fn lift_samples<S: Simd>(
    simd: S,
    target: &mut [f32],
    left: &[f32],
    right: &[f32],
    f_simd: impl Fn(f32x8<S>, f32x8<S>, f32x8<S>) -> f32x8<S>,
    f_scalar: impl Fn(f32, f32, f32) -> f32,
) {
    let (target_chunks, target_rest) = target.as_chunks_mut::<SIMD_WIDTH>();
    let (left_chunks, left_rest) = left.as_chunks::<SIMD_WIDTH>();
    let (right_chunks, right_rest) = right.as_chunks::<SIMD_WIDTH>();

    for ((t, l), r) in target_chunks.iter_mut().zip(left_chunks).zip(right_chunks) {
        let s = f32x8::from_slice(simd, t);
        let l = f32x8::from_slice(simd, l);
        let r = f32x8::from_slice(simd, r);
        f_simd(s, l, r).store(t);
    }

    for ((t, l), r) in target_rest.iter_mut().zip(left_rest).zip(right_rest) {
        *t = f_scalar(*t, *l, *r);
    }
}

#[inline(always)]
fn scale<S: Simd>(simd: S, samples: &mut [f32], factor: f32) {
    let factor_simd = f32x8::splat(simd, factor);
    let (chunks, rest) = samples.as_chunks_mut::<SIMD_WIDTH>();

    for chunk in chunks {
        (f32x8::from_slice(simd, chunk) * factor_simd).store(chunk);
    }

    for sample in rest {
        *sample *= factor;
    }
}
