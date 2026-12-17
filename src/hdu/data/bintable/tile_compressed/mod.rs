mod dithering;
pub mod pixels;
mod rice;

use dithering::{N_RANDOM, RAND_VALUES};

use crate::hdu::header::extension::bintable::{BinTable, TileCompressedImage, ZQuantiz};
use crate::hdu::header::Header;

pub trait Keywords {
    type T;

    fn new(header: &Header<BinTable>, config: &TileCompressedImage) -> Self;
}

#[derive(Debug)]
struct TileDesc<K> {
    /// Total number of pixels in the tile
    pub n_pixels: u64,
    /// Number of pixels remaining to return
    pub remaining_pixels: u64,
    /// Optional keywords relative to the parsing of floats
    pub keywords: K,
}

impl<K> TileDesc<K>
where
    K: Keywords,
{
    fn new(header: &Header<BinTable>, config: &TileCompressedImage) -> Self {
        let keywords = K::new(header, config);

        Self {
            keywords,
            n_pixels: 0,
            remaining_pixels: 0,
        }
    }
}

/// Quantized value that `SUBTRACTIVE_DITHER_2` stores for pixels that are exactly
/// zero; it decodes to `0.0` without de-quantization (`ZERO_VALUE` in CFITSIO).
const ZERO_VALUE: i32 = -2147483646;

#[derive(Debug)]
pub struct F32Keywords {
    /// Idx column storing z_scale values for each tile
    z_scale_idx: Option<usize>,
    /// Idx column storing z_zero values for each tile
    z_zero_idx: Option<usize>,
    /// Idx column storing z_blank values for each tile
    z_blank_idx: Option<usize>,

    /// Dither
    z_dither_0: i64,

    /// Current value of ZSCALE field (floating point case)
    scale: f64,
    /// Current value of ZZERO field (floating point case)
    zero: f64,
    /// Current value of ZBLANK (floating point case)
    /// Stores the integer value that evaluates to a floating point NAN
    z_blank: Option<i32>,
    /// Current value of ZBLANK field (float and integer case)
    /// Current quantiz state
    quantiz: Option<Quantiz>,
}

#[derive(Debug)]
pub struct F64Keywords {
    /// Idx column storing z_scale values for each tile
    z_scale_idx: Option<usize>,
    /// Idx column storing z_zero values for each tile
    z_zero_idx: Option<usize>,
    /// Idx column storing z_blank values for each tile
    z_blank_idx: Option<usize>,

    /// Dither
    z_dither_0: i64,

    /// Current value of ZSCALE field (floating point case)
    scale: f64,
    /// Current value of ZZERO field (floating point case)
    zero: f64,
    /// Current value of ZBLANK (floating point case)
    /// Stores the integer value that evaluates to a floating point NAN
    z_blank: Option<i32>,
    /// Current value of ZBLANK field (float and integer case)
    /// Current quantiz state
    quantiz: Option<Quantiz>,
}

impl F64Keywords {
    /// Value of the pixel stored as `value` in the decompressed tile: the bits of an IEEE
    /// float64 when the tile is not quantized, otherwise the quantized integer, which is
    /// restored to the real floating point value. A tile is quantized when the table has
    /// `ZSCALE` or `ZZERO` and the tile is in `COMPRESSED_DATA` (`in_compressed_data`).
    fn unquantize(&mut self, value: i64, in_compressed_data: bool) -> f64 {
        let Some(q) = self.quantiz.as_mut().filter(|_| in_compressed_data) else {
            return f64::from_bits(value as u64);
        };
        // Quantized tiles hold integers of at most 4 bytes
        let value = value as i32;

        // map the NaN if value corresponds to BLANK
        if self.z_blank == Some(value) {
            // Blank pixels use up a random value too.
            if let Quantiz::SubtractiveDither1(seq) | Quantiz::SubtractiveDither2(seq) = q {
                seq.next();
            }
            return f64::NAN;
        }

        let value = match q {
            Quantiz::NoDither => value as f64,
            Quantiz::SubtractiveDither1(seq) => {
                let ri = seq.next() as f64;

                (value as f64) - ri + 0.5
            }
            Quantiz::SubtractiveDither2(seq) => {
                let ri = seq.next() as f64;
                if value == ZERO_VALUE {
                    return 0.0;
                } else {
                    (value as f64) - ri + 0.5
                }
            }
        };

        value.mul_add(self.scale, self.zero)
    }
}

impl F32Keywords {
    /// Value of the pixel stored as `value` in the decompressed tile: the bits of an IEEE
    /// float32 when the tile is not quantized, otherwise the quantized integer, which is
    /// restored to the real floating point value. A tile is quantized when the table has
    /// `ZSCALE` or `ZZERO` and the tile is in `COMPRESSED_DATA` (`in_compressed_data`).
    fn unquantize(&mut self, value: i32, in_compressed_data: bool) -> f32 {
        let Some(q) = self.quantiz.as_mut().filter(|_| in_compressed_data) else {
            return f32::from_bits(value as u32);
        };

        // map the NaN if value corresponds to BLANK
        if self.z_blank == Some(value) {
            // Blank pixels use up a random value too.
            if let Quantiz::SubtractiveDither1(seq) | Quantiz::SubtractiveDither2(seq) = q {
                seq.next();
            }
            return f32::NAN;
        }

        let value = match q {
            Quantiz::NoDither => value as f64,
            Quantiz::SubtractiveDither1(seq) => {
                let ri = seq.next() as f64;

                (value as f64) - ri + 0.5
            }
            Quantiz::SubtractiveDither2(seq) => {
                let ri = seq.next() as f64;
                if value == ZERO_VALUE {
                    return 0.0;
                } else {
                    (value as f64) - ri + 0.5
                }
            }
        };

        value.mul_add(self.scale, self.zero) as f32
    }
}

impl Keywords for F32Keywords {
    type T = f32;

    fn new(header: &Header<BinTable>, config: &TileCompressedImage) -> Self {
        let TileCompressedImage {
            z_dither_0,
            z_quantiz,
            ..
        } = config;

        let ctx = header.get_xtension();
        let z_scale_idx = ctx.find_field_by_ttype("ZSCALE");
        let z_zero_idx = ctx.find_field_by_ttype("ZZERO");

        let mut z_blank = None;
        let z_blank_idx = ctx
            // Check for a field named ZBLANK
            .find_field_by_ttype("ZBLANK")
            .or_else(|| {
                z_blank = header
                    .get_parsed("ZBLANK")
                    // TODO: we should probably propagate errors from here if ZBLANK/BLANK exist but are of a wrong type.
                    .ok();

                None
            });

        // If no ZBLANK colum has been found then check the header keywords (ZBLANK for float, BLANK for integer)
        let quantiz = if z_scale_idx.is_none() && z_zero_idx.is_none() {
            None
        } else {
            match z_quantiz {
                // Default is NO_DITHER when ZQUANTIZ keyword is not found
                Some(ZQuantiz::NoDither) | None => Some(Quantiz::NoDither),
                Some(ZQuantiz::SubtractiveDither1) => {
                    Some(Quantiz::SubtractiveDither1(DitherSequence::default()))
                }
                Some(ZQuantiz::SubtractiveDither2) => {
                    Some(Quantiz::SubtractiveDither2(DitherSequence::default()))
                }
            }
        };

        Self {
            scale: 1.0,
            zero: 0.0,
            z_scale_idx,
            z_zero_idx,
            z_blank_idx,
            z_blank,
            quantiz,
            z_dither_0: z_dither_0.unwrap_or(0),
        }
    }
}

