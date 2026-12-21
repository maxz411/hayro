use super::mask::decode_mask;
use super::{
    DecodeContext, decode_context, decode_u8_samples, fix_image_length, mask_target_dimension,
    unpack_samples,
};
use crate::color::{ColorComponents, ToLuma, ToRgb};
use crate::interpret::state::ActiveTransferFunction;
use crate::x_object::image::ImageXObject;
use crate::{ImageData, LumaData, RgbData};
use hayro_syntax::object::Stream;
use hayro_syntax::object::dict::keys::*;
use smallvec::SmallVec;

pub(crate) struct DecodedImage {
    pub(crate) image: ImageData,
    pub(crate) alpha: Option<LumaData>,
}

pub(crate) fn decode_image(
    obj: &ImageXObject<'_>,
    target_dimension: Option<(u32, u32)>,
) -> Option<DecodedImage> {
    decode_image_cropped(obj, target_dimension, None).map(|(img, _)| img)
}

pub(crate) fn decode_image_cropped(
    obj: &ImageXObject<'_>,
    target_dimension: Option<(u32, u32)>,
    source_crop: Option<(u32, u32, u32, u32)>,
) -> Option<(DecodedImage, Option<(u32, u32)>)> {
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if u64::from(obj.width()) * u64::from(obj.height()) >= 131_072 {
        let dict = obj.stream.dict();
        let may_have_embedded_alpha = matches!(dict.get::<u8>(SMASK_IN_DATA), Some(1 | 2))
            && obj
                .stream
                .filters()
                .contains(&hayro_syntax::Filter::JpxDecode);
        if !may_have_embedded_alpha
            && let Some(s_mask) = dict
                .get::<Stream<'_>>(SMASK)
                .or_else(|| dict.get::<Stream<'_>>(MASK))
            && let Some(mask_obj) = ImageXObject::new_mask(&s_mask, &obj.warning_sink, &obj.cache)
        {
            let mask_target = mask_target_dimension(dict, target_dimension);
            type MainDecodeResult<'b> = (ImageData, DecodeContext<'b>, Option<(u32, u32)>);
            let (main_res, mask_res) = rayon::join(
                || -> Option<MainDecodeResult<'_>> {
                    let mut decoder = ImageDecoder::new(obj, target_dimension, source_crop)?;
                    let image = decoder.decode_image()?;
                    Some((image, decoder.ctx, decoder.applied_crop_origin))
                },
                || decode_mask(&mask_obj, mask_target).map(|decoded| decoded.luma),
            );
            let (mut image, ctx, applied_crop_origin) = main_res?;
            if let Some(alpha) = mask_res {
                if let Some(sm) = dict.get::<Stream<'_>>(SMASK)
                    && let Some(matte) = sm.dict().get::<ColorComponents>(MATTE)
                    && matte.len() == ctx.color_space.num_components() as usize
                    && alpha.width == ctx.width
                    && alpha.height == ctx.height
                {
                    let mut matte_rgb = [0_u8; 3];
                    ctx.color_space.convert_values(&matte, &mut matte_rgb);
                    unpremultiply(&mut image, &alpha.data, &matte_rgb);
                }
                return Some((
                    DecodedImage {
                        image,
                        alpha: Some(alpha),
                    },
                    applied_crop_origin,
                ));
            }
            return Some((DecodedImage { image, alpha: None }, applied_crop_origin));
        }
    }

    let mut decoder = ImageDecoder::new(obj, target_dimension, source_crop)?;
    let image = decoder.decode()?;
    Some((image, decoder.applied_crop_origin))
}

struct ImageDecoder<'a, 'b> {
    obj: &'a ImageXObject<'b>,
    ctx: DecodeContext<'b>,
    target_dimension: Option<(u32, u32)>,
    source_crop: Option<(u32, u32, u32, u32)>,
    applied_crop_origin: Option<(u32, u32)>,
    color_key_mask: Option<SmallVec<[u16; 4]>>,
    decoded_color_key_mask: Option<LumaData>,
}

impl<'a, 'b> ImageDecoder<'a, 'b> {
    fn new(
        obj: &'a ImageXObject<'b>,
        target_dimension: Option<(u32, u32)>,
        source_crop: Option<(u32, u32, u32, u32)>,
    ) -> Option<Self> {
        let ctx = decode_context(obj, target_dimension)?;
        let color_key_mask = obj.stream.dict().get::<SmallVec<[u16; 4]>>(MASK);

        Some(Self {
            obj,
            ctx,
            target_dimension,
            source_crop,
            applied_crop_origin: None,
            color_key_mask,
            decoded_color_key_mask: None,
        })
    }

    fn decode(&mut self) -> Option<DecodedImage> {
        let mut image = self.decode_image()?;
        let alpha = self.decode_alpha(&mut image);

        Some(DecodedImage { image, alpha })
    }

