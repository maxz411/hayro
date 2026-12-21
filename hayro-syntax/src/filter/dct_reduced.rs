//! Fast reduced-resolution (1/2 and 1/4 scale) baseline JPEG decoder.
//!
//! Only used for large JPEGs (`>= 1M` pixels) that are downscaled by at least 3x (1/2 scale)
//! or 6x (1/4 scale) in both dimensions; falls back to `zune-jpeg` for all other streams.

use crate::object::stream::{FilterResult, ImageColorSpace, ImageData, ImageDecodeParams};
use alloc::borrow::Cow;
use alloc::vec;
use zune_jpeg::zune_core::colorspace::ColorSpace;

const FAST_BITS: u32 = 10;
const FAST_SIZE: usize = 1 << FAST_BITS;

// Zigzag index `k` -> `(row, col)` in an 8x8 DCT block.
// Mapped to 4x4 offset (`row * 4 + col`, or `0xFF` if outside top-left 4x4).
#[rustfmt::skip]
const ZIGZAG_4X4: [u8; 64] = [
     0,  1,  4,  8,  5,  2,  3,  6,
     9, 12, 255, 13, 10,  7, 255, 255,
    255, 11, 14, 255, 255, 255, 255, 255,
    15, 255, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255,
    255, 255, 255, 255, 255, 255, 255, 255,
];

struct HuffTable {
    // `(len << 8) | sym` for codes with `1 <= len <= FAST_BITS`, else `0`.
    fast: [u16; FAST_SIZE],
    max_code: [i32; 17],
    val_offset: [i32; 17],
    values: [u8; 256],
    defined: bool,
}

impl Default for HuffTable {
    fn default() -> Self {
        Self {
            fast: [0; FAST_SIZE],
            max_code: [-1; 17],
            val_offset: [0; 17],
            values: [0; 256],
            defined: false,
        }
    }
}

impl HuffTable {
    fn build(&mut self, bits: &[u8; 16], vals: &[u8]) -> Option<()> {
        self.fast.fill(0);
        self.max_code.fill(-1);
        self.val_offset.fill(0);
        if vals.len() > 256 {
            return None;
        }
        self.values[..vals.len()].copy_from_slice(vals);

        let mut code = 0_i32;
        let mut idx = 0_usize;
        for len in 1..=16_usize {
            let count = bits[len - 1] as usize;
            if idx + count > vals.len() {
                return None;
            }
            if (code as usize) + count > (1_usize << len) {
                return None;
            }
            if count > 0 {
                self.val_offset[len] = idx as i32 - code;
                for _ in 0..count {
                    let sym = vals[idx];
                    if len <= FAST_BITS as usize {
                        let shift = FAST_BITS as usize - len;
                        let start = (code as usize) << shift;
                        let entry = ((len as u16) << 8) | u16::from(sym);
                        self.fast[start..start + (1 << shift)].fill(entry);
                    }
                    code += 1;
                    idx += 1;
                }
                self.max_code[len] = code - 1;
            }
            code <<= 1;
        }
        self.defined = true;
        Some(())
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
    marker: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos,
            buf: 0,
            bits: 0,
            marker: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        if self.bits > 32 {
            return;
        }
        if self.marker == 0 && self.pos + 8 <= self.data.len() {
            let word = u64::from_be_bytes(self.data[self.pos..self.pos + 8].try_into().unwrap());
            let has_ff =
                ((!word).wrapping_sub(0x0101_0101_0101_0101) & word & 0x8080_8080_8080_8080) != 0;
            if !has_ff {
                if self.bits == 0 {
                    self.buf = word;
                    self.pos += 8;
                    self.bits = 64;
                } else {
                    let nbytes = ((64 - self.bits) >> 3) as usize;
                    let take_bits = (nbytes as u32) << 3;
                    let mask = u64::MAX << (64 - take_bits);
                    self.buf |= (word & mask) >> self.bits;
                    self.pos += nbytes;
                    self.bits += take_bits;
                }
                return;
            }
        }
        self.refill_slow();
    }

    #[cold]
    #[inline(never)]
    fn refill_slow(&mut self) {
        while self.bits <= 56 {
            let b = if self.marker != 0 || self.pos >= self.data.len() {
                0
            } else {
                let byte = self.data[self.pos];
                self.pos += 1;
                if byte == 0xFF {
                    while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
                        self.pos += 1;
                    }
                    if self.pos < self.data.len() {
                        let next = self.data[self.pos];
                        if next == 0x00 {
                            self.pos += 1;
                            0xFF
                        } else {
                            self.marker = next;
                            self.pos += 1;
                            0
                        }
                    } else {
                        self.marker = 0xD9;
                        0
                    }
                } else {
                    byte
                }
            };
            self.buf |= u64::from(b) << (56 - self.bits);
            self.bits += 8;
        }
    }

    #[inline(always)]
    fn decode_huff(&mut self, table: &HuffTable) -> Option<u8> {
        self.refill();
        let peek = (self.buf >> (64 - FAST_BITS)) as usize;
        let entry = table.fast[peek];
        if entry != 0 {
            let len = (entry >> 8) as u32;
            self.buf <<= len;
            self.bits -= len;
            return Some((entry & 0xFF) as u8);
        }
        self.decode_huff_slow(table)
    }

    #[cold]
    #[inline(never)]
    fn decode_huff_slow(&mut self, table: &HuffTable) -> Option<u8> {
        for len in (FAST_BITS as usize + 1)..=16 {
            let code = (self.buf >> (64 - len)) as i32;
            if code <= table.max_code[len] {
                self.buf <<= len;
                self.bits -= len as u32;
                let idx = (code + table.val_offset[len]) as usize;
                return table.values.get(idx).copied();
            }
        }
        None
    }

    #[inline(always)]
    fn receive_extend(&mut self, s: u32) -> i32 {
        self.refill();
        let raw = (self.buf >> (64 - s)) as i32;
        self.buf <<= s;
        self.bits -= s;
        let half = 1_i32 << (s - 1);
        if raw < half {
            raw - ((half << 1) - 1)
        } else {
            raw
        }
    }

    #[inline(always)]
    fn skip_bits(&mut self, s: u32) {
        self.refill();
        self.buf <<= s;
        self.bits -= s;
    }

    fn consume_restart(&mut self) -> Option<()> {
        if self.marker == 0 {
            // Advance to next 0xFF marker.
            while self.pos + 1 < self.data.len() {
                if self.data[self.pos] == 0xFF {
                    while self.pos < self.data.len() && self.data[self.pos] == 0xFF {
                        self.pos += 1;
                    }
                    if self.pos < self.data.len() {
                        let m = self.data[self.pos];
                        self.pos += 1;
                        if m != 0x00 {
                            self.marker = m;
                            break;
                        }
                    }
                } else {
                    self.pos += 1;
                }
            }
        }
        if !(0xD0..=0xD7).contains(&self.marker) {
            return None;
        }
        self.marker = 0;
        self.buf = 0;
        self.bits = 0;
        Some(())
    }
}