impl Keywords for F64Keywords {
    type T = f64;

    fn new(header: &Header<BinTable>, config: &TileCompressedImage) -> Self {
        let TileCompressedImage {
            z_dither_0,
            z_quantiz,
            ..
        } = config;

        let ctx = header.get_xtension();
        let z_scale_idx = ctx.find_field_by_ttype("ZSCALE");
        let z_zero_idx = ctx.find_field_by_ttype("ZZERO");

        let mut z_blank = None;
        let z_blank_idx = ctx
            // Check for a field named ZBLANK
            .find_field_by_ttype("ZBLANK")
            .or_else(|| {
                z_blank = header
                    .get_parsed("ZBLANK")
                    // TODO: we should probably propagate errors from here if ZBLANK/BLANK exist but are of a wrong type.
                    .ok();

                None
            });

        // If no ZBLANK colum has been found then check the header keywords (ZBLANK for float, BLANK for integer)
        let quantiz = if z_scale_idx.is_none() && z_zero_idx.is_none() {
            None
        } else {
            match z_quantiz {
                // Default is NO_DITHER when ZQUANTIZ keyword is not found
                Some(ZQuantiz::NoDither) | None => Some(Quantiz::NoDither),
                Some(ZQuantiz::SubtractiveDither1) => {
                    Some(Quantiz::SubtractiveDither1(DitherSequence::default()))
                }
                Some(ZQuantiz::SubtractiveDither2) => {
                    Some(Quantiz::SubtractiveDither2(DitherSequence::default()))
                }
            }
        };

        Self {
            scale: 1.0,
            zero: 0.0,
            z_scale_idx,
            z_zero_idx,
            z_blank_idx,
            z_blank,
            quantiz,
            z_dither_0: z_dither_0.unwrap_or(0),
        }
    }
}

#[derive(Debug)]
pub struct U8Keywords {
    _blank: Option<u8>,
}

impl Keywords for U8Keywords {
    type T = u8;

    fn new(header: &Header<BinTable>, _: &TileCompressedImage) -> Self {
        let _blank = header.get_parsed::<Self::T>("BLANK").ok();

        Self { _blank }
    }
}

#[derive(Debug)]
pub struct I16Keywords {
    _blank: Option<i16>,
}

impl Keywords for I16Keywords {
    type T = i16;

    fn new(header: &Header<BinTable>, _: &TileCompressedImage) -> Self {
        let _blank = header.get_parsed::<Self::T>("BLANK").ok();

        Self { _blank }
    }
}

#[derive(Debug)]
pub struct I32Keywords {
    _blank: Option<i32>,
}

impl Keywords for I32Keywords {
    type T = i32;

    fn new(header: &Header<BinTable>, _: &TileCompressedImage) -> Self {
        let _blank = header.get_parsed::<Self::T>("BLANK").ok();

        Self { _blank }
    }
}

#[derive(Debug)]
enum Quantiz {
    NoDither,
    SubtractiveDither1(DitherSequence),
    SubtractiveDither2(DitherSequence),
}

/// Position in the random sequence of the tiled image convention, stepped as
/// CFITSIO's `unquantize_*` routines do.
#[derive(Debug, Clone, Copy, Default)]
struct DitherSequence {
    /// Index of the seed value
    i0: usize,
    /// Index of the next random value
    i1: usize,
}

impl DitherSequence {
    /// Start the sequence of the tile in row `row_idx` (1-based) for `z_dither_0`.
    /// Invalid `z_dither_0` values (outside 1 to 10000) give some start index
    /// rather than a panic.
    fn start(row_idx: usize, z_dither_0: i64) -> Self {
        let i0 = (row_idx as i64)
            .saturating_add(z_dither_0)
            .saturating_sub(2)
            .rem_euclid(N_RANDOM as i64) as usize;
        let i1 = (RAND_VALUES[i0] * 500.0).floor() as usize;
        Self { i0, i1 }
    }

