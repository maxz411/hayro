use super::ToRgb;
use super::icc::ICCProfile;
use std::sync::LazyLock;

#[derive(Debug, Clone)]
pub(crate) struct DeviceCmyk;

impl ToRgb for DeviceCmyk {
    fn convert(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        const BLOCK: usize = 8;
        if input.len() < BLOCK * 4 {
            return CMYK_TRANSFORM.convert(input, output);
        }
        if input.len() / 4 != output.len() / 3 {
            return None;
        }

        #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
        if input.len() / 4 >= 32_768 {
            use rayon::prelude::*;
            const CHUNK_PX: usize = 16_384;
            return input
                .par_chunks(CHUNK_PX * 4)
                .zip(output.par_chunks_mut(CHUNK_PX * 3))
                .try_for_each(|(in_chunk, out_chunk)| Self::convert_chunk(in_chunk, out_chunk));
        }

        Self::convert_chunk(input, output)
    }
}

impl DeviceCmyk {
    fn convert_chunk(input: &[u8], output: &mut [u8]) -> Option<()> {
        const BLOCK: usize = 8;
        let total_px = input.len() / 4;
        let k_lut = &*K_ONLY_LUT;
        let mut i = 0_usize;
        let mut span_start = 0_usize;
        let mut prev_key = 0_u32;
        let mut prev_rgb = k_lut[0];

        while i + BLOCK <= total_px {
            let base = i * 4;
            let block = &input[base..base + BLOCK * 4];
            let first = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
            let mut or_cmy = first & 0x00FF_FFFF;
            let mut diff = 0_u32;
            for px in block.as_chunks::<4>().0.iter().skip(1) {
                let v = u32::from_le_bytes([px[0], px[1], px[2], px[3]]);
                or_cmy |= v & 0x00FF_FFFF;
                diff |= v ^ first;
            }

            if diff == 0 {
                if span_start < i {
                    CMYK_TRANSFORM.convert_single(
                        &input[span_start * 4..i * 4],
                        &mut output[span_start * 3..i * 3],
                    )?;
                }
                let rgb = if first == prev_key {
                    prev_rgb
                } else if or_cmy == 0 {
                    let r = k_lut[(first >> 24) as usize];
                    prev_key = first;
                    prev_rgb = r;
                    r
                } else {
                    let mut r = [0_u8; 3];
                    CMYK_TRANSFORM.convert_single(&first.to_le_bytes(), &mut r)?;
                    prev_key = first;
                    prev_rgb = r;
                    r
                };
                for dst in output[i * 3..(i + BLOCK) * 3].as_chunks_mut::<3>().0 {
                    dst[0] = rgb[0];
                    dst[1] = rgb[1];
                    dst[2] = rgb[2];
                }
                i += BLOCK;
                span_start = i;
            } else if or_cmy == 0 {
                if span_start < i {
                    CMYK_TRANSFORM.convert_single(
                        &input[span_start * 4..i * 4],
                        &mut output[span_start * 3..i * 3],
                    )?;
                }
                for (px, dst) in block
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(output[i * 3..(i + BLOCK) * 3].as_chunks_mut::<3>().0)
                {
                    let rgb = k_lut[px[3] as usize];
                    dst[0] = rgb[0];
                    dst[1] = rgb[1];
                    dst[2] = rgb[2];
                }
                i += BLOCK;
                span_start = i;
            } else {
                i += BLOCK;
            }
        }

        if span_start < total_px {
            CMYK_TRANSFORM.convert_single(
                &input[span_start * 4..total_px * 4],
                &mut output[span_start * 3..total_px * 3],
            )?;
        }

        Some(())
    }
}

static CMYK_TRANSFORM: LazyLock<ICCProfile> = LazyLock::new(|| {
    ICCProfile::new(
        include_bytes!("../../assets/CGATS001Compat-v2-micro.icc"),
        4,
    )
    .unwrap()
});

static K_ONLY_LUT: LazyLock<[[u8; 3]; 256]> = LazyLock::new(|| {
    let mut input = [0_u8; 256 * 4];
    for k in 0..256 {
        input[k * 4 + 3] = k as u8;
    }
    let mut output = [0_u8; 256 * 3];
    CMYK_TRANSFORM.convert(&input, &mut output).unwrap();
    core::array::from_fn(|k| [output[k * 3], output[k * 3 + 1], output[k * 3 + 2]])
});
