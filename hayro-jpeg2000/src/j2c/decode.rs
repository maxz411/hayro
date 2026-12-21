use alloc::boxed::Box;
use alloc::vec::Vec;

use super::bitplane::{BitPlaneDecodeBuffers, BitPlaneDecodeContext};
use super::build::{CodeBlock, Decomposition, Layer, Precinct, Segment, SubBand, SubBandType};
use super::codestream::{ComponentInfo, Header, QuantizationStyle, WaveletTransform};
use super::idwt::IDWTOutput;
use super::progression::{ProgressionData, progression_iterator};
use super::tag_tree::TagNode;
use super::tile::{ComponentTile, ResolutionTile, Tile};
use super::{ComponentData, bitplane, build, idwt, mct, segment, tile};
use crate::cancel::Cancel;
use crate::error::{DecodingError, Result, TileError, ValidationError, bail};
use crate::j2c::segment::MAX_BITPLANE_COUNT;
use crate::math::SimdBuffer;
use crate::reader::BitReader;
use core::ops::Range;

pub(crate) fn decode<'a>(
    data: &'a [u8],
    header: &'a Header,
    ctx: &mut DecoderContext<'a>,
    cancel: Cancel<'_>,
) -> Result<()> {
    let mut reader = BitReader::new(data);
    let tiles = tile::parse(&mut reader, header)?;

    if tiles.is_empty() {
        bail!(TileError::Invalid);
    }

    let single_tile = tiles.len() == 1;
    ctx.reset(header, &tiles[0], single_tile, cancel)?;

    let mut sign_shift_applied = alloc::vec![false; header.component_infos.len()];

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    let parallel_tile_batch_size = {
        // Bound reconstructed tile planes held in flight to at most 32 MiB and at
        // most the rayon thread count so multi-tile parallel decode does not hold
        // every tile's output alongside `ctx.channel_data`.
        const MAX_TILE_BATCH_BYTES: usize = 32 * 1024 * 1024;
        let image_samples = header
            .size_data
            .image_width()
            .saturating_mul(header.size_data.image_height()) as usize;
        if tiles.len() >= 2 && image_samples >= 131_072 {
            let max_tile_samples = tiles
                .iter()
                .map(|t| {
                    (t.rect.x1.saturating_sub(t.rect.x0) as usize)
                        .saturating_mul(t.rect.y1.saturating_sub(t.rect.y0) as usize)
                })
                .max()
                .unwrap_or(0);
            let tile_plane_bytes = max_tile_samples
                .saturating_mul(header.component_infos.len())
                .saturating_mul(size_of::<f32>());
            (MAX_TILE_BATCH_BYTES / tile_plane_bytes.max(1))
                .min(rayon::current_num_threads().max(1))
        } else {
            0
        }
    };

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if parallel_tile_batch_size >= 2 {
        use rayon::prelude::*;

        let sample_count =
            header.size_data.image_width() as usize * header.size_data.image_height() as usize;

        for tile_batch in tiles.chunks(parallel_tile_batch_size) {
            let decoded_tiles = tile_batch
                .par_iter()
                .map_init(
                    || {
                        (
                            DecompositionStorage::default(),
                            TileDecodeContext::default(),
                        )
                    },
                    |(storage, tile_ctx), tile| {
                        cancel.check()?;
                        let progression_iterator = progression_iterator(tile, header)?;
                        decode_tile_detached(
                            tile,
                            header,
                            progression_iterator,
                            tile_ctx,
                            storage,
                            cancel,
                        )
                    },
                )
                .collect::<Result<Vec<_>>>()?;

            for (tile, mut tile_outputs) in tile_batch.iter().zip(decoded_tiles) {
                for (idx, component_info) in header.component_infos.iter().enumerate() {
                    store_output(
                        tile,
                        header,
                        &mut tile_outputs[idx],
                        &mut ctx.channel_data[idx],
                        component_info,
                        false,
                        sample_count,
                        cancel,
                    )?;
                }
            }
        }
    } else {
        for tile in &tiles {
            cancel.check()?;

            let progression_iterator = progression_iterator(tile, header)?;

            decode_tile(
                tile,
                header,
                progression_iterator,
                &mut ctx.tile_decode_context,
                &mut ctx.channel_data,
                &mut ctx.storage,
                single_tile,
                &mut sign_shift_applied,
                cancel,
            )?;
        }
    }

    #[cfg(not(all(feature = "parallel", not(target_arch = "wasm32"))))]
    for tile in &tiles {
        cancel.check()?;

        let progression_iterator = progression_iterator(tile, header)?;

        decode_tile(
            tile,
            header,
            progression_iterator,
            &mut ctx.tile_decode_context,
            &mut ctx.channel_data,
            &mut ctx.storage,
            single_tile,
            &mut sign_shift_applied,
            cancel,
        )?;
    }

    // Assumes either all tiles or none use MCT.
    if tiles[0].mct {
        mct::apply_inverse(
            &mut ctx.channel_data,
            &tiles[0].component_infos,
            header,
            cancel,
        )?;
        if ctx.channel_data.len() >= 3 {
            for s in sign_shift_applied.iter_mut().take(3) {
                *s = true;
            }
        }
    }

    apply_sign_shift(
        &mut ctx.channel_data,
        &header.component_infos,
        &sign_shift_applied,
        cancel,
    )?;

    Ok(())
}