    /// Return the next random value and advance; after the last value move
    /// to the next seed.
    fn next(&mut self) -> f32 {
        let r = RAND_VALUES[self.i1];
        self.i1 += 1;
        if self.i1 == N_RANDOM {
            self.i0 = (self.i0 + 1) % N_RANDOM;
            self.i1 = (RAND_VALUES[self.i0] * 500.0).floor() as usize;
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use crate::hdu::data::bintable::data::BinaryTableData;
    use image::DynamicImage;
    use std::io::{Cursor, Read};
    use test_case::test_case;

    use crate::{hdu::data::bintable::tile_compressed::pixels::Pixels, Fits, HDU};

    /// RICE_1 tile with blank pixels (ZBLANK = -2147483647 next to small values), written
    /// by astropy: undoing the differencing wraps around, as in CFITSIO, and must not
    /// panic with overflow checks on.
    #[test]
    fn test_rice_differences_wrap_around() {
        let bytes = include_bytes!("test_data/rice_f32_dither1_tile128.fits");
        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut n = 0;
        let mut blank = vec![];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::F32(it)) = fits.get_data(&hdu) {
                    for (k, v) in it {
                        n += 1;
                        if v.is_nan() {
                            blank.push(k);
                        }
                    }
                }
            }
        }
        blank.sort_unstable();
        assert_eq!(n, 128 * 128);
        assert_eq!(blank, vec![5, 4000, 9700, 12000]);
    }

    /// One 128 x 128 tile (more pixels than the 10000 random values left after the
    /// seed's start index, so the sequence must move to the next seed) with blank
    /// pixels, written by astropy; expected values are astropy's at selected pixels.
    #[test]
    fn test_subtractive_dither_1_large_tile_and_blanks() {
        let bytes = include_bytes!("test_data/rice_f32_dither1_tile128.fits");
        let expected: &[(usize, f64)] = &[
            (0, 99.67268371582031),
            (1, 95.2547378540039),
            (2, 96.25101470947266),
            (3, 89.85065460205078),
            (4, 110.24799346923828),
            (5, f64::NAN),
            (6, 98.24339294433594),
            (7, 104.0035629272461),
            (8, 102.93968200683594),
            (9, 98.022705078125),
            (10, 106.82434844970703),
            (11, 99.31156921386719),
            (12, 96.93541717529297),
            (13, 95.04527282714844),
            (14, 104.26871490478516),
            (15, 99.03182220458984),
            (4000, f64::NAN),
            (9600, 91.11419677734375),
            (9601, 96.0602798461914),
            (9602, 95.57225036621094),
            (9603, 115.07238006591797),
            (9604, 99.20735168457031),
            (9605, 99.71796417236328),
            (9606, 98.10514831542969),
            (9607, 104.85488891601562),
            (9608, 98.68338775634766),
            (9609, 104.94007110595703),
            (9610, 102.99720764160156),
            (9611, 103.38304901123047),
            (9612, 100.97745513916016),
            (9613, 99.88288879394531),
            (9614, 99.62345886230469),
            (9615, 105.52628326416016),
            (9616, 103.34382629394531),
            (9617, 95.9173355102539),
            (9618, 101.63264465332031),
            (9619, 94.81236267089844),
            (9620, 94.91960144042969),
            (9621, 98.35814666748047),
            (9622, 99.93350219726562),
            (9623, 102.82015228271484),
            (9624, 101.06887817382812),
            (9625, 95.17864227294922),
            (9626, 105.7933120727539),
            (9627, 101.2710952758789),
            (9628, 94.1167984008789),
            (9629, 105.40768432617188),
            (9630, 102.27529907226562),
            (9631, 102.08006286621094),
            (9632, 96.66204071044922),
            (9633, 104.37808227539062),
            (9634, 103.5447769165039),
            (9635, 113.29525756835938),
            (9636, 109.87644958496094),
            (9637, 98.07647705078125),
            (9638, 98.72303009033203),
            (9639, 102.10832977294922),
            (9640, 95.9925765991211),
            (9641, 97.59654235839844),
            (9642, 100.52059936523438),
            (9643, 98.2023696899414),
            (9644, 98.53472137451172),
            (9645, 113.88957977294922),
            (9646, 107.69510650634766),
            (9647, 99.52034759521484),
            (9648, 106.99663543701172),
            (9649, 100.7357406616211),
            (9650, 101.21986389160156),
            (9651, 100.39518737792969),
            (9652, 106.51251983642578),
            (9653, 101.68460845947266),
            (9654, 96.01439666748047),
            (9655, 107.44451141357422),
            (9656, 95.32159423828125),
            (9657, 94.81730651855469),
            (9658, 93.8016357421875),
            (9659, 106.14913940429688),
            (9660, 94.9735336303711),
            (9661, 97.86804962158203),
            (9662, 99.45966339111328),
            (9663, 88.25653076171875),
            (9664, 104.14215087890625),
            (9665, 99.32171630859375),
            (9666, 103.91024017333984),
            (9667, 100.50958251953125),
            (9668, 96.40572357177734),
            (9669, 98.2303695678711),
            (9670, 98.22822570800781),
            (9671, 101.91836547851562),
            (9672, 89.78245544433594),
            (9673, 103.97640991210938),
            (9674, 97.47657775878906),
            (9675, 106.37921905517578),
            (9676, 86.46224975585938),
            (9677, 94.01376342773438),
            (9678, 98.26860046386719),
            (9679, 101.55656433105469),
            (9680, 104.65040588378906),
            (9681, 106.21929168701172),
            (9682, 94.56987762451172),
            (9683, 103.14701843261719),
            (9684, 98.67584228515625),
            (9685, 92.02777862548828),
            (9686, 92.44540405273438),
            (9687, 94.02749633789062),
            (9688, 101.13894653320312),
            (9689, 98.35399627685547),
            (9690, 109.44476318359375),
            (9691, 98.11972045898438),
            (9692, 102.03914642333984),
            (9693, 92.86154174804688),
            (9694, 95.33819580078125),
            (9695, 106.31532287597656),
            (9696, 102.90264892578125),
            (9697, 99.96803283691406),
            (9698, 103.41529846191406),
            (9699, 87.93438720703125),
            (9700, f64::NAN),
            (9701, 104.739990234375),
            (9702, 100.37042999267578),
            (9703, 101.68119049072266),
            (9704, 102.96916198730469),
            (9705, 97.86119842529297),
            (9706, 103.32173156738281),
            (9707, 96.27865600585938),
            (9708, 98.46443176269531),
            (9709, 102.16608428955078),
            (9710, 100.24320220947266),
            (9711, 99.43193054199219),
            (9712, 92.84024810791016),
            (9713, 99.2271499633789),
            (9714, 105.37217712402344),
            (9715, 100.23231506347656),
            (9716, 104.77009582519531),
            (9717, 95.81369018554688),
            (9718, 99.18360900878906),
            (9719, 102.10191345214844),
            (9720, 102.04466247558594),
            (9721, 106.25040435791016),
            (9722, 97.11139678955078),
            (9723, 99.09437561035156),
            (9724, 99.03604888916016),
            (9725, 100.01363372802734),
            (9726, 96.70507049560547),
            (9727, 104.10248565673828),
            (9728, 95.31990051269531),
            (9729, 101.14505767822266),
            (9730, 101.85358428955078),
            (9731, 101.2292251586914),
            (9732, 104.06912994384766),
            (9733, 99.69096374511719),
            (9734, 95.26570129394531),
            (9735, 102.02182006835938),
            (9736, 98.96936798095703),
            (9737, 99.2929916381836),
            (9738, 91.97552490234375),
            (9739, 96.39066314697266),
            (9740, 97.82077026367188),
            (9741, 102.7335433959961),
            (9742, 92.53634643554688),
            (9743, 100.97341918945312),
            (9744, 106.47191619873047),
            (9745, 93.22699737548828),
            (9746, 97.29181671142578),
            (9747, 98.47479248046875),
            (9748, 97.94609832763672),
            (9749, 97.99968719482422),
            (9750, 96.64155578613281),
            (9751, 102.14692687988281),
            (9752, 90.52735900878906),
            (9753, 105.032470703125),
            (9754, 99.85514068603516),
            (9755, 108.96269226074219),
            (9756, 93.70941162109375),
            (9757, 97.40216064453125),
            (9758, 104.50834655761719),
            (9759, 112.29183959960938),
            (12000, f64::NAN),
            (16368, 104.65507507324219),
            (16369, 105.42806243896484),
            (16370, 102.83922576904297),
            (16371, 94.52171325683594),
            (16372, 96.52579498291016),
            (16373, 94.19978332519531),
            (16374, 102.57173156738281),
            (16375, 98.68065643310547),
            (16376, 98.66036224365234),
            (16377, 94.51727294921875),
            (16378, 101.09561157226562),
            (16379, 103.48828125),
            (16380, 105.37934112548828),
            (16381, 91.68470764160156),
            (16382, 104.9977035522461),
            (16383, 100.36307525634766),
        ];
        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut got = vec![0.0_f64; 128 * 128];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::F32(it)) = fits.get_data(&hdu) {
                    for (k, v) in it {
                        got[k] = v as f64;
                    }
                }
            }
        }
        for &(k, e) in expected {
            let g = got[k];
            if e.is_nan() {
                assert!(g.is_nan(), "pixel {}: {} is not NaN", k, g);
            } else {
                assert!((g - e).abs() < 1e-4, "pixel {}: {} != {}", k, g, e);
            }
        }
    }

    /// ZDITHER0 values outside the valid range 1 to 10000 must not panic.
    #[test]
    fn test_dither_sequence_invalid_zdither0() {
        let seq = super::DitherSequence::start(1, 1);
        assert_eq!(seq.i0, 0);
        for z in [0, -5, i64::MIN, i64::MAX] {
            let mut seq = super::DitherSequence::start(1, z);
            assert!(seq.i0 < super::N_RANDOM);
            seq.next();
        }
    }

    /// RICE_1 + SUBTRACTIVE_DITHER_1 with ZDITHER0 = 17, one tile per row, written by
    /// astropy; the expected pixels are what astropy (CFITSIO's algorithm) decodes.
    #[test]
    fn test_subtractive_dither_1_seed() {
        let bytes = include_bytes!("test_data/rice_f32_dither1.fits");
        let expected: [f64; 64] = [
            101.80638122558594,
            104.05672454833984,
            101.50224304199219,
            93.4447250366211,
            104.50840759277344,
            102.1218032836914,
            97.2742691040039,
            103.07234954833984,
            101.65626525878906,
            101.65972137451172,
            100.23953247070312,
            102.6552963256836,
            96.2770004272461,
            99.19253540039062,
            97.36933135986328,
            103.07093811035156,
            100.82521057128906,
            99.07962799072266,
            96.33934783935547,
            98.24386596679688,
            100.46733093261719,
            98.84149932861328,
            106.55209350585938,
            105.82272338867188,
            86.10029602050781,
            90.46937561035156,
            99.8892593383789,
            98.23343658447266,
            100.7097396850586,
            100.47987365722656,
            111.308837890625,
            94.44696044921875,
            98.6216812133789,
            109.9437026977539,
            103.4891128540039,
            103.55318450927734,
            97.62886810302734,
            91.93013000488281,
            100.5664291381836,
            100.76722717285156,
            94.13801574707031,
            96.35528564453125,
            99.45612335205078,
            95.0075454711914,
            99.19428253173828,
            100.33955383300781,
            99.88478088378906,
            97.55081939697266,
            102.99677276611328,
            104.54816436767578,
            101.46593475341797,
            95.89204406738281,
            103.86332702636719,
            97.66507720947266,
            104.12580871582031,
            94.80846405029297,
            104.38273620605469,
            99.85880279541016,
            93.79743194580078,
            98.56415557861328,
            100.29505920410156,
            101.26229095458984,
            95.0516586303711,
            94.7912368774414,
        ];
        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut got = vec![f64::NAN; 64];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::F32(it)) = fits.get_data(&hdu) {
                    for (k, v) in it {
                        got[k] = v as f64;
                    }
                }
            }
        }
        for (k, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
            assert!((g - e).abs() < 1e-4, "pixel {}: {} != {}", k, g, e);
        }
    }

    /// RICE_1 + SUBTRACTIVE_DITHER_2 with ZDITHER0 = 17, ZSCALE = 0.01 and one tile per
    /// row, written by astropy from an image with four pixels that are exactly zero.
    /// Those decode to exactly 0.0, without `ZSCALE` and `ZZERO`, and the others to what
    /// astropy decodes:
    ///
    /// ```python
    /// rng = np.random.default_rng(42)
    /// img = (100.0 + 5.0 * rng.standard_normal((8, 8))).astype(np.float32)
    /// for y, x in [(0, 0), (2, 5), (4, 3), (7, 7)]:
    ///     img[y, x] = 0.0
    /// hdu = fits.CompImageHDU(img, compression_type="RICE_1", tile_shape=(1, 8),
    ///                         quantize_level=-0.01, quantize_method=2, dither_seed=17)
    /// fits.HDUList([fits.PrimaryHDU(), hdu]).writeto("rice_f32_dither2_zeros.fits")
    /// ```
    #[test]
    fn test_subtractive_dither_2_zeros() {
        let bytes = include_bytes!("test_data/rice_f32_dither2_zeros.fits");
        let expected: [f64; 64] = [
            0.0,
            94.80220794677734,
            103.75421142578125,
            104.70130157470703,
            90.24246215820312,
            93.48828125,
            100.63823699951172,
            98.41986083984375,
            99.91394805908203,
            95.73320770263672,
            104.39634704589844,
            103.88806915283203,
            100.33174896240234,
            105.63174438476562,
            102.33918762207031,
            95.70470428466797,
            101.83993530273438,
            95.20899200439453,
            104.39682006835938,
            99.7474365234375,
            99.08037567138672,
            0.0,
            106.10867309570312,
            99.23060607910156,
            97.86288452148438,
            98.23600006103516,
            102.66007995605469,
            101.82703399658203,
            102.0657958984375,
            102.15345001220703,
            110.70970916748047,
            97.97088623046875,
            97.4339599609375,
            95.93085479736328,
            103.07923126220703,
            0.0,
            99.43059539794922,
            95.79769897460938,
            95.87630462646484,
            103.25784301757812,
            103.72016906738281,
            102.72024536132812,
            96.66800689697266,
            101.16284942626953,
            100.58805084228516,
            101.09423828125,
            104.35285186767578,
            101.12228393554688,
            103.39688110351562,
            100.33820343017578,
            101.447021484375,
            103.15287017822266,
            92.7122573852539,
            98.4012680053711,
            97.65225219726562,
            96.80168914794922,
            98.62047576904297,
            107.47235870361328,
            95.66834259033203,
            104.84383392333984,
            91.58290100097656,
            98.32386016845703,
            100.80952453613281,
            0.0,
        ];
        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut got = vec![f64::NAN; 64];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::F32(it)) = fits.get_data(&hdu) {
                    for (k, v) in it {
                        got[k] = v as f64;
                    }
                }
            }
        }
        for (k, (&g, &e)) in got.iter().zip(expected.iter()).enumerate() {
            if e == 0.0 {
                assert_eq!(g.to_bits(), 0.0_f64.to_bits(), "pixel {k}: {g} is not 0.0");
            } else {
                assert!((g - e).abs() < 1e-4, "pixel {}: {} != {}", k, g, e);
            }
        }
    }

    /// 8 x 8 float64 image 1e8 + 0.001 * k for k = 0..63, quantized with RICE_1 +
    /// SUBTRACTIVE_DITHER_1, ZDITHER0 = 17, a step of 0.001 and one tile per row, written
    /// by astropy. Every tile is in `COMPRESSED_DATA`. Pixels must keep the precision of
    /// float64 (float32 is 8 apart at 1e8); the expected pixels are what astropy decodes:
    ///
    /// ```python
    /// img = 1e8 + 0.001 * np.arange(64).reshape(8, 8)
    /// hdu = fits.CompImageHDU(img, compression_type="RICE_1", tile_shape=(1, 8),
    ///                         quantize_level=-0.001, quantize_method=1, dither_seed=17)
    /// fits.HDUList([fits.PrimaryHDU(), hdu]).writeto("rice_f64_dither1.fits")
    /// ```
    #[test]
    fn test_f64_subtractive_dither_1() {
        let bytes = include_bytes!("test_data/rice_f64_dither1.fits");
        let expected: [f64; 64] = [
            99999999.99985708,
            100000000.00096561,
            100000000.00216664,
            100000000.00287516,
            100000000.00399098,
            100000000.00457312,
            100000000.00556867,
            100000000.00673097,
            100000000.00778626,
            100000000.00871214,
            100000000.01002595,
            100000000.01119787,
            100000000.01156604,
            100000000.01256561,
            100000000.01431021,
            100000000.0148614,
            100000000.01573895,
            100000000.01664452,
            100000000.01842734,
            100000000.01948906,
            100000000.01978266,
            100000000.02129354,
            100000000.02161217,
            100000000.02280559,
            100000000.02419744,
            100000000.02450883,
            100000000.02591668,
            100000000.02661227,
            100000000.0284885,
            100000000.02925387,
            100000000.02987957,
            100000000.03099787,
            100000000.03214148,
            100000000.03283088,
            100000000.03366819,
            100000000.03536835,
            100000000.03580487,
            100000000.03651516,
            100000000.03837565,
            100000000.03852928,
            100000000.0395163,
            100000000.04052414,
            100000000.04230016,
            100000000.04278421,
            100000000.04430474,
            100000000.04492335,
            100000000.04578447,
            100000000.04672776,
            100000000.0480113,
            100000000.04914327,
            100000000.0500255,
            100000000.05061018,
            100000000.0515489,
            100000000.05345014,
            100000000.05354866,
            100000000.05549195,
            100000000.05579305,
            100000000.05698128,
            100000000.0575794,
            100000000.05912833,
            100000000.06003533,
            100000000.06113122,
            100000000.06169793,
            100000000.06323883,
        ];
        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut got = vec![f64::NAN; 64];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::F64(it)) = fits.get_data(&hdu) {
                    for (k, v) in it {
                        got[k] = v;
                    }
                }
            }
        }
        // Decoders compute ZZERO + ZSCALE * q, about 1e8 here, and can round it differently
        // depending on whether they fuse the multiply-add: by one float64 step, 1.5e-8
        let tolerance = 3e-8;
        for (k, (g, e)) in got.iter().zip(expected.iter()).enumerate() {
            assert!((g - e).abs() < tolerance, "pixel {}: {} != {}", k, g, e);
        }
    }

    /// 8 x 8 float images compressed losslessly (`quantize_level=0.0`) by astropy, with
    /// tiles of 3 rows (the last tile has 2 rows). The tables have no `ZSCALE` or `ZZERO`
    /// column, so the tiles hold IEEE values, which must decode bit for bit:
    ///
    /// ```python
    /// k = np.arange(64).reshape(8, 8)
    /// f64 = 1e8 + 0.001 * k
    /// f32 = (1e3 + 0.001 * k).astype(np.float32)
    /// for a in (f64, f32):
    ///     a.flat[3], a.flat[10], a.flat[20], a.flat[40] = np.nan, -0.0, np.inf, -np.inf
    /// for img, name, ctype in [(f64, "f64", "GZIP_1"), (f64, "f64", "GZIP_2"), (f32, "f32", "GZIP_2")]:
    ///     hdu = fits.CompImageHDU(img, compression_type=ctype, tile_shape=(3, 8), quantize_level=0.0)
    ///     fits.HDUList([fits.PrimaryHDU(), hdu]).writeto(f"{ctype.lower()}_{name}_lossless.fits")
    /// ```
    #[test_case(include_bytes!("test_data/gzip_1_f64_lossless.fits"))]
    #[test_case(include_bytes!("test_data/gzip_2_f64_lossless.fits"))]
    #[test_case(include_bytes!("test_data/gzip_2_f32_lossless.fits"))]
    fn test_lossless_floats(bytes: &[u8]) {
        let expected_f64 = |k: usize| match k {
            3 => f64::from_bits(0x7ff8_0000_0000_0000),
            10 => -0.0,
            20 => f64::INFINITY,
            40 => f64::NEG_INFINITY,
            _ => 1e8 + 0.001 * k as f64,
        };
        let expected_f32 = |k: usize| match k {
            3 => f32::from_bits(0x7fc0_0000),
            10 => -0.0,
            20 => f32::INFINITY,
            40 => f32::NEG_INFINITY,
            _ => (1e3 + 0.001 * k as f64) as f32,
        };
        let mut fits = Fits::from_reader(Cursor::new(bytes));
        let mut values = vec![];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                match fits.get_data(&hdu) {
                    BinaryTableData::TileCompressed(Pixels::F64(it)) => {
                        values.extend(it.map(|(k, v)| (k, expected_f64(k).to_bits(), v.to_bits())))
                    }
                    BinaryTableData::TileCompressed(Pixels::F32(it)) => {
                        values.extend(it.map(|(k, v)| {
                            (k, expected_f32(k).to_bits() as u64, v.to_bits() as u64)
                        }))
                    }
                    _ => unreachable!(),
                }
            }
        }
        values.sort_unstable();
        assert!(
            values.iter().map(|v| v.0).eq(0..64),
            "{} pixels decoded",
            values.len()
        );
        for (k, expected, value) in values {
            assert_eq!(value, expected, "pixel {k}: {value:#x} != {expected:#x}");
        }
    }

    /// Pixels `(index, value, bits)` of the tile-compressed float image in `bytes`, sorted by
    /// index, where `bits` are those of the float32 or float64 pixel.
    fn decode_floats(bytes: &[u8]) -> Vec<(usize, f64, u64)> {
        let mut fits = Fits::from_reader(Cursor::new(bytes));
        let mut values = vec![];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                match fits.get_data(&hdu) {
                    BinaryTableData::TileCompressed(Pixels::F32(it)) => {
                        values.extend(it.map(|(k, v)| (k, v as f64, v.to_bits() as u64)))
                    }
                    BinaryTableData::TileCompressed(Pixels::F64(it)) => {
                        values.extend(it.map(|(k, v)| (k, v, v.to_bits())))
                    }
                    _ => unreachable!(),
                }
            }
        }
        values.sort_unstable_by_key(|v| v.0);
        values
    }

    /// Check the pixels of an image of `test_fallback_tile_f32` or `_f64`: row 2 (pixels 16
    /// to 23) is outside `COMPRESSED_DATA` and must decode to `input_bits`, the others must
    /// decode within `tolerance` of `expected`.
    fn check_fallback_tile(
        bytes: &[u8],
        expected: &[f64; 64],
        input_bits: impl Fn(usize) -> u64,
        tolerance: f64,
    ) {
        let pixels = decode_floats(bytes);
        assert!(
            pixels.iter().map(|v| v.0).eq(0..64),
            "{} pixels decoded",
            pixels.len()
        );
        for (k, g, bits) in pixels {
            let e = expected[k];
            if (16..24).contains(&k) {
                let e = input_bits(k);
                assert_eq!(bits, e, "pixel {k}: {bits:#x} != {e:#x}");
            } else if e.is_nan() {
                assert!(g.is_nan(), "pixel {}: {} is not NaN", k, g);
            } else {
                assert!((g - e).abs() < tolerance, "pixel {}: {} != {}", k, g, e);
            }
        }
    }

    /// 8 x 8 float32 image quantized with RICE_1 + SUBTRACTIVE_DITHER_2, ZDITHER0 = 17, a step
    /// of 0.01 and one tile per row, written by astropy. Row 2 holds inf, so it cannot be
    /// quantized: astropy stores that tile, unquantized, in `GZIP_COMPRESSED_DATA` and leaves
    /// its `COMPRESSED_DATA` empty. The row also holds NaN, -0.0 and -1.4e-45, whose bits are
    /// those of ZBLANK as astropy (-2147483648, written here because of the NaN in row 5)
    /// and CFITSIO (-2147483647) write it; the row must decode bit for bit. The other rows
    /// must decode to what astropy decodes:
    ///
    /// ```python
    /// k = np.arange(64).reshape(8, 8)
    /// for dtype, name in [(np.float32, "f32"), (np.float64, "f64")]:
    ///     img = (100 + 0.37 * k).astype(dtype)
    ///     img[2, 1], img[2, 4], img[2, 7], img[5, 3] = np.inf, np.nan, -0.0, np.nan
    ///     img[2, 6] = np.array([0x80000001], dtype=np.uint32).view(np.float32)[0]
    ///     hdu = fits.CompImageHDU(img, compression_type="RICE_1", tile_shape=(1, 8),
    ///                             quantize_level=-0.01, quantize_method=2, dither_seed=17)
    ///     fits.HDUList([fits.PrimaryHDU(), hdu]).writeto(f"rice_{name}_dither2_fallback.fits")
    /// ```
    ///
    /// The `uncompressed` images hold the same tables, with the tile of row 2 in a
    /// `UNCOMPRESSED_DATA` field instead, as CFITSIO wrote such tiles until about 2011.
    /// astropy does not write that field: astropy writes the tile to `GZIP_COMPRESSED_DATA`,
    /// this script moves it, inflated, to a `UNCOMPRESSED_DATA` field of the image type, and
    /// astropy decodes the float32 result to the same pixels as the original. The float64
    /// table also keeps a `GZIP_COMPRESSED_DATA` field, empty in every row (see
    /// `test_fallback_tile_f64`):
    ///
    /// ```python
    /// for name in ["f32", "f64"]:
    ///     with fits.open(f"rice_{name}_dither2_fallback.fits", disable_image_compression=True) as hdul:
    ///         bt = hdul[1]
    ///         dtype, tform = {-32: (">f4", "1PE"), -64: (">f8", "1PD")}[bt.header["ZBITPIX"]]
    ///         tiles = [np.frombuffer(gzip.decompress(t.tobytes()), dtype)
    ///                  for t in bt.data["GZIP_COMPRESSED_DATA"]]
    ///         cols = [fits.Column("COMPRESSED_DATA", "1PB", array=bt.data["COMPRESSED_DATA"])]
    ///         if name == "f64":
    ///             empty = [np.zeros(0, np.uint8)] * len(tiles)
    ///             cols.append(fits.Column("GZIP_COMPRESSED_DATA", "1PB", array=empty))
    ///         cols += [fits.Column("UNCOMPRESSED_DATA", tform, array=tiles),
    ///                  fits.Column("ZSCALE", "1D", array=bt.data["ZSCALE"]),
    ///                  fits.Column("ZZERO", "1D", array=bt.data["ZZERO"])]
    ///         table = fits.BinTableHDU.from_columns(cols)
    ///         for card in bt.header.cards:
    ///             if card.keyword.startswith("Z") or card.keyword == "EXTNAME":
    ///                 table.header.append(card)
    ///         fits.HDUList([fits.PrimaryHDU(), table]).writeto(f"rice_{name}_dither2_uncompressed.fits")
    /// ```
    #[test_case(include_bytes!("test_data/rice_f32_dither2_fallback.fits"); "gzip_compressed_data")]
    #[test_case(include_bytes!("test_data/rice_f32_dither2_uncompressed.fits"); "uncompressed_data")]
    fn test_fallback_tile_f32(bytes: &[u8]) {
        let expected: [f64; 64] = [
            100.0011215209961,
            100.37220764160156,
            100.74421691894531,
            101.1113052368164,
            101.48246002197266,
            101.84828186035156,
            102.2182388305664,
            102.58985900878906,
            102.96041107177734,
            103.32967376708984,
            103.70281219482422,
            104.07453155517578,
            104.4382095336914,
            104.8082046508789,
            105.17565155029297,
            105.55116271972656,
            105.91999816894531,
            f64::INFINITY,
            106.66000366210938,
            107.02999877929688,
            f64::NAN,
            107.7699966430664,
            -1.401298464324817e-45,
            -0.0,
            108.884521484375,
            109.24763488769531,
            109.62171173095703,
            109.9886703491211,
            110.35742950439453,
            110.72509002685547,
            111.1013412475586,
            111.47252655029297,
            111.84396362304688,
            112.21085357666016,
            112.57923126220703,
            112.94622802734375,
            113.32059478759766,
            113.68769836425781,
            114.05630493164062,
            114.42784118652344,
            114.79771423339844,
            115.16779327392578,
            115.53555297851562,
            f64::NAN,
            116.27560424804688,
            116.65178680419922,
            117.02040100097656,
            117.38983154296875,
            117.76266479492188,
            118.13398742675781,
            118.5028076171875,
            118.86865234375,
            119.23804473876953,
            119.6070556640625,
            119.97804260253906,
            120.34747314453125,
            120.7204818725586,
            121.09236145019531,
            121.45834350585938,
            121.83383178710938,
            122.2029037475586,
            122.57386779785156,
            122.93952941894531,
            123.31494140625,
        ];
        let input = |k: usize| match k {
            17 => f32::INFINITY,
            20 => f32::from_bits(0x7fc0_0000),
            22 => f32::from_bits(0x8000_0001),
            23 => -0.0,
            _ => (100.0 + 0.37 * k as f64) as f32,
        };
        // Decoders compute ZZERO + ZSCALE * q in float64, with ZZERO = 2.1e7 here, and round
        // it differently by up to 1.9e-9 depending on whether they fuse the multiply-add. That
        // can move the float32 pixel by one step, 7.6e-6 below 128.
        check_fallback_tile(bytes, &expected, |k| input(k).to_bits() as u64, 1e-5);
    }

    /// The float64 images of `test_fallback_tile_f32`. The `uncompressed` table also has a
    /// `GZIP_COMPRESSED_DATA` field, empty in every row, so the tile must be read from the
    /// field that holds it. astropy reads `GZIP_COMPRESSED_DATA` whenever the table has that
    /// field, so it cannot decode this image; CFITSIO, which reads `UNCOMPRESSED_DATA` first,
    /// reads the same pixels as from the original, as astropy does from the table without
    /// the empty field.
    #[test_case(include_bytes!("test_data/rice_f64_dither2_fallback.fits"); "gzip_compressed_data")]
    #[test_case(include_bytes!("test_data/rice_f64_dither2_uncompressed.fits"); "uncompressed_data")]
    fn test_fallback_tile_f64(bytes: &[u8]) {
        let expected: [f64; 64] = [
            100.00112168600138,
            100.37220705921484,
            100.74421734867504,
            101.11130255413124,
            101.48246074276133,
            101.84828211519982,
            102.21823757987683,
            102.58986057505324,
            102.96041349790066,
            103.32967231781024,
            103.70281039149738,
            104.07452952896365,
            104.43821131881599,
            104.80820699278547,
            105.17565302091123,
            105.55116492104906,
            105.92,
            f64::INFINITY,
            106.66,
            107.03,
            f64::NAN,
            107.77,
            -1.401298464324817e-45,
            -0.0,
            108.88452535462696,
            109.2476391742161,
            109.62171764228378,
            109.9886735914944,
            110.35743586180875,
            110.72508958589086,
            111.10134656314523,
            111.47252955445954,
            111.84396566315073,
            112.21085970936284,
            112.57923281857596,
            112.94623432003928,
            113.32059958180935,
            113.68770248269209,
            114.05630731568543,
            114.42784351934843,
            114.79771391523524,
            115.16779231329727,
            115.53555245550977,
            f64::NAN,
            116.27559833454494,
            116.65178435604756,
            117.02039560726891,
            117.38982848704245,
            117.7626640078575,
            118.13398361778296,
            118.50280587659465,
            118.8686528003517,
            119.23803989422233,
            119.60705226085219,
            119.97803752210652,
            120.34747053777865,
            120.72048148936447,
            121.09236378858171,
            121.45834494914834,
            121.83383426627887,
            122.2029043445087,
            122.57386320329019,
            122.93953020208635,
            123.31493914831566,
        ];
        let input = |k: usize| match k {
            17 => f64::INFINITY,
            20 => f64::from_bits(0x7ff8_0000_0000_0000),
            22 => f32::from_bits(0x8000_0001) as f64,
            23 => -0.0,
            _ => 100.0 + 0.37 * k as f64,
        };
        // Decoders compute ZZERO + ZSCALE * q with ZZERO = 2.1e7 here, and round it
        // differently by up to 1.9e-9 depending on whether they fuse the multiply-add
        check_fallback_tile(bytes, &expected, |k| input(k).to_bits(), 1e-8);
    }

    /// 8 x 8 float64 image 1e8 + 0.001 * k for k = 0..63, compressed by CFITSIO 4.7.0 with
    /// `fpack -r -q 4`. The image has no noise, so no tile can be quantized: CFITSIO writes
    /// every tile to `GZIP_COMPRESSED_DATA`, the field after `ZSCALE` and `ZZERO`, and leaves
    /// `COMPRESSED_DATA` empty. The pixels must be those CFITSIO reads, the input values.
    #[test]
    fn test_gzip_compressed_data_fallback_cfitsio() {
        let bytes = include_bytes!("test_data/fpack_rice_f64_gzip_fallback.fits");
        let pixels = decode_floats(bytes);
        assert!(
            pixels.iter().map(|v| v.0).eq(0..64),
            "{} pixels decoded",
            pixels.len()
        );
        for (k, _, bits) in pixels {
            let e = (1e8 + 0.001 * k as f64).to_bits();
            assert_eq!(bits, e, "pixel {k}: {bits:#x} != {e:#x}");
        }
    }

    /// 8 x 8 float32 image 1e3 + 0.001 * k for k = 0..63, compressed losslessly with GZIP_2
    /// by CFITSIO 4.7.0, with pixel 5 set to -1.4e-45, whose bits are those of ZBLANK =
    /// -2147483647, pixel 6 to -0.0 and pixel 9 to NaN. Writing with `fits_write_imgnull`
    /// makes CFITSIO write that ZBLANK. The table has no `ZSCALE` or `ZZERO` field, so the
    /// tile holds IEEE values, to which ZBLANK does not apply: the pixels must be the input
    /// values, as CFITSIO reads them without null checking (funpack writes 0.0 for both
    /// -1.4e-45 and -0.0).
    ///
    /// ```c
    /// fits_set_compression_type(fp, GZIP_2, &status);
    /// fits_set_quantize_level(fp, 0.0, &status);
    /// fits_create_img(fp, FLOAT_IMG, 2, naxes, &status);
    /// fits_write_imgnull(fp, TFLOAT, 1, 64, img, &nulval, &status); /* nulval = -999 */
    /// ```
    #[test]
    fn test_raw_f32_ignores_zblank() {
        let bytes = include_bytes!("test_data/cfitsio_gzip_2_f32_zblank.fits");
        let pixels = decode_floats(bytes);
        assert!(
            pixels.iter().map(|v| v.0).eq(0..64),
            "{} pixels decoded",
            pixels.len()
        );
        for (k, _, bits) in pixels {
            let e = match k {
                5 => 0x8000_0001,
                6 => 0x8000_0000,
                9 => 0x7fc0_0000,
                _ => ((1e3 + 0.001 * k as f64) as f32).to_bits(),
            } as u64;
            assert_eq!(bits, e, "pixel {k}: {bits:#x} != {e:#x}");
        }
    }

    /// 4 x 8 int32 images written by astropy: GZIP_2 with BZERO = 1000 and RICE_1 with
    /// BSCALE = 0.25 (stored 0..31), and GZIP_2 without scaling (stored 2147483000..).
    /// The iterator yields the stored integers, as for an uncompressed image.
    #[test_case(include_bytes!("test_data/gzip_2_i32_bzero.fits"), 0)]
    #[test_case(include_bytes!("test_data/rice_1_i32_bscale.fits"), 0)]
    #[test_case(include_bytes!("test_data/gzip_2_i32_large.fits"), 2147483000)]
    fn test_integers_yield_stored_values(bytes: &[u8], first: i32) {
        let mut fits = Fits::from_reader(Cursor::new(bytes));
        let mut values = vec![];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::I32(it)) = fits.get_data(&hdu) {
                    values.extend(it);
                }
            }
        }
        values.sort_unstable();
        let expected: Vec<_> = (0..32).map(|k| (k as usize, first + k)).collect();
        assert_eq!(values, expected);
    }

    /*
    #[test]
    fn test_tile_size_from_row_idx() {
        use super::pixels::tile_size_from_row_idx;

        let ground_truth = [
            [300, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [100, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [100, 200, 150],
            [300, 100, 150],
            [300, 100, 150],
            [300, 100, 150],
            [100, 100, 150],
            [300, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [100, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [300, 200, 150],
            [100, 200, 150],
            [300, 100, 150],
            [300, 100, 150],
            [300, 100, 150],
            [100, 100, 150],
            [300, 200, 50],
            [300, 200, 50],
            [300, 200, 50],
            [100, 200, 50],
            [300, 200, 50],
            [300, 200, 50],
            [300, 200, 50],
            [100, 200, 50],
            [300, 100, 50],
            [300, 100, 50],
            [300, 100, 50],
            [100, 100, 50],
        ];
        for (i, &ground_truth) in ground_truth.iter().enumerate() {
            let tile_s = tile_size_from_row_idx(&[300, 200, 150], &[1000, 500, 350], i);
            assert_eq!([tile_s[0], tile_s[1], tile_s[2]], ground_truth);
        }
    }*/

    use std::cmp::Ordering;
    use std::ops::Range;
    pub fn first_and_last_percent<T>(
        slice: &mut [T],
        mut first_percent: f32,
        mut last_percent: f32,
    ) -> Range<T>
    where
        T: PartialOrd + Copy,
    {
        if first_percent > last_percent {
            std::mem::swap(&mut first_percent, &mut last_percent);
        }

        let n = slice.len();
        let i1 = (first_percent * 0.01 * (n as f32)) as usize;
        let i2 = (last_percent * 0.01 * (n as f32)) as usize;

        let min_val = {
            let (_, min_val, _) = slice
                .select_nth_unstable_by(i1, |a, b| a.partial_cmp(b).unwrap_or(Ordering::Greater));
            *min_val
        };
        let max_val = {
            let (_, max_val, _) = slice
                .select_nth_unstable_by(i2, |a, b| a.partial_cmp(b).unwrap_or(Ordering::Greater));
            *max_val
        };

        min_val..max_val
    }

    #[test_case("samples/fits.gsfc.nasa.gov/m13real_rice.fits", 1000.0)]
    #[test_case("samples/fits.gsfc.nasa.gov/m13_rice.fits", 1000.0)]
    #[test_case("samples/fits.gsfc.nasa.gov/m13_gzip.fits", 1000.0)]
    fn test_fits_without_dithering(filename: &str, vmax: f32) {
        use std::fs::File;

        let mut f = File::open(filename).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        let reader = Cursor::new(&buf[..]);

        let mut hdu_list = Fits::from_reader(reader);

        let mut idx = 0;
        while let Some(Ok(hdu)) = hdu_list.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                let img_bytes = match hdu_list.get_data(&hdu) {
                    BinaryTableData::TileCompressed(Pixels::U8(pixels)) => {
                        pixels.map(|(_, v)| v).collect::<Vec<_>>()
                    }
                    BinaryTableData::TileCompressed(Pixels::I16(pixels)) => pixels
                        .map(|(_, v)| (((v as f32) / vmax) * 255.0) as u8)
                        .collect::<Vec<_>>(),
                    BinaryTableData::TileCompressed(Pixels::I32(pixels)) => pixels
                        .map(|(_, v)| (((v as f32) / vmax) * 255.0) as u8)
                        .collect::<Vec<_>>(),
                    BinaryTableData::TileCompressed(Pixels::F32(pixels)) => pixels
                        .map(|(_, v)| ((v / vmax) * 255.0) as u8)
                        .collect::<Vec<_>>(),
                    _ => continue,
                };

                let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();

                let imgbuf = DynamicImage::ImageLuma8(
                    image::ImageBuffer::from_raw(width, height, img_bytes).unwrap(),
                );
                imgbuf.save(format!("{filename}_ext{idx}.jpg")).unwrap();
            }
            idx += 1;
        }
    }

    #[test_case("samples/lsst/cutout.fits")]
    fn test_fits_lsst_data(filename: &str) {
        use std::fs::File;

        let mut f = File::open(filename).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        let reader = Cursor::new(&buf[..]);

        let mut hdu_list = Fits::from_reader(reader);

        let mut idx = 0;
        while let Some(Ok(hdu)) = hdu_list.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                let pixels = match hdu_list.get_data(&hdu) {
                    BinaryTableData::TileCompressed(Pixels::F32(pixels)) => {
                        let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                        let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();

                        let mut image_data = vec![0.0_f32; (width * height) as usize];

                        for (dst_idx, v) in pixels {
                            image_data[dst_idx] = v;
                        }

                        image_data
                    }
                    BinaryTableData::TileCompressed(Pixels::I32(pixels)) => {
                        let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                        let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();
                        let mut image_data = vec![0.0_f32; (width * height) as usize];

                        for (dst_idx, pixel) in pixels {
                            image_data[dst_idx] = pixel as f32;
                        }

                        image_data
                    }
                    _ => continue,
                };

                // compute the cuts
                let cuts = first_and_last_percent(&mut pixels.clone(), 0.01, 99.99);

                // apply the cuts
                let img_bytes = pixels
                    .into_iter()
                    .map(|v| {
                        (((v - cuts.start) / (cuts.end - cuts.start)) * 255.0).clamp(0.0, 255.0)
                            as u8
                    })
                    .collect::<Vec<_>>();

                let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();

                let imgbuf = DynamicImage::ImageLuma8(
                    image::ImageBuffer::from_raw(width, height, img_bytes).unwrap(),
                );
                imgbuf.save(format!("{filename}_ext{idx}.jpg")).unwrap();
            }
            idx += 1;
        }
    }

    #[test_case("samples/fits.gsfc.nasa.gov/FITS RICE integer.fz")]
    fn test_fits_rice_integer(filename: &str) {
        use std::fs::File;

        let mut f = File::open(filename).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        let reader = Cursor::new(&buf[..]);

        let mut hdu_list = Fits::from_reader(reader);

        while let Some(Ok(hdu)) = hdu_list.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();

                if let BinaryTableData::TileCompressed(Pixels::I32(pixels)) =
                    hdu_list.get_data(&hdu)
                {
                    let pixels = pixels
                        .map(|(_, v)| ((v as f32 / 100.0) * 255.0) as u8)
                        .collect::<Vec<_>>();

                    let imgbuf = DynamicImage::ImageLuma8(
                        image::ImageBuffer::from_raw(width, height, pixels).unwrap(),
                    );
                    imgbuf.save(format!("{filename}.jpg")).unwrap();
                }
            }
        }
    }

    #[test_case("samples/fits.gsfc.nasa.gov/FITS RICE_ONE.fits")]
    #[test_case("samples/fits.gsfc.nasa.gov/FITS RICE DITHER2 method.fz")]
    fn test_fits_f32_with_dithering(filename: &str) {
        use std::fs::File;

        let mut f = File::open(filename).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        let reader = Cursor::new(&buf[..]);

        let mut hdu_list = Fits::from_reader(reader);

        while let Some(Ok(hdu)) = hdu_list.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                let width = hdu.get_header().get_parsed::<u32>("ZNAXIS1").unwrap();
                let height = hdu.get_header().get_parsed::<u32>("ZNAXIS2").unwrap();

                let mut buf = vec![0_u8; (width as usize) * (height as usize)];

                if let BinaryTableData::TileCompressed(Pixels::F32(pixels)) =
                    hdu_list.get_data(&hdu)
                {
                    for (i, pixel) in pixels {
                        buf[i] = (pixel * 255.0) as u8;
                    }
                }

                let imgbuf = DynamicImage::ImageLuma8(
                    image::ImageBuffer::from_raw(width, height, buf).unwrap(),
                );
                imgbuf.save(format!("{filename}.jpg")).unwrap();
            }
        }
    }

    /// 8 x 16 images written by astropy with tiles of 3 rows (the last tile has 2 rows):
    /// uint8 2 * k and int16 257 * k - 16000 for k = 0..127, as GZIP_1, GZIP_2 and RICE_1
    /// (BYTEPIX 1 and 2), and the int16 image in 4-byte GZIP_1 tiles, as older writers stored it:
    ///
    /// ```python
    /// k = np.arange(128).reshape(8, 16)
    /// for img, name in [((2 * k).astype(np.uint8), "u8"), ((257 * k - 16000).astype(np.int16), "i16")]:
    ///     for ctype in ["GZIP_1", "GZIP_2", "RICE_1"]:
    ///         hdu = fits.CompImageHDU(img, compression_type=ctype, tile_shape=(3, 16))
    ///         fits.HDUList([fits.PrimaryHDU(), hdu]).writeto(f"{ctype.lower()}_{name}.fits")
    /// # gzip_1_i16_4byte.fits: the int16 image as int32 GZIP_1, then ZBITPIX set to 16
    /// ```
    #[test_case(include_bytes!("test_data/gzip_1_u8.fits"))]
    #[test_case(include_bytes!("test_data/gzip_2_u8.fits"))]
    #[test_case(include_bytes!("test_data/rice_1_u8.fits"))]
    #[test_case(include_bytes!("test_data/gzip_1_i16.fits"))]
    #[test_case(include_bytes!("test_data/gzip_2_i16.fits"))]
    #[test_case(include_bytes!("test_data/rice_1_i16.fits"))]
    #[test_case(include_bytes!("test_data/gzip_1_i16_4byte.fits"))]
    fn test_8_and_16_bit_integers(bytes: &[u8]) {
        let mut fits = Fits::from_reader(Cursor::new(bytes));
        let mut values = vec![];
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                match fits.get_data(&hdu) {
                    BinaryTableData::TileCompressed(Pixels::U8(it)) => {
                        values.extend(it.map(|(i, v)| (i, 2 * i as i32, v as i32)))
                    }
                    BinaryTableData::TileCompressed(Pixels::I16(it)) => {
                        values.extend(it.map(|(i, v)| (i, 257 * i as i32 - 16000, v as i32)))
                    }
                    _ => unreachable!(),
                }
            }
        }
        values.sort_unstable();
        assert!(values.iter().map(|v| v.0).eq(0..128));
        for (i, expected, value) in values {
            assert_eq!(value, expected, "pixel {i}");
        }
    }

    /// A tile that cannot be decompressed ends the pixel iterator and leaves the reader where the
    /// next HDU can be read (here ZTILE2 is changed from 3 to 4, so the first tile is too short).
    #[test]
    fn test_tile_error_keeps_reader_position() {
        let mut bytes = include_bytes!("test_data/gzip_1_i16.fits").to_vec();
        let card = b"ZTILE2  =                    3";
        let pos = bytes.windows(card.len()).position(|w| w == card).unwrap();
        bytes[pos + card.len() - 1] = b'4';

        let mut fits = Fits::from_reader(Cursor::new(&bytes[..]));
        let mut n_pixels = None;
        while let Some(Ok(hdu)) = fits.next() {
            if let HDU::XBinaryTable(hdu) = hdu {
                if let BinaryTableData::TileCompressed(Pixels::I16(it)) = fits.get_data(&hdu) {
                    n_pixels = Some(it.count());
                }
            }
        }
        assert_eq!(n_pixels, Some(0));
    }
}