    fn decode_image(&mut self) -> Option<ImageData> {
        let num_components = self.ctx.color_space.num_components() as usize;

        // To prevent a panic when calling the `chunks` method.
        if num_components == 0 {
            return None;
        }

        let component_ranges = self.ctx.color_space.component_ranges();
        let default_decode = self
            .ctx
            .color_space
            .default_decode_arr(self.ctx.bits_per_component as f32);
        let inverted_default_decode = self
            .ctx
            .color_space
            .inverted_default_decode_arr(self.ctx.bits_per_component as f32);
        let inverted_component_ranges = component_ranges
            .iter()
            .map(|(min, max)| (*max, *min))
            .collect::<SmallVec<[(f32, f32); 4]>>();
        let is_indexed = self.ctx.color_space.is_indexed();

        let direct_invert = if self.ctx.bits_per_component == 8
            && (self.ctx.decode_arr == component_ranges
                || is_indexed && self.ctx.decode_arr == default_decode)
        {
            Some(false)
        } else if self.ctx.bits_per_component == 8
            && (self.ctx.decode_arr == inverted_component_ranges
                || is_indexed && self.ctx.decode_arr == inverted_default_decode)
        {
            Some(true)
        } else {
            None
        };

        let mut components = if let Some(invert) = direct_invert {
            fix_image_length(
                self.ctx.decoded.data.to_mut(),
                self.ctx.width,
                &mut self.ctx.height,
                0,
                num_components,
            )?;

            if self.color_key_mask.is_some() {
                self.decoded_color_key_mask = self.decode_color_key_mask();
            }

            if invert {
                for value in self.ctx.decoded.data.to_mut() {
                    *value = 255 - *value;
                }
            }

            core::mem::take(&mut self.ctx.decoded.data).into_owned()
        } else {
            let mut components = decode_u8_samples(
                &self.ctx.decoded.data,
                self.ctx.width,
                self.ctx.height,
                &self.ctx.color_space,
                self.ctx.bits_per_component,
                &self.ctx.decode_arr,
            )?;

            fix_image_length(
                &mut components,
                self.ctx.width,
                &mut self.ctx.height,
                0,
                num_components,
            )?;

            components
        };

        if let Some((x0, y0, cw, ch)) = self.source_crop
            && !self.obj.has_mask()
            && self.color_key_mask.is_none()
            && self.ctx.scale_factors == (1.0, 1.0)
            && self.ctx.width == self.obj.width()
            && self.ctx.height == self.obj.height()
            && let Some(x1) = x0.checked_add(cw)
            && let Some(y1) = y0.checked_add(ch)
            && x1 <= self.ctx.width
            && y1 <= self.ctx.height
            && cw > 0
            && ch > 0
            && let Some(src_stride) = (self.ctx.width as usize).checked_mul(num_components)
            && let Some(dst_stride) = (cw as usize).checked_mul(num_components)
            && let Some(x_off) = (x0 as usize).checked_mul(num_components)
            && let Some(src_len) = src_stride.checked_mul(self.ctx.height as usize)
            && let Some(dst_len) = dst_stride.checked_mul(ch as usize)
            && components.len() >= src_len
        {
            let mut cropped = Vec::with_capacity(dst_len);
            for row in y0 as usize..y1 as usize {
                let start = row * src_stride + x_off;
                cropped.extend_from_slice(&components[start..start + dst_stride]);
            }
            components = cropped;
            self.ctx.width = cw;
            self.ctx.height = ch;
            self.applied_crop_origin = Some((x0, y0));
        }

        if self
            .obj
            .transfer_function
            .as_ref()
            .is_none_or(|t| matches!(t, ActiveTransferFunction::Single(_)))
            && self.ctx.color_space.to_luma(&mut components).is_some()
        {
            if let Some(transfer_function) = &self.obj.transfer_function {
                transfer_function.apply_to(&mut components);
            }

            return Some(ImageData::Luma(LumaData {
                data: components,
                width: self.ctx.width,
                height: self.ctx.height,
                interpolate: self.obj.interpolate,
                scale_factors: self.ctx.scale_factors,
            }));
        }

        let mut rgb_data = self.convert_to_rgb(components)?;

        self.apply_transfer_function(&mut rgb_data);

        Some(ImageData::Rgb(rgb_data))
    }

    fn convert_to_rgb(&self, mut decoded: Vec<u8>) -> Option<RgbData> {
        if self
            .ctx
            .color_space
            .convert_in_place(&mut decoded)
            .is_none()
        {
            let mut output = vec![0; self.ctx.width as usize * self.ctx.height as usize * 3];
            self.ctx.color_space.convert(&decoded, &mut output)?;
            decoded = output;
        }

        Some(RgbData {
            data: decoded,
            width: self.ctx.width,
            height: self.ctx.height,
            interpolate: self.obj.interpolate,
            scale_factors: self.ctx.scale_factors,
        })
    }

    fn apply_transfer_function(&self, rgb_data: &mut RgbData) {
        if let Some(transfer_function) = &self.obj.transfer_function {
            transfer_function.apply_to(&mut rgb_data.data);
        }
    }