/// A decoder context for decoding JPEG2000 images.
#[derive(Default)]
pub struct DecoderContext<'a> {
    tile_decode_context: TileDecodeContext,
    pub(crate) channel_data: Vec<ComponentData>,
    storage: DecompositionStorage<'a>,
}

impl DecoderContext<'_> {
    fn reset(
        &mut self,
        header: &Header,
        initial_tile: &Tile<'_>,
        single_tile: bool,
        cancel: Cancel<'_>,
    ) -> Result<()> {
        self.tile_decode_context.reset();
        self.storage.reset();

        self.channel_data.clear();
        let sample_count = (header.size_data.image_width() as usize)
            .checked_mul(header.size_data.image_height() as usize)
            .ok_or(ValidationError::ImageTooLarge)?;
        for info in &initial_tile.component_infos {
            cancel.check()?;

            // Defer allocation for single-tile images so `store()` can move `idwt_output` directly.
            let container = if single_tile {
                SimdBuffer::new(Vec::new())
            } else {
                SimdBuffer::zeros(sample_count)
            };
            self.channel_data.push(ComponentData {
                container,
                bit_depth: info.size_info.precision,
            });
        }

        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_tile<'a, 'b>(
    tile: &'b Tile<'a>,
    header: &Header,
    progression_iterator: Box<dyn Iterator<Item = ProgressionData> + '_>,
    tile_ctx: &mut TileDecodeContext,
    channel_data: &mut [ComponentData],
    storage: &mut DecompositionStorage<'a>,
    single_tile: bool,
    sign_shift_applied: &mut [bool],
    cancel: Cancel<'_>,
) -> Result<()> {
    storage.reset();

    build::build(tile, storage, header.skipped_resolution_levels, cancel)?;
    segment::parse(tile, progression_iterator, header, storage, cancel)?;

    let sample_count =
        header.size_data.image_width() as usize * header.size_data.image_height() as usize;

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if header.component_infos.len() >= 2 && sample_count >= 131_072 {
        use rayon::prelude::*;

        // Parallel component + code-block decoding may transiently hold up to
        // about twice the image's coefficient planes (per-component `coeffs`
        // planes alongside collected code-block outputs before scatter).
        let storage_ref: &DecompositionStorage<'a> = storage;
        return channel_data
            .par_iter_mut()
            .zip(header.component_infos.par_iter())
            .zip(sign_shift_applied.par_iter_mut())
            .enumerate()
            .try_for_each(|(idx, ((ch, component_info), shifted_out))| {
                cancel.check()?;
                let count = storage_ref.tile_decompositions[idx].coefficient_count;
                let mut coeffs = alloc::vec![0.0_f32; count];
                let mut local_ctx = TileDecodeContext::default();
                decode_component_tile_bit_planes_into(
                    idx,
                    tile,
                    &mut local_ctx,
                    storage_ref,
                    &mut coeffs,
                    header,
                    cancel,
                )?;
                let can_fuse_shift = single_tile
                    && !tile.mct
                    && component_info.size_info.horizontal_resolution == 1
                    && component_info.size_info.vertical_resolution == 1
                    && tile.rect.x0 <= header.size_data.image_area_x_offset
                    && tile.rect.y0 <= header.size_data.image_area_y_offset
                    && tile.rect.x1 >= header.size_data.reference_grid_width
                    && tile.rect.y1 >= header.size_data.reference_grid_height;
                let final_offset = if can_fuse_shift {
                    (1_u32 << (component_info.size_info.precision - 1)) as f32
                } else {
                    0.0
                };
                let shifted = idwt::apply(
                    storage_ref,
                    &coeffs,
                    &mut local_ctx,
                    idx,
                    header,
                    tile.component_infos[idx].wavelet_transform(),
                    final_offset,
                    cancel,
                )?;
                store_output(
                    tile,
                    header,
                    &mut local_ctx.idwt_output,
                    ch,
                    component_info,
                    single_tile,
                    sample_count,
                    cancel,
                )?;
                if shifted {
                    *shifted_out = true;
                }
                Ok(())
            });
    }

    for (idx, component_info) in header.component_infos.iter().enumerate() {
        cancel.check()?;

        let count = storage.tile_decompositions[idx].coefficient_count;
        let mut coeffs = core::mem::take(&mut storage.coefficients);
        coeffs[..count].fill(0.0);
        let res = decode_component_tile_bit_planes_into(
            idx,
            tile,
            tile_ctx,
            storage,
            &mut coeffs[..count],
            header,
            cancel,
        );
        if let Err(e) = res {
            storage.coefficients = coeffs;
            return Err(e);
        }
        let can_fuse_shift = single_tile
            && !tile.mct
            && component_info.size_info.horizontal_resolution == 1
            && component_info.size_info.vertical_resolution == 1
            && tile.rect.x0 <= header.size_data.image_area_x_offset
            && tile.rect.y0 <= header.size_data.image_area_y_offset
            && tile.rect.x1 >= header.size_data.reference_grid_width
            && tile.rect.y1 >= header.size_data.reference_grid_height;
        let final_offset = if can_fuse_shift {
            (1_u32 << (component_info.size_info.precision - 1)) as f32
        } else {
            0.0
        };
        let idwt_res = idwt::apply(
            storage,
            &coeffs,
            tile_ctx,
            idx,
            header,
            tile.component_infos[idx].wavelet_transform(),
            final_offset,
            cancel,
        );
        storage.coefficients = coeffs;
        let shifted = idwt_res?;
        // MCT is deferred until all tiles are stored so IDWT buffers can be reused per component.
        store_output(
            tile,
            header,
            &mut tile_ctx.idwt_output,
            &mut channel_data[idx],
            component_info,
            single_tile,
            sample_count,
            cancel,
        )?;
        if shifted {
            sign_shift_applied[idx] = true;
        }
    }

    Ok(())
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn decode_tile_detached<'a>(
    tile: &Tile<'a>,
    header: &Header,
    progression_iterator: Box<dyn Iterator<Item = ProgressionData> + '_>,
    tile_ctx: &mut TileDecodeContext,
    storage: &mut DecompositionStorage<'a>,
    cancel: Cancel<'_>,
) -> Result<Vec<IDWTOutput>> {
    storage.reset();
    build::build(tile, storage, header.skipped_resolution_levels, cancel)?;
    segment::parse(tile, progression_iterator, header, storage, cancel)?;

    let mut outputs = Vec::with_capacity(tile.component_infos.len());
    for (idx, component_info) in tile.component_infos.iter().enumerate() {
        cancel.check()?;
        let count = storage.tile_decompositions[idx].coefficient_count;
        let mut coeffs = core::mem::take(&mut storage.coefficients);
        coeffs[..count].fill(0.0);
        let res = decode_component_tile_bit_planes_into(
            idx,
            tile,
            tile_ctx,
            storage,
            &mut coeffs[..count],
            header,
            cancel,
        );
        if let Err(e) = res {
            storage.coefficients = coeffs;
            return Err(e);
        }
        let idwt_res = idwt::apply(
            storage,
            &coeffs,
            tile_ctx,
            idx,
            header,
            component_info.wavelet_transform(),
            0.0,
            cancel,
        );
        storage.coefficients = coeffs;
        idwt_res?;
        outputs.push(core::mem::take(&mut tile_ctx.idwt_output));
    }

    Ok(outputs)
}

#[derive(Clone)]
pub(crate) struct TileDecompositions {
    pub(crate) first_ll_sub_band: usize,
    pub(crate) decompositions: Range<usize>,
    pub(crate) coefficient_count: usize,
}

impl TileDecompositions {
    pub(crate) fn sub_band_iter(
        &self,
        resolution: u8,
        decompositions: &[Decomposition],
    ) -> SubBandIter {
        let indices = if resolution == 0 {
            [
                self.first_ll_sub_band,
                self.first_ll_sub_band,
                self.first_ll_sub_band,
            ]
        } else {
            decompositions[self.decompositions.clone()][resolution as usize - 1].sub_bands
        };

        SubBandIter {
            next_idx: 0,
            indices,
            resolution,
        }
    }
}

#[derive(Clone)]
pub(crate) struct SubBandIter {
    resolution: u8,
    next_idx: usize,
    indices: [usize; 3],
}

impl Iterator for SubBandIter {
    type Item = usize;

    fn next(&mut self) -> Option<Self::Item> {
        let value = if self.resolution == 0 {
            if self.next_idx > 0 {
                None
            } else {
                Some(self.indices[0])
            }
        } else if self.next_idx >= self.indices.len() {
            None
        } else {
            Some(self.indices[self.next_idx])
        };

        self.next_idx += 1;

        value
    }
}

#[derive(Default)]
pub(crate) struct DecompositionStorage<'a> {
    pub(crate) segments: Vec<Segment<'a>>,
    pub(crate) layers: Vec<Layer>,
    pub(crate) code_blocks: Vec<CodeBlock>,
    pub(crate) precincts: Vec<Precinct>,
    pub(crate) tag_tree_nodes: Vec<TagNode>,
    pub(crate) coefficients: Vec<f32>,
    pub(crate) sub_bands: Vec<SubBand>,
    pub(crate) decompositions: Vec<Decomposition>,
    pub(crate) tile_decompositions: Vec<TileDecompositions>,
}