#[derive(Clone, Copy, Default)]
struct CompSpec {
    id: u8,
    h_samp: u8,
    v_samp: u8,
    qt_id: u8,
    dc_id: u8,
    ac_id: u8,
}

#[inline(always)]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline(always)]
fn clamp_u8_i64(v: i64) -> u8 {
    v.clamp(0, 255) as u8
}

// Decode one 8x8 block keeping only the top-left 4x4 coefficients, then run exact
// 2-pixel box-averaged 4x4 IDCT into `out[16]`.
#[inline(always)]
fn decode_block_4x4(
    br: &mut BitReader<'_>,
    dc_table: &HuffTable,
    ac_table: &HuffTable,
    qt_4x4: &[i32; 16],
    dc_pred: &mut i32,
    out: &mut [u8; 16],
) -> Option<()> {
    let s = u32::from(br.decode_huff(dc_table)?);
    // 8-bit baseline JPEG (ITU-T T.81 Table F.1) permits DC categories 0..=11.
    if s > 11 {
        return None;
    }
    let diff = if s == 0 { 0 } else { br.receive_extend(s) };
    let next_dc = dc_pred.checked_add(diff)?;
    if !(-32_768..=32_767).contains(&next_dc) {
        return None;
    }
    *dc_pred = next_dc;

    let mut c = [0_i64; 16];
    c[0] = i64::from(*dc_pred) * i64::from(qt_4x4[0]);
    let mut has_ac = false;

    let mut k = 1_usize;
    while k < 64 {
        let rs = br.decode_huff(ac_table)?;
        let r = (rs >> 4) as usize;
        let s = u32::from(rs & 0x0F);
        if s == 0 {
            if r == 15 {
                k += 16;
                continue;
            }
            break;
        }
        // 8-bit baseline JPEG (ITU-T T.81 Table F.2) permits AC categories 1..=10.
        if s > 10 {
            return None;
        }
        k += r;
        if k >= 64 {
            return None;
        }
        let dst = ZIGZAG_4X4[k];
        if dst != 255 {
            let val = br.receive_extend(s);
            c[dst as usize] = i64::from(val) * i64::from(qt_4x4[dst as usize]);
            has_ac = true;
        } else {
            br.skip_bits(s);
        }
        k += 1;
    }

    if !has_ac {
        let px = clamp_u8_i64(((c[0] + 4) >> 3) + 128);
        out.fill(px);
        return Some(());
    }

    // 1D 4-point box-averaged IDCT along rows (Q12, i64 intermediates cannot overflow).
    let mut tmp = [0_i64; 16];
    for r in 0..4 {
        let base = r * 4;
        let c0 = c[base];
        let c1 = c[base + 1];
        let c2 = c[base + 2];
        let c3 = c[base + 3];
        let t0 = c0 * 4096;
        let t2 = c2 * 3784;
        let a0 = t0 + t2;
        let a1 = t0 - t2;
        let b0 = c1 * 5249 + c3 * 1843;
        let b1 = c1 * 2174 - c3 * 4450;
        tmp[base] = (a0 + b0 + 2048) >> 12;
        tmp[base + 1] = (a1 + b1 + 2048) >> 12;
        tmp[base + 2] = (a1 - b1 + 2048) >> 12;
        tmp[base + 3] = (a0 - b0 + 2048) >> 12;
    }

    // 1D 4-point box-averaged IDCT along columns (Q12 + /8 => >> 15).
    for col in 0..4 {
        let c0 = tmp[col];
        let c1 = tmp[4 + col];
        let c2 = tmp[8 + col];
        let c3 = tmp[12 + col];
        let t0 = c0 * 4096;
        let t2 = c2 * 3784;
        let a0 = t0 + t2;
        let a1 = t0 - t2;
        let b0 = c1 * 5249 + c3 * 1843;
        let b1 = c1 * 2174 - c3 * 4450;
        out[col] = clamp_u8_i64(((a0 + b0 + 16384) >> 15) + 128);
        out[4 + col] = clamp_u8_i64(((a1 + b1 + 16384) >> 15) + 128);
        out[8 + col] = clamp_u8_i64(((a1 - b1 + 16384) >> 15) + 128);
        out[12 + col] = clamp_u8_i64(((a0 - b0 + 16384) >> 15) + 128);
    }

    Some(())
}