    fn decode_alpha(&mut self, image: &mut ImageData) -> Option<LumaData> {
        let dict = self.obj.stream.dict();
        let smask_in_data = dict.get::<u8>(SMASK_IN_DATA);

        // Only decoders of formats with an alpha channel, like JPEG 2000, produce one.
        if let Some(1 | 2) = smask_in_data
            && let Some(mut data) = self
                .ctx
                .decoded
                .image_data
                .as_mut()
                .and_then(|image| image.alpha.take())
        {
            // Drop an invalid alpha channel so the image itself still renders (PDFJS-19611).
            fix_image_length(&mut data, self.ctx.width, &mut self.ctx.height, 0, 1)?;

            if smask_in_data == Some(2) {
                unpremultiply(image, &data, &[0; 3]);
            }

            return Some(LumaData {
                data,
                width: self.ctx.width,
                height: self.ctx.height,
                interpolate: self.obj.interpolate,
                scale_factors: self.ctx.scale_factors,
            });
        }

        if let Some((alpha, matte_rgb)) = self.resolve_matte() {
            let alpha = alpha?;

            if alpha.width == self.ctx.width && alpha.height == self.ctx.height {
                unpremultiply(image, &alpha.data, &matte_rgb);
            }

            return Some(alpha);
        }

        // `SMask` takes precedence over `Mask`.
        if let Some(s_mask) = dict
            .get::<Stream<'_>>(SMASK)
            .or_else(|| dict.get::<Stream<'_>>(MASK))
        {
            let obj = ImageXObject::new_mask(&s_mask, &self.obj.warning_sink, &self.obj.cache)?;

            decode_mask(&obj, mask_target_dimension(dict, self.target_dimension))
                .map(|decoded| decoded.luma)
        } else if self.color_key_mask.is_some() {
            self.decoded_color_key_mask
                .take()
                .or_else(|| self.decode_color_key_mask())
        } else {
            None
        }
    }

    fn resolve_matte(&self) -> Option<(Option<LumaData>, [u8; 3])> {
        let s_mask = self.obj.stream.dict().get::<Stream<'_>>(SMASK)?;
        let matte = s_mask.dict().get::<ColorComponents>(MATTE)?;

        if matte.len() != self.ctx.color_space.num_components() as usize {
            return None;
        }

        // Matte is applied in RGB rather than the image's color space.
        let mut matte_rgb = [0_u8; 3];
        self.ctx.color_space.convert_values(&matte, &mut matte_rgb);

        // Match `decode_context`: decode at full resolution when `/Matte` applies so
        // unpremultiplication sees identical dimensions.
        let alpha = ImageXObject::new_mask(&s_mask, &self.obj.warning_sink, &self.obj.cache)
            .and_then(|mask_obj| decode_mask(&mask_obj, None))
            .map(|decoded| decoded.luma);

        Some((alpha, matte_rgb))
    }

    fn decode_color_key_mask(&self) -> Option<LumaData> {
        let color_key_mask = self.color_key_mask.as_deref()?;
        let num_components = self.ctx.color_space.num_components() as usize;
        let components = unpack_samples(
            &self.ctx.decoded.data,
            self.ctx.width,
            self.ctx.height,
            num_components,
            self.ctx.bits_per_component,
        )?;
        let mut data = Vec::with_capacity(self.ctx.width as usize * self.ctx.height as usize);

        for pixel in components.chunks_exact(num_components) {
            let mut value = 0;

            for (component, min_max) in pixel.iter().zip(color_key_mask.as_chunks::<2>().0) {
                if *component > min_max[1] || *component < min_max[0] {
                    value = 255;
                }
            }

            data.push(value);
        }

        let mut height = self.ctx.height;
        fix_image_length(&mut data, self.ctx.width, &mut height, 0, 1)?;

        Some(LumaData {
            data,
            width: self.ctx.width,
            height,
            interpolate: self.obj.interpolate,
            scale_factors: self.ctx.scale_factors,
        })
    }
}

fn unpremultiply(image: &mut ImageData, alpha: &[u8], matte_rgb: &[u8]) {
    match image {
        ImageData::Rgb(rgb) => {
            for (pixel, &a) in rgb.data.as_chunks_mut::<3>().0.iter_mut().zip(alpha.iter()) {
                if a == 0 {
                    continue;
                }
                let inv_alpha = 255.0 / a as f32;
                for (c, &m) in pixel.iter_mut().zip(matte_rgb.iter()) {
                    let m = m as f32;
                    *c = (m + (*c as f32 - m) * inv_alpha) as u8;
                }
            }
        }
        ImageData::Luma(luma) => {
            let m = matte_rgb[0] as f32;
            for (c, &a) in luma.data.iter_mut().zip(alpha.iter()) {
                if a == 0 {
                    continue;
                }
                let inv_alpha = 255.0 / a as f32;
                *c = (m + (*c as f32 - m) * inv_alpha) as u8;
            }
        }
    }
}