impl DecompositionStorage<'_> {
    fn reset(&mut self) {
        self.segments.clear();
        self.layers.clear();
        self.code_blocks.clear();
        self.precincts.clear();
        self.sub_bands.clear();
        self.decompositions.clear();
        self.tile_decompositions.clear();
        self.tag_tree_nodes.clear();
    }
}

#[derive(Default)]
pub(crate) struct TileDecodeContext {
    pub(crate) idwt_output: IDWTOutput,
    pub(crate) idwt_scratch_buffer: Vec<f32>,
    pub(crate) bit_plane_decode_context: BitPlaneDecodeContext,
    pub(crate) bit_plane_decode_buffers: BitPlaneDecodeBuffers,
}

impl TileDecodeContext {
    fn reset(&mut self) {}
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct CodeBlockJob {
    sub_band_idx: usize,
    code_block_idx: usize,
    dequantization_step: f32,
    num_bitplanes: u8,
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
struct DecodedCodeBlock {
    sub_band_idx: usize,
    x_offset: usize,
    y_offset: usize,
    width: usize,
    values: Vec<f32>,
}

fn sub_band_params(
    sub_band: &SubBand,
    resolution: u8,
    component_info: &ComponentInfo,
) -> Result<(f32, u8)> {
    let quantised =
        component_info.quantization_info.quantization_style != QuantizationStyle::NoQuantization;
    let dequantization_step = if !quantised {
        1.0
    } else {
        let (exponent, mantissa) =
            component_info.exponent_mantissa(sub_band.sub_band_type, resolution)?;

        let r_b = {
            let log_gain = match sub_band.sub_band_type {
                SubBandType::LowLow => 0,
                SubBandType::LowHigh => 1,
                SubBandType::HighLow => 1,
                SubBandType::HighHigh => 2,
            };

            component_info.size_info.precision as u16 + log_gain
        };

        crate::math::pow2i(r_b as i32 - exponent as i32) * (1.0 + (mantissa as f32) / 2048.0)
    };

    let (exponent, _) = component_info.exponent_mantissa(sub_band.sub_band_type, resolution)?;
    let num_bitplanes = (component_info.quantization_info.guard_bits as u16)
        .checked_add(exponent)
        .and_then(|x| x.checked_sub(1))
        .and_then(|x| x.checked_add(component_info.roi_shift as u16))
        .ok_or(DecodingError::InvalidBitplaneCount)?;

    if num_bitplanes > MAX_BITPLANE_COUNT as u16 {
        bail!(DecodingError::TooManyBitplanes);
    }

    Ok((dequantization_step, num_bitplanes as u8))
}

fn decode_component_tile_bit_planes_into<'a>(
    component_idx: usize,
    tile: &Tile<'a>,
    tile_ctx: &mut TileDecodeContext,
    storage: &DecompositionStorage<'a>,
    coeffs: &mut [f32],
    header: &Header,
    cancel: Cancel<'_>,
) -> Result<()> {
    let component_info = &tile.component_infos[component_idx];
    let tile_composition = &storage.tile_decompositions[component_idx];
    let num_res = component_info.num_resolution_levels() - header.skipped_resolution_levels;

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    {
        use rayon::prelude::*;

        let mut jobs: Vec<CodeBlockJob> = Vec::new();
        let mut total_passes: usize = 0;

        for resolution in 0..num_res {
            for sub_band_idx in tile_composition.sub_band_iter(resolution, &storage.decompositions)
            {
                let sub_band = &storage.sub_bands[sub_band_idx];
                let (dequantization_step, num_bitplanes) =
                    sub_band_params(sub_band, resolution, component_info)?;
                for precinct_idx in sub_band.precincts.clone() {
                    let precinct = &storage.precincts[precinct_idx];
                    for code_block_idx in precinct.code_blocks.clone() {
                        let cb = &storage.code_blocks[code_block_idx];
                        if cb.number_of_coding_passes == 0
                            && (!header.strict || cb.missing_bit_planes <= num_bitplanes)
                        {
                            continue;
                        }
                        total_passes += cb.number_of_coding_passes as usize;
                        jobs.push(CodeBlockJob {
                            sub_band_idx,
                            code_block_idx,
                            dequantization_step,
                            num_bitplanes,
                        });
                    }
                }
            }
        }

        if jobs.len() >= 4 && total_passes >= 32 {
            let irreversible =
                component_info.wavelet_transform() == WaveletTransform::Irreversible97;
            let roi_shift = component_info.roi_shift;
            let style = &component_info.coding_style.parameters.code_block_style;

            // Parallel code-block collection transiently holds decoded block
            // planes before scattering them into `coeffs` (up to ~2x the
            // tile's coefficient planes across parallel component + block decode).
            let decoded_blocks = jobs
                .par_iter()
                .map_init(
                    || {
                        (
                            BitPlaneDecodeContext::default(),
                            BitPlaneDecodeBuffers::default(),
                        )
                    },
                    |(bp_ctx, bp_buffers), job| -> Result<DecodedCodeBlock> {
                        cancel.check()?;
                        let sub_band = &storage.sub_bands[job.sub_band_idx];
                        let cb = &storage.code_blocks[job.code_block_idx];
                        bitplane::decode_with(
                            cb,
                            sub_band.sub_band_type,
                            job.num_bitplanes,
                            style,
                            bp_ctx,
                            bp_buffers,
                            storage,
                            header.strict,
                        )?;
                        let w = cb.rect.width() as usize;
                        let h = cb.rect.height() as usize;
                        let mut values = alloc::vec![0.0_f32; w * h];
                        let step = job.dequantization_step;
                        if roi_shift == 0 {
                            for (row_idx, (c_row, s_row)) in bp_ctx.coefficient_rows().enumerate() {
                                let out_row = &mut values[row_idx * w..(row_idx + 1) * w];
                                for ((out, c), s) in out_row.iter_mut().zip(c_row).zip(s_row) {
                                    if !c.is_zero() {
                                        *out = c.reconstructed_no_roi(s, irreversible) * step;
                                    }
                                }
                            }
                        } else {
                            for (row_idx, (c_row, s_row)) in bp_ctx.coefficient_rows().enumerate() {
                                let out_row = &mut values[row_idx * w..(row_idx + 1) * w];
                                for ((out, c), s) in out_row.iter_mut().zip(c_row).zip(s_row) {
                                    if !c.is_zero() {
                                        *out = c.reconstructed(s, irreversible, roi_shift) * step;
                                    }
                                }
                            }
                        }
                        Ok(DecodedCodeBlock {
                            sub_band_idx: job.sub_band_idx,
                            x_offset: (cb.rect.x0 - sub_band.rect.x0) as usize,
                            y_offset: (cb.rect.y0 - sub_band.rect.y0) as usize,
                            width: w,
                            values,
                        })
                    },
                )
                .collect::<Result<Vec<_>>>()?;

            for block in decoded_blocks {
                let sub_band = &storage.sub_bands[block.sub_band_idx];
                let sub_width = sub_band.rect.width() as usize;
                let base_store = &mut coeffs[sub_band.coefficients.clone()];
                let mut base_idx = block.y_offset * sub_width + block.x_offset;
                if block.width > 0 {
                    for src_row in block.values.chunks_exact(block.width) {
                        base_store[base_idx..base_idx + block.width].copy_from_slice(src_row);
                        base_idx += sub_width;
                    }
                }
            }

            return Ok(());
        }
    }

    for resolution in 0..num_res {
        let sub_band_iter = tile_composition.sub_band_iter(resolution, &storage.decompositions);

        for sub_band_idx in sub_band_iter {
            decode_sub_band_bitplanes(
                sub_band_idx,
                resolution,
                component_info,
                tile_ctx,
                storage,
                coeffs,
                header,
                cancel,
            )?;
        }
    }

    Ok(())
}

fn decode_sub_band_bitplanes(
    sub_band_idx: usize,
    resolution: u8,
    component_info: &ComponentInfo,
    tile_ctx: &mut TileDecodeContext,
    storage: &DecompositionStorage<'_>,
    coeffs: &mut [f32],
    header: &Header,
    cancel: Cancel<'_>,
) -> Result<()> {
    let sub_band = &storage.sub_bands[sub_band_idx];
    let irreversible = component_info.wavelet_transform() == WaveletTransform::Irreversible97;
    let (dequantization_step, num_bitplanes) =
        sub_band_params(sub_band, resolution, component_info)?;

    for precinct in sub_band
        .precincts
        .clone()
        .map(|idx| &storage.precincts[idx])
    {
        for code_block in precinct
            .code_blocks
            .clone()
            .map(|idx| &storage.code_blocks[idx])
        {
            cancel.check()?;

            if code_block.number_of_coding_passes == 0
                && (!header.strict || code_block.missing_bit_planes <= num_bitplanes)
            {
                continue;
            }

            bitplane::decode(
                code_block,
                sub_band.sub_band_type,
                num_bitplanes,
                &component_info.coding_style.parameters.code_block_style,
                tile_ctx,
                storage,
                header.strict,
            )?;

            let x_offset = code_block.rect.x0 - sub_band.rect.x0;
            let y_offset = code_block.rect.y0 - sub_band.rect.y0;
            let sub_width = sub_band.rect.width() as usize;
            let roi_shift = component_info.roi_shift;

            let base_store = &mut coeffs[sub_band.coefficients.clone()];
            let mut base_idx = (y_offset as usize) * sub_width + x_offset as usize;

            if roi_shift == 0 {
                for (coefficients, coefficient_states) in
                    tile_ctx.bit_plane_decode_context.coefficient_rows()
                {
                    let out_row = &mut base_store[base_idx..];

                    for ((output, coefficient), coefficient_state) in
                        out_row.iter_mut().zip(coefficients).zip(coefficient_states)
                    {
                        if coefficient.is_zero() {
                            continue;
                        }
                        *output = coefficient.reconstructed_no_roi(coefficient_state, irreversible)
                            * dequantization_step;
                    }

                    base_idx += sub_width;
                }
            } else {
                for (coefficients, coefficient_states) in
                    tile_ctx.bit_plane_decode_context.coefficient_rows()
                {
                    let out_row = &mut base_store[base_idx..];

                    for ((output, coefficient), coefficient_state) in
                        out_row.iter_mut().zip(coefficients).zip(coefficient_states)
                    {
                        if coefficient.is_zero() {
                            continue;
                        }
                        *output =
                            coefficient.reconstructed(coefficient_state, irreversible, roi_shift)
                                * dequantization_step;
                    }

                    base_idx += sub_width;
                }
            }
        }
    }

    Ok(())
}

fn apply_sign_shift(
    channel_data: &mut [ComponentData],
    component_infos: &[ComponentInfo],
    already_applied: &[bool],
    cancel: Cancel<'_>,
) -> Result<()> {
    use crate::math::{Level, dispatch, f32x8};

    for ((channel, component_info), &done) in channel_data
        .iter_mut()
        .zip(component_infos.iter())
        .zip(already_applied.iter())
    {
        if done {
            continue;
        }
        cancel.check()?;

        let offset = (1_u32 << (component_info.size_info.precision - 1)) as f32;
        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if channel.container.len() >= crate::cancel::CHUNK * 2 {
            use rayon::prelude::*;
            channel
                .container
                .par_chunks_mut(crate::cancel::CHUNK)
                .try_for_each(|slice| -> Result<()> {
                    cancel.check()?;
                    dispatch!(Level::new(), simd => {
                        let offset_v = f32x8::splat(simd, offset);
                        for chunk in slice.as_chunks_mut::<8>().0 {
                            let v = f32x8::from_slice(simd, chunk);
                            (v + offset_v).store(chunk);
                        }
                    });
                    Ok(())
                })?;
            continue;
        }
        dispatch!(Level::new(), simd => {
            let offset_v = f32x8::splat(simd, offset);
            for chunk in channel.container.as_chunks_mut::<8>().0 {
                let v = f32x8::from_slice(simd, chunk);
                (v + offset_v).store(chunk);
            }
        });
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn store_output<'a>(
    tile: &'a Tile<'a>,
    header: &Header,
    idwt_output: &mut IDWTOutput,
    channel_data: &mut ComponentData,
    component_info: &ComponentInfo,
    single_tile: bool,
    sample_count: usize,
    cancel: Cancel<'_>,
) -> Result<bool> {
    let component_tile = ComponentTile::new(tile, component_info);
    let resolution_tile = ResolutionTile::new(
        component_tile,
        component_info.num_resolution_levels() - 1 - header.skipped_resolution_levels,
    );

    if idwt_output.rect.width() == 0 || idwt_output.rect.height() == 0 {
        if channel_data.container.truncated().is_empty() && sample_count > 0 {
            channel_data.container = SimdBuffer::zeros(sample_count);
        }
        return Ok(false);
    }

    let (scale_x, scale_y) = (
        component_info.size_info.horizontal_resolution,
        component_info.size_info.vertical_resolution,
    );

    let (image_x_offset, image_y_offset) = (
        header.size_data.image_x_offset(),
        header.size_data.image_y_offset(),
    );

    if single_tile
        && scale_x == 1
        && scale_y == 1
        && idwt_output.rect.x0 == image_x_offset
        && idwt_output.rect.y0 == image_y_offset
        && resolution_tile.rect.x0 == image_x_offset
        && resolution_tile.rect.y0 == image_y_offset
        && idwt_output.rect.width() == header.size_data.image_width()
        && idwt_output.rect.height() == header.size_data.image_height()
        && idwt_output.coefficients.len() == sample_count
    {
        let coeffs = core::mem::take(&mut idwt_output.coefficients);
        channel_data.container = SimdBuffer::new(coeffs);
        return Ok(true);
    }

    if channel_data.container.truncated().is_empty() && sample_count > 0 {
        channel_data.container = SimdBuffer::zeros(sample_count);
    }

    if scale_x == 1 && scale_y == 1 {
        let skip_x = image_x_offset.saturating_sub(idwt_output.rect.x0);
        let skip_y = image_y_offset.saturating_sub(idwt_output.rect.y0);

        let input_row_iter = idwt_output
            .coefficients
            .chunks_exact(idwt_output.rect.width() as usize)
            .skip(skip_y as usize)
            .take(idwt_output.rect.height() as usize);

        let output_row_iter = channel_data
            .container
            .chunks_exact_mut(header.size_data.image_width() as usize)
            .skip(resolution_tile.rect.y0.saturating_sub(image_y_offset) as usize);

        for (input_row, output_row) in input_row_iter.zip(output_row_iter) {
            cancel.check()?;

            let input_row = &input_row[skip_x as usize..];
            let output_row = &mut output_row
                [resolution_tile.rect.x0.saturating_sub(image_x_offset) as usize..]
                [..input_row.len()];

            output_row.copy_from_slice(input_row);
        }
    } else {
        let image_width = header.size_data.image_width();
        let image_height = header.size_data.image_height();

        let x_shrink_factor = header.size_data.x_shrink_factor;
        let y_shrink_factor = header.size_data.y_shrink_factor;

        let first_x = (tile.rect.x0 == header.size_data.image_area_x_offset)
            .then_some(resolution_tile.rect.x0);
        let first_y = (tile.rect.y0 == header.size_data.image_area_y_offset)
            .then_some(resolution_tile.rect.y0);

        for y in resolution_tile.rect.y0..resolution_tile.rect.y1 {
            cancel.check()?;

            let relative_y = (y - idwt_output.rect.y0) as usize;
            let reference_grid_y = if first_y == Some(y) {
                image_y_offset
            } else {
                (scale_y as u32 * y) / y_shrink_factor
            };
            let y_end = (scale_y as u32 * (y + 1)) / y_shrink_factor;

            for x in resolution_tile.rect.x0..resolution_tile.rect.x1 {
                let relative_x = (x - idwt_output.rect.x0) as usize;
                let reference_grid_x = if first_x == Some(x) {
                    image_x_offset
                } else {
                    (scale_x as u32 * x) / x_shrink_factor
                };
                let x_end = (scale_x as u32 * (x + 1)) / x_shrink_factor;

                let sample = idwt_output.coefficients
                    [relative_y * idwt_output.rect.width() as usize + relative_x];

                for x_position in u32::max(reference_grid_x, image_x_offset)
                    ..u32::min(x_end, image_width + image_x_offset)
                {
                    for y_position in u32::max(reference_grid_y, image_y_offset)
                        ..u32::min(y_end, image_height + image_y_offset)
                    {
                        let pos = (y_position - image_y_offset) as usize * image_width as usize
                            + (x_position - image_x_offset) as usize;

                        channel_data.container[pos] = sample;
                    }
                }
            }
        }
    }

    Ok(false)
}