// Decode one 8x8 block keeping only the top-left 4x4 coefficients needed for the exact
// 4-pixel box-averaged 2x2 IDCT (`k=0,1,3` in each axis) into `out[4]`.
#[inline(always)]
fn decode_block_2x2(
    br: &mut BitReader<'_>,
    dc_table: &HuffTable,
    ac_table: &HuffTable,
    qt_4x4: &[i32; 16],
    dc_pred: &mut i32,
    out: &mut [u8; 4],
) -> Option<()> {
    let s = u32::from(br.decode_huff(dc_table)?);
    // 8-bit baseline JPEG (ITU-T T.81 Table F.1) permits DC categories 0..=11.
    if s > 11 {
        return None;
    }
    let diff = if s == 0 { 0 } else { br.receive_extend(s) };
    let next_dc = dc_pred.checked_add(diff)?;
    if !(-32_768..=32_767).contains(&next_dc) {
        return None;
    }
    *dc_pred = next_dc;

    let mut c = [0_i64; 16];
    c[0] = i64::from(*dc_pred) * i64::from(qt_4x4[0]);
    let mut has_ac = false;

    let mut k = 1_usize;
    while k < 64 {
        let rs = br.decode_huff(ac_table)?;
        let r = (rs >> 4) as usize;
        let s = u32::from(rs & 0x0F);
        if s == 0 {
            if r == 15 {
                k += 16;
                continue;
            }
            break;
        }
        // 8-bit baseline JPEG (ITU-T T.81 Table F.2) permits AC categories 1..=10.
        if s > 10 {
            return None;
        }
        k += r;
        if k >= 64 {
            return None;
        }
        let dst = ZIGZAG_4X4[k];
        if dst != 255 {
            let val = br.receive_extend(s);
            c[dst as usize] = i64::from(val) * i64::from(qt_4x4[dst as usize]);
            has_ac = true;
        } else {
            br.skip_bits(s);
        }
        k += 1;
    }

    if !has_ac {
        let px = clamp_u8_i64(((c[0] + 4) >> 3) + 128);
        out.fill(px);
        return Some(());
    }

    // Row 0, 1, 3 only (row 2 has weight 0 in 4-pixel average).
    let row_2pt = |base: usize| -> (i64, i64) {
        let t0 = c[base] * 4096;
        let b = c[base + 1] * 3711 - c[base + 3] * 1303;
        ((t0 + b + 2048) >> 12, (t0 - b + 2048) >> 12)
    };
    let (r0l, r0r) = row_2pt(0);
    let (r1l, r1r) = row_2pt(4);
    let (r3l, r3r) = row_2pt(12);

    let t0l = r0l * 4096;
    let bl = r1l * 3711 - r3l * 1303;
    out[0] = clamp_u8_i64(((t0l + bl + 16384) >> 15) + 128);
    out[2] = clamp_u8_i64(((t0l - bl + 16384) >> 15) + 128);

    let t0r = r0r * 4096;
    let br_v = r1r * 3711 - r3r * 1303;
    out[1] = clamp_u8_i64(((t0r + br_v + 16384) >> 15) + 128);
    out[3] = clamp_u8_i64(((t0r - br_v + 16384) >> 15) + 128);

    Some(())
}

#[inline(always)]
fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = i32::from(y);
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    let r = clamp_u8(y + ((91881 * cr + 32768) >> 16));
    let g = clamp_u8(y - ((22554 * cb + 46802 * cr + 32768) >> 16));
    let b = clamp_u8(y + ((116130 * cb + 32768) >> 16));
    [r, g, b]
}

#[inline(always)]
fn ycck_to_cmyk(y: u8, cb: u8, cr: u8, k: u8) -> [u8; 4] {
    let yf = f32::from(y);
    let cbf = f32::from(cb);
    let crf = f32::from(cr);
    [
        (434.456 - yf - 1.402 * crf) as u8,
        (119.541 - yf + 0.344 * cbf + 0.714 * crf) as u8,
        (481.816 - yf - 1.772 * cbf) as u8,
        k,
    ]
}

