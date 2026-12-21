use super::ComponentData;
use super::codestream::{Header, WaveletTransform};
use crate::cancel::{CHUNK, Cancel};
use crate::error::{ColorError, Result, bail, err};
use crate::math::{Level, Simd, dispatch, f32x8};

pub(crate) fn apply_inverse(
    components: &mut [ComponentData],
    component_infos: &[super::codestream::ComponentInfo],
    header: &Header,
    cancel: Cancel<'_>,
) -> Result<()> {
    if components.len() < 3 {
        return if header.strict {
            err!(ColorError::Mct)
        } else {
            Ok(())
        };
    }

    let (s, _) = components.split_at_mut(3);
    let [s0, s1, s2] = s else { unreachable!() };

    let transform = component_infos[0].wavelet_transform();

    if transform != component_infos[1].wavelet_transform()
        || component_infos[1].wavelet_transform() != component_infos[2].wavelet_transform()
    {
        bail!(ColorError::Mct);
    }

    if s0.container.len() != s1.container.len() || s1.container.len() != s2.container.len() {
        bail!(ColorError::Mct);
    }

    let offsets = [
        (1_u32 << (component_infos[0].size_info.precision - 1)) as f32,
        (1_u32 << (component_infos[1].size_info.precision - 1)) as f32,
        (1_u32 << (component_infos[2].size_info.precision - 1)) as f32,
    ];

    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if s0.container.len() >= CHUNK * 2 {
        use rayon::prelude::*;
        return (
            s0.container.par_chunks_mut(CHUNK),
            s1.container.par_chunks_mut(CHUNK),
            s2.container.par_chunks_mut(CHUNK),
        )
            .into_par_iter()
            .try_for_each(|(c0, c1, c2)| {
                cancel.check()?;
                apply_inner(transform, c0, c1, c2, offsets);
                Ok(())
            });
    }

    for ((c0, c1), c2) in s0
        .container
        .chunks_mut(CHUNK)
        .zip(s1.container.chunks_mut(CHUNK))
        .zip(s2.container.chunks_mut(CHUNK))
    {
        cancel.check()?;

        apply_inner(transform, c0, c1, c2, offsets);
    }

    Ok(())
}

fn apply_inner(
    transform: WaveletTransform,
    s0: &mut [f32],
    s1: &mut [f32],
    s2: &mut [f32],
    offsets: [f32; 3],
) {
    dispatch!(Level::new(), simd => apply_inner_impl(simd, transform, s0, s1, s2, offsets));
}

#[inline(always)]
fn apply_inner_impl<S: Simd>(
    simd: S,
    transform: WaveletTransform,
    s0: &mut [f32],
    s1: &mut [f32],
    s2: &mut [f32],
    offsets: [f32; 3],
) {
    let off0 = f32x8::splat(simd, offsets[0]);
    let off1 = f32x8::splat(simd, offsets[1]);
    let off2 = f32x8::splat(simd, offsets[2]);

    match transform {
        WaveletTransform::Irreversible97 => {
            for ((y0, y1), y2) in s0
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(s1.as_chunks_mut::<8>().0)
                .zip(s2.as_chunks_mut::<8>().0)
            {
                let y_0 = f32x8::from_slice(simd, y0);
                let y_1 = f32x8::from_slice(simd, y1);
                let y_2 = f32x8::from_slice(simd, y2);

                let i0 = y_2.mul_add(f32x8::splat(simd, 1.402), y_0) + off0;
                let i1 = y_2.mul_add(
                    f32x8::splat(simd, -0.71414),
                    y_1.mul_add(f32x8::splat(simd, -0.34413), y_0),
                ) + off1;
                let i2 = y_1.mul_add(f32x8::splat(simd, 1.772), y_0) + off2;

                i0.store(y0);
                i1.store(y1);
                i2.store(y2);
            }
        }
        WaveletTransform::Reversible53 => {
            for ((y0, y1), y2) in s0
                .as_chunks_mut::<8>()
                .0
                .iter_mut()
                .zip(s1.as_chunks_mut::<8>().0)
                .zip(s2.as_chunks_mut::<8>().0)
            {
                let y_0 = f32x8::from_slice(simd, y0);
                let y_1 = f32x8::from_slice(simd, y1);
                let y_2 = f32x8::from_slice(simd, y2);

                let i1 = y_0 - ((y_2 + y_1) * 0.25).floor();
                let i0 = y_2 + i1 + off0;
                let i2 = y_1 + i1 + off2;

                i0.store(y0);
                (i1 + off1).store(y1);
                i2.store(y2);
            }
        }
    }
}
