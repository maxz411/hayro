use super::{ColorSpace, ToRgb, U8Lookup, u8_to_f32};
use crate::cache::Cache;
use crate::function::{Function, MAX_COMPONENTS};
use hayro_syntax::object::{Array, Name, Object};
use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use std::sync::{Arc, OnceLock};

const MAX_CACHED_COLORS: usize = 1 << 18;

type Lookup2D = Arc<OnceLock<Option<Box<[[u8; 3]]>>>>;

#[derive(Debug, Clone)]
pub(crate) struct DeviceN {
    alternate_space: ColorSpace,
    pub(super) num_components: u8,
    tint_transform: Function,
    is_none: bool,
    // Indices of channels that affect the tint transform (subset of `0..num_components`).
    active_channels: SmallVec<[u8; 4]>,
    lookup: U8Lookup<[u8; 3]>,
    lookup2: Lookup2D,
}

impl DeviceN {
    pub(super) fn new(array: &Array<'_>, cache: &Cache, depth: u8) -> Option<Self> {
        let mut iter = array.flex_iter();
        let _ = iter.next::<Name<'_>>()?;
        let names = iter
            .next::<Array<'_>>()?
            .iter::<Name<'_>>()
            .collect::<Vec<_>>();
        let num_components = u8::try_from(names.len()).ok()?;
        let all_none = names.iter().all(|n| n.as_str() == "None");
        let alternate_space = ColorSpace::new_nested(iter.next::<Object<'_>>()?, cache, depth)?;
        let tint_transform = Function::new(&iter.next::<Object<'_>>()?)?;

        if num_components == 0 || num_components as usize > MAX_COMPONENTS {
            return None;
        }

        let active_channels =
            detect_active_channels(&names, num_components as usize, &tint_transform);

        Some(Self {
            alternate_space,
            num_components,
            tint_transform,
            is_none: all_none,
            active_channels,
            lookup: U8Lookup::default(),
            lookup2: Arc::new(OnceLock::new()),
        })
    }

    fn evaluate(&self, input: &[u8]) -> Vec<u8> {
        let num_components = self.num_components as usize;
        let num_encoded = self.alternate_space.num_components() as usize;
        let mut components = [0.0; MAX_COMPONENTS];
        let components = &mut components[..num_components];
        let mut values = [0.0; MAX_COMPONENTS];
        let values = &mut values[..self.tint_transform.num_outputs()];
        let mut evaluate_pixel = |pixel: &[u8]| {
            for (component, value) in components.iter_mut().zip(pixel) {
                *component = u8_to_f32(*value);
            }

            if self.tint_transform.eval(components, values).is_some() {
                self.alternate_space.encode_values(values)
            } else {
                self.alternate_space
                    .encode_values(&self.alternate_space.initial_color())
            }
        };
        let mut evaluated = Vec::with_capacity(input.len() / num_components * num_encoded);

        if num_components > 8 {
            for pixel in input.chunks_exact(num_components) {
                evaluated.extend(evaluate_pixel(pixel));
            }

            return evaluated;
        }

        let mut cached = Vec::new();
        let mut offsets = FxHashMap::default();
        let mut previous = None;

        for pixel in input.chunks_exact(num_components) {
            let key = pixel
                .iter()
                .fold(0_u64, |key, value| (key << 8) | u64::from(*value));

            let offset = match previous {
                Some((previous_key, offset)) if previous_key == key => Some(offset),
                _ => match offsets.get(&key) {
                    Some(&offset) => Some(offset),
                    None if offsets.len() < MAX_CACHED_COLORS => {
                        let offset = cached.len();
                        cached.extend(evaluate_pixel(pixel));
                        offsets.insert(key, offset);

                        Some(offset)
                    }
                    None => None,
                },
            };

            match offset {
                Some(offset) => {
                    evaluated.extend_from_slice(&cached[offset..offset + num_encoded]);
                    previous = Some((key, offset));
                }
                None => evaluated.extend(evaluate_pixel(pixel)),
            }
        }

        evaluated
    }

    fn convert_inner(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        let evaluated = self.evaluate(input);
        self.alternate_space.convert(&evaluated, output)
    }

    fn u8_lookup(&self) -> Option<&[[u8; 3]; 256]> {
        self.lookup.get_or_init(|input, output| {
            let nc = self.num_components as usize;
            if nc == 1 {
                self.convert_inner(input, output)
            } else {
                let c0 = self.active_channels[0] as usize;
                let mut expanded = vec![0_u8; 256 * nc];
                for (i, px) in expanded.chunks_exact_mut(nc).enumerate() {
                    px[c0] = i as u8;
                }
                self.convert_inner(&expanded, output)
            }
        })
    }

    fn u8_lookup2(&self) -> Option<&[[u8; 3]]> {
        self.lookup2
            .get_or_init(|| {
                let nc = self.num_components as usize;
                let num_encoded = self.alternate_space.num_components() as usize;
                let c0 = self.active_channels[0] as usize;
                let c1 = self.active_channels[1] as usize;
                let mut components = [0.0_f32; MAX_COMPONENTS];
                let mut values = [0.0_f32; MAX_COMPONENTS];
                let n_out = self.tint_transform.num_outputs();
                let mut evaluated = Vec::with_capacity(65_536 * num_encoded);
                let fallback = self
                    .alternate_space
                    .encode_values(&self.alternate_space.initial_color());

                for v0 in 0..=255_u8 {
                    components[c0] = u8_to_f32(v0);
                    for v1 in 0..=255_u8 {
                        components[c1] = u8_to_f32(v1);
                        if self
                            .tint_transform
                            .eval(&components[..nc], &mut values[..n_out])
                            .is_some()
                        {
                            evaluated
                                .extend(self.alternate_space.encode_values(&values[..n_out]));
                        } else {
                            evaluated.extend_from_slice(&fallback);
                        }
                    }
                }

                let mut table = vec![[0_u8; 3]; 65_536].into_boxed_slice();
                self.alternate_space
                    .convert(&evaluated, table.as_flattened_mut())?;
                Some(table)
            })
            .as_deref()
    }
}

fn detect_active_channels(
    names: &[Name<'_>],
    num_components: usize,
    tint_transform: &Function,
) -> SmallVec<[u8; 4]> {
    let mut candidate = SmallVec::<[u8; 4]>::new();
    let mut inactive = SmallVec::<[usize; 4]>::new();
    for (i, n) in names.iter().enumerate() {
        if n.as_str() == "None" {
            inactive.push(i);
        } else {
            candidate.push(i as u8);
        }
    }

    if inactive.is_empty() || candidate.len() > 2 || candidate.is_empty() {
        return (0..num_components as u8).collect();
    }

    // Verify the `None` channels do not affect `tint_transform` outputs.
    let n_out = tint_transform.num_outputs();
    let mut base = [0.0_f32; MAX_COMPONENTS];
    let mut alt = [0.0_f32; MAX_COMPONENTS];
    let mut out_base = [0.0_f32; MAX_COMPONENTS];
    let mut out_alt = [0.0_f32; MAX_COMPONENTS];

    for &sample in &[0.0_f32, 0.37, 0.73, 1.0] {
        for &c in &candidate {
            base[c as usize] = sample;
            alt[c as usize] = sample;
        }
        for &ic in &inactive {
            base[ic] = 0.0;
            alt[ic] = 1.0;
        }
        if tint_transform
            .eval(&base[..num_components], &mut out_base[..n_out])
            .is_none()
            || tint_transform
                .eval(&alt[..num_components], &mut out_alt[..n_out])
                .is_none()
            || out_base[..n_out] != out_alt[..n_out]
        {
            return (0..num_components as u8).collect();
        }
    }

    candidate
}

impl DeviceN {
    fn convert_cached_rgb(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        const CACHE_BITS: usize = 14;
        const CACHE_SIZE: usize = 1 << CACHE_BITS;
        const CACHE_MASK: usize = CACHE_SIZE - 1;
        const BATCH_CAP: usize = 256;

        let nc = self.num_components as usize;
        let num_encoded = self.alternate_space.num_components() as usize;
        let n_out = self.tint_transform.num_outputs();
        let mut components = [0.0_f32; MAX_COMPONENTS];
        let mut values = [0.0_f32; MAX_COMPONENTS];
        let fallback = self
            .alternate_space
            .encode_values(&self.alternate_space.initial_color());

        // Direct-mapped L2-resident cache: (packed_key, [r, g, b, valid_flag]).
        let mut cache = vec![(0_u32, [0_u8; 4]); CACHE_SIZE];
        let mut batch_alt = Vec::with_capacity(BATCH_CAP * num_encoded);
        let mut batch_meta: [(usize, usize, u32); BATCH_CAP] = [(0, 0, 0); BATCH_CAP];
        let mut batch_len = 0_usize;
        let mut batch_rgb = [0_u8; BATCH_CAP * 3];

        let out_chunks = output.as_chunks_mut::<3>().0;
        let mut prev: Option<(u32, [u8; 3])> = None;

        for (px_idx, pixel) in input.chunks_exact(nc).enumerate() {
            if px_idx >= out_chunks.len() {
                break;
            }
            let key: u32 = match nc {
                2 => u32::from(pixel[0]) | (u32::from(pixel[1]) << 8),
                3 => {
                    u32::from(pixel[0]) | (u32::from(pixel[1]) << 8) | (u32::from(pixel[2]) << 16)
                }
                4 => u32::from_ne_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]),
                _ => unreachable!(),
            };

            if let Some((pk, rgb)) = prev
                && pk == key
            {
                out_chunks[px_idx] = rgb;
                continue;
            }

            let slot = (key.wrapping_mul(0x9E37_79B1) >> (32 - CACHE_BITS)) as usize & CACHE_MASK;
            let entry = cache[slot];
            if entry.1[3] != 0 && entry.0 == key {
                let rgb = [entry.1[0], entry.1[1], entry.1[2]];
                out_chunks[px_idx] = rgb;
                prev = Some((key, rgb));
                continue;
            }

            for (c, &v) in components[..nc].iter_mut().zip(pixel) {
                *c = u8_to_f32(v);
            }
            if self
                .tint_transform
                .eval(&components[..nc], &mut values[..n_out])
                .is_some()
            {
                batch_alt.extend(self.alternate_space.encode_values(&values[..n_out]));
            } else {
                batch_alt.extend_from_slice(&fallback);
            }
            batch_meta[batch_len] = (px_idx, slot, key);
            batch_len += 1;

            if batch_len == BATCH_CAP {
                self.alternate_space
                    .convert(&batch_alt, &mut batch_rgb[..batch_len * 3])?;
                for i in 0..batch_len {
                    let (idx, sl, k) = batch_meta[i];
                    let rgb = [batch_rgb[i * 3], batch_rgb[i * 3 + 1], batch_rgb[i * 3 + 2]];
                    out_chunks[idx] = rgb;
                    cache[sl] = (k, [rgb[0], rgb[1], rgb[2], 1]);
                    prev = Some((k, rgb));
                }
                batch_alt.clear();
                batch_len = 0;
            }
        }

        if batch_len > 0 {
            self.alternate_space
                .convert(&batch_alt, &mut batch_rgb[..batch_len * 3])?;
            for i in 0..batch_len {
                let (idx, sl, k) = batch_meta[i];
                let rgb = [batch_rgb[i * 3], batch_rgb[i * 3 + 1], batch_rgb[i * 3 + 2]];
                out_chunks[idx] = rgb;
                cache[sl] = (k, [rgb[0], rgb[1], rgb[2], 1]);
            }
        }

        Some(())
    }
}

impl ToRgb for DeviceN {
    fn convert(&self, input: &[u8], output: &mut [u8]) -> Option<()> {
        let nc = self.num_components as usize;
        if self.active_channels.len() == 1 {
            let lookup = self.u8_lookup()?;
            let c0 = self.active_channels[0] as usize;
            if nc == 1 {
                for (&v, out) in input.iter().zip(output.as_chunks_mut::<3>().0) {
                    *out = lookup[v as usize];
                }
            } else {
                for (px, out) in input
                    .chunks_exact(nc)
                    .zip(output.as_chunks_mut::<3>().0)
                {
                    *out = lookup[px[c0] as usize];
                }
            }
            Some(())
        } else if self.active_channels.len() == 2 && input.len() / nc >= 16_384 {
            let lookup = self.u8_lookup2()?;
            let c0 = self.active_channels[0] as usize;
            let c1 = self.active_channels[1] as usize;
            for (px, out) in input
                .chunks_exact(nc)
                .zip(output.as_chunks_mut::<3>().0)
            {
                let idx = (usize::from(px[c0]) << 8) | usize::from(px[c1]);
                *out = lookup[idx];
            }
            Some(())
        } else if (2..=4).contains(&nc) && input.len() / nc >= 1_024 {
            #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
            if input.len() / nc >= 32_768 && input.len() / nc == output.len() / 3 {
                use rayon::prelude::*;
                const CHUNK_PX: usize = 16_384;
                return input
                    .par_chunks(CHUNK_PX * nc)
                    .zip(output.par_chunks_mut(CHUNK_PX * 3))
                    .try_for_each(|(i, o)| self.convert_cached_rgb(i, o));
            }
            self.convert_cached_rgb(input, output)
        } else {
            self.convert_inner(input, output)
        }
    }

    fn convert_in_place(&self, input: &mut [u8]) -> Option<()> {
        if self.num_components != 3 {
            return None;
        }

        let evaluated = self.evaluate(input);
        self.alternate_space.convert(&evaluated, input)
    }

    fn is_none(&self) -> bool {
        self.is_none
    }
}