pub(crate) fn decode(
    data: &[u8],
    image_params: &ImageDecodeParams,
    target_dimension: (u32, u32),
    input_color_space: ColorSpace,
    out_colorspace: ColorSpace,
) -> Option<FilterResult<'static>> {
    let (tw, th) = target_dimension;
    if tw == 0 || th == 0 || image_params.is_indexed {
        return None;
    }

    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }

    let mut qtables = [[0_i32; 16]; 4];
    let mut qt_defined = [false; 4];
    let mut dc_tables: [HuffTable; 4] = Default::default();
    let mut ac_tables: [HuffTable; 4] = Default::default();
    let mut width = 0_u32;
    let mut height = 0_u32;
    let mut num_comp = 0_usize;
    let mut comps = [CompSpec::default(); 4];
    let mut restart_interval = 0_u32;

    let mut pos = 2_usize;
    let scan_start: usize;

    loop {
        if pos >= data.len() {
            return None;
        }
        while pos < data.len() && data[pos] != 0xFF {
            pos += 1;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            return None;
        }
        let marker = data[pos];
        pos += 1;

        match marker {
            0x01 | 0xD0..=0xD8 => continue,
            0xD9 => return None,
            0xDB => {
                // DQT
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                let end = pos.checked_add(seg_len)?;
                if end > data.len() || seg_len < 2 {
                    return None;
                }
                let mut p = pos + 2;
                while p < end {
                    let pq_tq = data[p];
                    p += 1;
                    let prec = pq_tq >> 4;
                    let id = (pq_tq & 0x0F) as usize;
                    if id >= 4 || prec != 0 || p + 64 > end {
                        return None;
                    }
                    let mut qt = [0_i32; 16];
                    for k in 0..64 {
                        let dst = ZIGZAG_4X4[k];
                        if dst != 255 {
                            qt[dst as usize] = i32::from(data[p + k]);
                        }
                    }
                    qtables[id] = qt;
                    qt_defined[id] = true;
                    p += 64;
                }
                pos = end;
            }
            0xC4 => {
                // DHT
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                let end = pos.checked_add(seg_len)?;
                if end > data.len() || seg_len < 2 {
                    return None;
                }
                let mut p = pos + 2;
                while p < end {
                    let tc_th = data[p];
                    p += 1;
                    let class = tc_th >> 4;
                    let id = (tc_th & 0x0F) as usize;
                    if id >= 4 || class > 1 || p + 16 > end {
                        return None;
                    }
                    let bits: [u8; 16] = data[p..p + 16].try_into().ok()?;
                    p += 16;
                    let total: usize = bits.iter().map(|&b| b as usize).sum();
                    if p + total > end {
                        return None;
                    }
                    let vals = &data[p..p + total];
                    p += total;
                    if class == 0 {
                        dc_tables[id].build(&bits, vals)?;
                    } else {
                        ac_tables[id].build(&bits, vals)?;
                    }
                }
                pos = end;
            }
            0xDD => {
                // DRI
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                if seg_len != 4 || pos + 4 > data.len() {
                    return None;
                }
                restart_interval = u32::from(u16::from_be_bytes([data[pos + 2], data[pos + 3]]));
                pos += seg_len;
            }
            0xC0 => {
                // SOF0 (Baseline DCT only)
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                let end = pos.checked_add(seg_len)?;
                if end > data.len() || seg_len < 8 {
                    return None;
                }
                let prec = data[pos + 2];
                if prec != 8 {
                    return None;
                }
                height = u32::from(u16::from_be_bytes([data[pos + 3], data[pos + 4]]));
                width = u32::from(u16::from_be_bytes([data[pos + 5], data[pos + 6]]));
                num_comp = data[pos + 7] as usize;
                if !matches!(num_comp, 1 | 3 | 4) || width == 0 || height == 0 {
                    return None;
                }
                if let Some(expected) = image_params.num_components
                    && usize::from(expected) != num_comp
                {
                    return None;
                }
                if pos + 8 + num_comp * 3 > end {
                    return None;
                }
                for (i, comp) in comps.iter_mut().enumerate().take(num_comp) {
                    let base = pos + 8 + i * 3;
                    let id = data[base];
                    let hv = data[base + 1];
                    let qt = data[base + 2];
                    let h = hv >> 4;
                    let v = hv & 0x0F;
                    let valid_hv = if num_comp == 1 {
                        (1..=4).contains(&h) && (1..=4).contains(&v)
                    } else {
                        matches!(h, 1 | 2) && matches!(v, 1 | 2)
                    };
                    if qt >= 4 || !valid_hv {
                        return None;
                    }
                    *comp = CompSpec {
                        id,
                        h_samp: h,
                        v_samp: v,
                        qt_id: qt,
                        dc_id: 0,
                        ac_id: 0,
                    };
                }
                pos = end;
            }
            0xC1..=0xC3 | 0xC5..=0xCF => {
                // Progressive / lossless / arithmetic / hierarchical -> fall back to zune-jpeg.
                return None;
            }
            0xDA => {
                // SOS
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                let end = pos.checked_add(seg_len)?;
                if end > data.len() || seg_len < 6 {
                    return None;
                }
                let ns = data[pos + 2] as usize;
                if ns != num_comp || seg_len != 6 + ns * 2 {
                    return None;
                }
                for i in 0..ns {
                    let cid = data[pos + 3 + i * 2];
                    let td_ta = data[pos + 4 + i * 2];
                    let dc = td_ta >> 4;
                    let ac = td_ta & 0x0F;
                    if dc >= 4 || ac >= 4 || comps[i].id != cid {
                        return None;
                    }
                    comps[i].dc_id = dc;
                    comps[i].ac_id = ac;
                }
                let ss = data[pos + 3 + ns * 2];
                let se = data[pos + 4 + ns * 2];
                let ah_al = data[pos + 5 + ns * 2];
                if ss != 0 || se != 63 || ah_al != 0 {
                    return None;
                }
                scan_start = end;
                break;
            }
            _ => {
                let seg_len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
                let end = pos.checked_add(seg_len)?;
                if end > data.len() || seg_len < 2 {
                    return None;
                }
                pos = end;
            }
        }
    }

    if width == 0 || height == 0 || num_comp == 0 {
        return None;
    }

    // Decide reduced scale from actual SOF0 dimensions, not the PDF dictionary
    // (which may overstate dimensions, e.g. issue494).
    if u64::from(width) * u64::from(height) < 1_000_000 {
        return None;
    }
    let scale_div: u32 = if width >= tw.saturating_mul(6) && height >= th.saturating_mul(6) {
        4
    } else if width >= tw.saturating_mul(3) && height >= th.saturating_mul(3) {
        2
    } else {
        return None;
    };

    // Per ITU-T T.81 A.2.2, a non-interleaved scan (Ns == 1) always encodes 1 8x8 block
    // per MCU regardless of the component's SOF0 sampling factors.
    if num_comp == 1 {
        comps[0].h_samp = 1;
        comps[0].v_samp = 1;
    }

    // Validate tables exist.
    for c in &comps[..num_comp] {
        if !qt_defined[c.qt_id as usize]
            || !dc_tables[c.dc_id as usize].defined
            || !ac_tables[c.ac_id as usize].defined
        {
            return None;
        }
    }

    // Validate sampling configurations.
    let h_max = comps[..num_comp].iter().map(|c| c.h_samp).max()? as usize;
    let v_max = comps[..num_comp].iter().map(|c| c.v_samp).max()? as usize;
    for c in &comps[..num_comp] {
        if !h_max.is_multiple_of(c.h_samp as usize) || !v_max.is_multiple_of(c.v_samp as usize) {
            return None;
        }
    }

    // Follow the exact colour-space decision made by `dct.rs` + `zune-jpeg`.
    let (out_cs, convert_ycbcr, convert_ycck) = match (num_comp, input_color_space, out_colorspace)
    {
        (1, ColorSpace::Luma, ColorSpace::Luma) => (ImageColorSpace::Gray, false, false),
        (3, ColorSpace::YCbCr, ColorSpace::RGB) => (ImageColorSpace::Rgb, true, false),
        (3, _, ColorSpace::RGB | ColorSpace::YCbCr) => (ImageColorSpace::Rgb, false, false),
        (4, _, ColorSpace::CMYK) => (ImageColorSpace::Cmyk, false, false),
        (4, _, ColorSpace::YCCK) => (ImageColorSpace::Cmyk, false, true),
        _ => return None,
    };

    let block_out = (8 / scale_div) as usize; // 4 for 1/2-scale, 2 for 1/4-scale
    let mcu_w = h_max * 8;
    let mcu_h = v_max * 8;
    let mcus_x = (width as usize).div_ceil(mcu_w);
    let mcus_y = (height as usize).div_ceil(mcu_h);

    let out_w = (width as usize).div_ceil(scale_div as usize);
    let out_h = (height as usize).div_ceil(scale_div as usize);
    let mcu_out_w = h_max * block_out;
    let mcu_out_h = v_max * block_out;

    let mut out = vec![0_u8; out_w * out_h * num_comp];

    // Parallel path for baseline JPEGs with restart markers (`DRI > 0`) aligned to MCU rows.
    #[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
    if restart_interval > 0
        && (restart_interval as usize).is_multiple_of(mcus_x)
        && mcus_x * mcus_y >= 1_024
    {
        let ri = restart_interval as usize;
        let rows_per_iv = ri / mcus_x;
        let expected_intervals = mcus_y.div_ceil(rows_per_iv);
        if expected_intervals >= 2
            && let Some(starts) = find_restart_intervals(data, scan_start, expected_intervals)
        {
            use rayon::prelude::*;
            let out_rows_per_iv = rows_per_iv * mcu_out_h;
            let chunk_bytes = out_rows_per_iv * out_w * num_comp;
            let ok = out.par_chunks_mut(chunk_bytes).enumerate().try_for_each(
                |(iv_idx, out_chunk)| -> Option<()> {
                    let my_start = iv_idx * rows_per_iv;
                    let my_end = (my_start + rows_per_iv).min(mcus_y);
                    let mut br = BitReader::new(data, starts[iv_idx]);
                    let mut dc_preds = [0_i32; 4];
                    let mut comp_bufs = [[0_u8; 64]; 4];
                    let mut blk4 = [0_u8; 16];
                    let mut blk2 = [0_u8; 4];
                    let chunk_h = out_chunk.len() / (out_w * num_comp);

                    for my in my_start..my_end {
                        let local_y = (my - my_start) * mcu_out_h;
                        let rows_in_mcu = mcu_out_h.min(chunk_h - local_y);
                        for mx in 0..mcus_x {
                            for ci in 0..num_comp {
                                let c = comps[ci];
                                let ch = c.h_samp as usize;
                                let cv = c.v_samp as usize;
                                let plane_w = ch * block_out;
                                let dc_t = &dc_tables[c.dc_id as usize];
                                let ac_t = &ac_tables[c.ac_id as usize];
                                let qt = &qtables[c.qt_id as usize];

                                for by in 0..cv {
                                    for bx in 0..ch {
                                        if scale_div == 2 {
                                            decode_block_4x4(
                                                &mut br,
                                                dc_t,
                                                ac_t,
                                                qt,
                                                &mut dc_preds[ci],
                                                &mut blk4,
                                            )?;
                                            for r in 0..4 {
                                                let dst_off = (by * 4 + r) * plane_w + bx * 4;
                                                comp_bufs[ci][dst_off..dst_off + 4]
                                                    .copy_from_slice(&blk4[r * 4..r * 4 + 4]);
                                            }
                                        } else {
                                            decode_block_2x2(
                                                &mut br,
                                                dc_t,
                                                ac_t,
                                                qt,
                                                &mut dc_preds[ci],
                                                &mut blk2,
                                            )?;
                                            for r in 0..2 {
                                                let dst_off = (by * 2 + r) * plane_w + bx * 2;
                                                comp_bufs[ci][dst_off..dst_off + 2]
                                                    .copy_from_slice(&blk2[r * 2..r * 2 + 2]);
                                            }
                                        }
                                    }
                                }
                            }

                            let base_x = mx * mcu_out_w;
                            let cols_in_mcu = mcu_out_w.min(out_w - base_x);
                            write_mcu_pixels(
                                out_chunk,
                                out_w,
                                local_y,
                                base_x,
                                rows_in_mcu,
                                cols_in_mcu,
                                num_comp,
                                &comps,
                                &comp_bufs,
                                h_max,
                                v_max,
                                block_out,
                                mcu_out_w,
                                convert_ycbcr,
                                convert_ycck,
                            );
                        }
                    }
                    Some(())
                },
            );
            if ok.is_some() {
                return Some(FilterResult {
                    data: Cow::Owned(out),
                    image_data: Some(ImageData {
                        alpha: None,
                        color_space: Some(out_cs),
                        bits_per_component: 8,
                        width: out_w as u32,
                        height: out_h as u32,
                    }),
                });
            }
            out.fill(0);
        }
    }

    let mut br = BitReader::new(data, scan_start);
    let mut dc_preds = [0_i32; 4];
    let mut mcu_count = 0_u32;

    // Scratch buffers for one MCU's decoded component planes (max 2x2 * 4x4 = 64 bytes per comp).
    let mut comp_bufs = [[0_u8; 64]; 4];
    let mut blk4 = [0_u8; 16];
    let mut blk2 = [0_u8; 4];

    for my in 0..mcus_y {
        let base_y = my * mcu_out_h;
        let rows_in_mcu = mcu_out_h.min(out_h - base_y);

        for mx in 0..mcus_x {
            if restart_interval > 0 && mcu_count > 0 && mcu_count.is_multiple_of(restart_interval) {
                br.consume_restart()?;
                dc_preds = [0; 4];
            }
            mcu_count += 1;

            for ci in 0..num_comp {
                let c = comps[ci];
                let ch = c.h_samp as usize;
                let cv = c.v_samp as usize;
                let plane_w = ch * block_out;
                let dc_t = &dc_tables[c.dc_id as usize];
                let ac_t = &ac_tables[c.ac_id as usize];
                let qt = &qtables[c.qt_id as usize];

                for by in 0..cv {
                    for bx in 0..ch {
                        if scale_div == 2 {
                            decode_block_4x4(
                                &mut br,
                                dc_t,
                                ac_t,
                                qt,
                                &mut dc_preds[ci],
                                &mut blk4,
                            )?;
                            for r in 0..4 {
                                let dst_off = (by * 4 + r) * plane_w + bx * 4;
                                comp_bufs[ci][dst_off..dst_off + 4]
                                    .copy_from_slice(&blk4[r * 4..r * 4 + 4]);
                            }
                        } else {
                            decode_block_2x2(
                                &mut br,
                                dc_t,
                                ac_t,
                                qt,
                                &mut dc_preds[ci],
                                &mut blk2,
                            )?;
                            for r in 0..2 {
                                let dst_off = (by * 2 + r) * plane_w + bx * 2;
                                comp_bufs[ci][dst_off..dst_off + 2]
                                    .copy_from_slice(&blk2[r * 2..r * 2 + 2]);
                            }
                        }
                    }
                }
            }

            let base_x = mx * mcu_out_w;
            let cols_in_mcu = mcu_out_w.min(out_w - base_x);
            write_mcu_pixels(
                &mut out,
                out_w,
                base_y,
                base_x,
                rows_in_mcu,
                cols_in_mcu,
                num_comp,
                &comps,
                &comp_bufs,
                h_max,
                v_max,
                block_out,
                mcu_out_w,
                convert_ycbcr,
                convert_ycck,
            );
        }
    }

    Some(FilterResult {
        data: Cow::Owned(out),
        image_data: Some(ImageData {
            alpha: None,
            color_space: Some(out_cs),
            bits_per_component: 8,
            width: out_w as u32,
            height: out_h as u32,
        }),
    })
}

#[cfg(all(feature = "parallel", not(target_arch = "wasm32")))]
fn find_restart_intervals(data: &[u8], scan_start: usize, expected: usize) -> Option<Vec<usize>> {
    let mut starts = Vec::with_capacity(expected);
    starts.push(scan_start);
    let mut pos = scan_start;
    let mut expected_rst = 0_u8;

    while pos < data.len() {
        #[cfg(feature = "unsafe")]
        let next_ff = memchr::memchr(0xFF, &data[pos..]).map(|off| pos + off);
        #[cfg(not(feature = "unsafe"))]
        let next_ff = data[pos..]
            .iter()
            .position(|&b| b == 0xFF)
            .map(|off| pos + off);

        let Some(mut i) = next_ff else {
            break;
        };
        while i < data.len() && data[i] == 0xFF {
            i += 1;
        }
        if i >= data.len() {
            break;
        }
        let marker = data[i];
        i += 1;
        if marker == 0x00 {
            pos = i;
            continue;
        }
        if (0xD0..=0xD7).contains(&marker) {
            if (marker - 0xD0) != expected_rst {
                return None;
            }
            expected_rst = (expected_rst + 1) & 7;
            starts.push(i);
            if starts.len() > expected {
                return None;
            }
            pos = i;
        } else {
            // EOI (0xD9) or another marker ends the entropy-coded scan.
            break;
        }
    }

    if starts.len() == expected {
        Some(starts)
    } else {
        None
    }
}

#[inline(always)]
fn write_mcu_pixels(
    out: &mut [u8],
    out_w: usize,
    base_y: usize,
    base_x: usize,
    rows_in_mcu: usize,
    cols_in_mcu: usize,
    num_comp: usize,
    comps: &[CompSpec; 4],
    comp_bufs: &[[u8; 64]; 4],
    h_max: usize,
    v_max: usize,
    block_out: usize,
    mcu_out_w: usize,
    convert_ycbcr: bool,
    convert_ycck: bool,
) {
    match num_comp {
        1 => {
            for y in 0..rows_in_mcu {
                let dst_off = (base_y + y) * out_w + base_x;
                let src_off = y * mcu_out_w;
                out[dst_off..dst_off + cols_in_mcu]
                    .copy_from_slice(&comp_bufs[0][src_off..src_off + cols_in_mcu]);
            }
        }
        3 => {
            let h0 = comps[0].h_samp as usize;
            let v0 = comps[0].v_samp as usize;
            let h1 = comps[1].h_samp as usize;
            let v1 = comps[1].v_samp as usize;
            let h2 = comps[2].h_samp as usize;
            let v2 = comps[2].v_samp as usize;
            let sx0 = (h_max / h0).trailing_zeros();
            let sy0 = (v_max / v0).trailing_zeros();
            let sx1 = (h_max / h1).trailing_zeros();
            let sy1 = (v_max / v1).trailing_zeros();
            let sx2 = (h_max / h2).trailing_zeros();
            let sy2 = (v_max / v2).trailing_zeros();
            let w0 = h0 * block_out;
            let w1 = h1 * block_out;
            let w2 = h2 * block_out;

            for y in 0..rows_in_mcu {
                let row0 = (y >> sy0) * w0;
                let row1 = (y >> sy1) * w1;
                let row2 = (y >> sy2) * w2;
                let mut dst = ((base_y + y) * out_w + base_x) * 3;
                if convert_ycbcr {
                    for x in 0..cols_in_mcu {
                        let rgb = ycbcr_to_rgb(
                            comp_bufs[0][row0 + (x >> sx0)],
                            comp_bufs[1][row1 + (x >> sx1)],
                            comp_bufs[2][row2 + (x >> sx2)],
                        );
                        out[dst] = rgb[0];
                        out[dst + 1] = rgb[1];
                        out[dst + 2] = rgb[2];
                        dst += 3;
                    }
                } else {
                    for x in 0..cols_in_mcu {
                        out[dst] = comp_bufs[0][row0 + (x >> sx0)];
                        out[dst + 1] = comp_bufs[1][row1 + (x >> sx1)];
                        out[dst + 2] = comp_bufs[2][row2 + (x >> sx2)];
                        dst += 3;
                    }
                }
            }
        }
        4 => {
            let sx: [u32; 4] =
                core::array::from_fn(|i| (h_max / comps[i].h_samp as usize).trailing_zeros());
            let sy: [u32; 4] =
                core::array::from_fn(|i| (v_max / comps[i].v_samp as usize).trailing_zeros());
            let cw: [usize; 4] = core::array::from_fn(|i| comps[i].h_samp as usize * block_out);

            for y in 0..rows_in_mcu {
                let r0 = (y >> sy[0]) * cw[0];
                let r1 = (y >> sy[1]) * cw[1];
                let r2 = (y >> sy[2]) * cw[2];
                let r3 = (y >> sy[3]) * cw[3];
                let mut dst = ((base_y + y) * out_w + base_x) * 4;
                if convert_ycck {
                    for x in 0..cols_in_mcu {
                        let cmyk = ycck_to_cmyk(
                            comp_bufs[0][r0 + (x >> sx[0])],
                            comp_bufs[1][r1 + (x >> sx[1])],
                            comp_bufs[2][r2 + (x >> sx[2])],
                            comp_bufs[3][r3 + (x >> sx[3])],
                        );
                        out[dst..dst + 4].copy_from_slice(&cmyk);
                        dst += 4;
                    }
                } else {
                    for x in 0..cols_in_mcu {
                        out[dst] = comp_bufs[0][r0 + (x >> sx[0])];
                        out[dst + 1] = comp_bufs[1][r1 + (x >> sx[1])];
                        out[dst + 2] = comp_bufs[2][r2 + (x >> sx[2])];
                        out[dst + 3] = comp_bufs[3][r3 + (x >> sx[3])];
                        dst += 4;
                    }
                }
            }
        }
        _ => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::{BitReader, HuffTable, decode_block_2x2, decode_block_4x4};

    #[test]
    fn oversubscribed_huffman_table_rejected() {
        let mut table = HuffTable::default();
        // Length-1 codes only have 2 slots (`0` and `1`); 3 symbols oversubscribe `fast`.
        let mut bits = [0_u8; 16];
        bits[0] = 3;
        assert!(table.build(&bits, &[0, 1, 2]).is_none());

        // 1 code of length 1 + 3 codes of length 2 overflows the 4-slot code space.
        let mut bits2 = [0_u8; 16];
        bits2[0] = 1;
        bits2[1] = 3;
        assert!(table.build(&bits2, &[0, 1, 2, 3]).is_none());

        // Oversubscription at length 10 (edge of `FAST_BITS`) also fails cleanly.
        let mut bits10 = [0_u8; 16];
        bits10[0] = 2;
        bits10[9] = 1;
        assert!(table.build(&bits10, &[0, 1, 2]).is_none());
    }

    #[test]
    fn reduced_idct_handles_large_coefficients_and_rejects_out_of_range() {
        // DC table: 0 -> s=0 (1 bit), 10 -> s=1 (2 bits), 110 -> s=12 (3 bits, invalid for 8-bit).
        let mut dc_table = HuffTable::default();
        let mut dc_bits = [0_u8; 16];
        dc_bits[0] = 1;
        dc_bits[1] = 1;
        dc_bits[2] = 1;
        assert!(dc_table.build(&dc_bits, &[0, 1, 12]).is_some());

        // AC table: 0 -> 0x00 EOB (1 bit), 10 -> 0x0A (2 bits), 110 -> 0x0B (3 bits, invalid).
        let mut ac_table = HuffTable::default();
        let mut ac_bits = [0_u8; 16];
        ac_bits[0] = 1;
        ac_bits[1] = 1;
        ac_bits[2] = 1;
        assert!(ac_table.build(&ac_bits, &[0x00, 0x0A, 0x0B]).is_some());

        let qt_max = [255_i32; 16];

        // 1) Extreme valid-category DC + AC with max quantizer: previously overflowed i32.
        // Bitstream: DC `0` (s=0), AC `10` (s=10) + 10 ones (`1111111111` -> +1023), EOB `0`.
        // Bits: 0_10_11111_11111_0_00 = 0b0101_1111, 0b1111_1000 = 0x5F, 0xF8.
        let extreme_bits = [0x5F_u8, 0xF8, 0x00, 0x00];
        let mut out4 = [0_u8; 16];
        let mut dc_pred = 32_767_i32;
        let mut br4 = BitReader::new(&extreme_bits, 0);
        assert!(
            decode_block_4x4(
                &mut br4,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out4
            )
            .is_some()
        );

        let mut out2 = [0_u8; 4];
        let mut dc_pred = 32_767_i32;
        let mut br2 = BitReader::new(&extreme_bits, 0);
        assert!(
            decode_block_2x2(
                &mut br2,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out2
            )
            .is_some()
        );

        // 2) DC predictor stepping out of [-32768, 32767] fails decode.
        // Bits: DC `10` (s=1) + `1` (diff = +1), EOB `0` => 0b1010_0000 = 0xA0.
        let dc_overflow_bits = [0xA0_u8, 0x00];
        let mut dc_pred = 32_767_i32;
        let mut br4 = BitReader::new(&dc_overflow_bits, 0);
        assert!(
            decode_block_4x4(
                &mut br4,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out4
            )
            .is_none()
        );
        let mut dc_pred = 32_767_i32;
        let mut br2 = BitReader::new(&dc_overflow_bits, 0);
        assert!(
            decode_block_2x2(
                &mut br2,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out2
            )
            .is_none()
        );

        // 3) Invalid baseline DC category (s = 12) fails decode: bits `110...` = 0xC0.
        let bad_dc_cat = [0xC0_u8, 0x00];
        let mut dc_pred = 0;
        let mut br4 = BitReader::new(&bad_dc_cat, 0);
        assert!(
            decode_block_4x4(
                &mut br4,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out4
            )
            .is_none()
        );
        let mut dc_pred = 0;
        let mut br2 = BitReader::new(&bad_dc_cat, 0);
        assert!(
            decode_block_2x2(
                &mut br2,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out2
            )
            .is_none()
        );

        // 4) Invalid baseline AC category (s = 11) fails decode: DC `0` + AC `110` = 0b0110_0000 = 0x60.
        let bad_ac_cat = [0x60_u8, 0x00];
        let mut dc_pred = 0;
        let mut br4 = BitReader::new(&bad_ac_cat, 0);
        assert!(
            decode_block_4x4(
                &mut br4,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out4
            )
            .is_none()
        );
        let mut dc_pred = 0;
        let mut br2 = BitReader::new(&bad_ac_cat, 0);
        assert!(
            decode_block_2x2(
                &mut br2,
                &dc_table,
                &ac_table,
                &qt_max,
                &mut dc_pred,
                &mut out2
            )
            .is_none()
        );
    }

    #[test]
    fn jfif_rgb_component_ids_reduced_matches_full_decode() {
        use crate::filter::dct;
        use crate::object::Dict;
        use crate::object::stream::ImageDecodeParams;
        use alloc::vec::Vec;

        // 1200x1200 (>= 1M px) baseline 3-component JPEG with JFIF APP0, no Adobe APP14,
        // and component IDs 'R','G','B'. First MCU sets R=+4 (192), G=-4 (64), B=-4 (64).
        let (width, height): (u16, u16) = (1200, 1200);
        let mut jpeg = Vec::new();
        // SOI
        jpeg.extend_from_slice(&[0xFF, 0xD8]);
        // APP0 JFIF
        jpeg.extend_from_slice(&[
            0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00,
        ]);
        // DQT id 0, 8-bit: DC quant=128 so diff=+4 -> +512/8+128 = 192, diff=-4 -> 64.
        jpeg.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00, 128]);
        jpeg.extend_from_slice(&[1_u8; 63]);
        // SOF0: 8-bit, 3 components with IDs 'R','G','B' and 1x1 sampling.
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 17, 8]);
        jpeg.extend_from_slice(&height.to_be_bytes());
        jpeg.extend_from_slice(&width.to_be_bytes());
        jpeg.extend_from_slice(&[3, b'R', 0x11, 0, b'G', 0x11, 0, b'B', 0x11, 0]);
        // DHT DC table 0: `0` -> cat 0 (diff=0), `10` -> cat 3 (3 value bits).
        jpeg.extend_from_slice(&[0xFF, 0xC4, 0x00, 21, 0x00]);
        jpeg.extend_from_slice(&[1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3]);
        // DHT AC table 0: `0` -> EOB (0x00).
        jpeg.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, 0x10]);
        jpeg.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        // SOS: components 'R', 'G', 'B' using table 0.
        jpeg.extend_from_slice(&[
            0xFF, 0xDA, 0x00, 12, 3, b'R', 0x00, b'G', 0x00, b'B', 0x00, 0, 63, 0,
        ]);

        // Bitstream: MCU 0 has R: DC cat3 +4 (10_100) + EOB (0), G: cat3 -4 (10_011) + EOB (0),
        // B: cat3 -4 (10_011) + EOB (0) = 18 bits = 101000_100110_100110 = 0xA2, 0x69, 0b10_000000.
        // Remaining (150*150 - 1) MCUs are all DC=0 (`0`) + EOB (`0`) = 6 zero bits per MCU.
        let total_mcus = (usize::from(width) / 8) * (usize::from(height) / 8);
        let total_bits = 18 + (total_mcus - 1) * 6;
        let total_bytes = total_bits.div_ceil(8);
        let mut scan = vec![0_u8; total_bytes];
        scan[0] = 0b1010_0010;
        scan[1] = 0b0110_1001;
        scan[2] = 0b1000_0000;
        jpeg.extend_from_slice(&scan);
        // EOI
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let dict = Dict::default();
        let full_params = ImageDecodeParams {
            is_indexed: false,
            bpc: Some(8),
            num_components: Some(3),
            width: u32::from(width),
            height: u32::from(height),
            target_dimension: None,
        };
        let full = dct::decode(&jpeg, &dict, &full_params).expect("full decode succeeds");
        let full_meta = full.image_data.as_ref().unwrap();
        assert_eq!((full_meta.width, full_meta.height), (1200, 1200));

        let reduced_params = ImageDecodeParams {
            target_dimension: Some((200, 200)),
            ..full_params
        };
        let reduced = dct::decode(&jpeg, &dict, &reduced_params).expect("reduced decode succeeds");
        let red_meta = reduced.image_data.as_ref().unwrap();
        assert_eq!((red_meta.width, red_meta.height), (300, 300));

        assert_eq!(&full.data[0..3], &[192, 64, 64]);
        assert_eq!(
            &reduced.data[0..3],
            &full.data[0..3],
            "reduced path must match full decoder RGB colour space when JFIF + RGB component IDs are present"
        );
    }
}
