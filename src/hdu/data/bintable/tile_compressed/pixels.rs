use flate2::read::GzDecoder;

use super::super::DataValue;
use super::rice::RICEDecoder;
use super::{
    DitherSequence, F32Keywords, F64Keywords, I16Keywords, I32Keywords, Keywords, Quantiz,
    TileDesc, U8Keywords,
};
use crate::error::Error;
use crate::hdu::header::extension::bintable::{BinTable, TileCompressedImage, ZCmpType};
use crate::hdu::header::{Bitpix, Header};
use crate::{TableData, TableRowData};
use std::io::{Read, Seek, SeekFrom};

/// Iterators over `(image index, value)` of a tile-compressed image.
///
/// `U8`, `I16` and `I32` yield the stored integers, as the iterators of an
/// uncompressed image do: apply `BSCALE` and `BZERO` to get physical values.
/// `F32` and `F64` yield physical values (quantized floats are restored with
/// `ZSCALE` and `ZZERO`).
#[derive(Debug)]
pub enum Pixels<R> {
    U8(It<R, U8Keywords>),
    I16(It<R, I16Keywords>),
    I32(It<R, I32Keywords>),
    F32(It<R, F32Keywords>),
    F64(It<R, F64Keywords>),
}

impl<R> Pixels<R> {
    pub fn new(
        data: TableData<R>,
        header: &Header<BinTable>,
        config: &TileCompressedImage,
    ) -> Self {
        match config.z_bitpix {
            Bitpix::U8 => Self::U8(It::new(header, data, config)),
            Bitpix::I16 => Self::I16(It::new(header, data, config)),
            Bitpix::I32 => Self::I32(It::new(header, data, config)),
            Bitpix::F32 => Self::F32(It::new(header, data, config)),
            Bitpix::F64 => Self::F64(It::new(header, data, config)),
            _ => unreachable!(),
        }
    }
}

#[derive(Debug)]
pub struct It<R, K>
where
    K: Keywords,
{
    /// An iterator over the row of a binary table
    pub row_it: TableRowData<R>,
    /// A buffer for storing uncompressed data from GZIP1, GZIP2 or RICE
    buf: Vec<u8>,
    /// Number of bytes per pixel in `buf`
    bytepix: usize,
    /// Largest number of bytes per pixel that a decompressed tile can hold: 8 for a float64
    /// image, whose tiles hold IEEE values when they are not quantized, 4 otherwise
    max_bytepix: usize,

    /// Current tile pointer
    desc: TileDesc<K>,

    z_tile: Box<[usize]>,
    z_naxis: Box<[usize]>,
    z_cmp_type: ZCmpType,
    data_compressed_idx: usize,

    tile_origin: Box<[usize]>,
    tile_shape: Box<[usize]>,
}

impl<R, K> It<R, K>
where
    K: Keywords,
{
    /// Return the actual number of pixels in the tile represented by a BINTABLE row.
    /// Edge tiles can be smaller than ZTILEn. get_row_idx() is FITS-style (1-based).
    fn tile_geometry(&self, row_idx: usize) -> (Vec<usize>, Vec<usize>) {
        let n = row_idx.saturating_sub(1);
        let d = self.z_tile.len();

        let tiles_per_axis: Vec<usize> = self
            .z_naxis
            .iter()
            .zip(self.z_tile.iter())
            .map(|(&naxis, &tile)| naxis.div_ceil(tile))
            .collect();

        let mut coord = vec![0usize; d];

        coord[0] = n % tiles_per_axis[0];

        for i in 1..d {
            let stride = tiles_per_axis.iter().take(i).product::<usize>();
            coord[i] = (n / stride) % tiles_per_axis[i];
        }

        let mut origin = vec![0usize; d];
        let mut shape = vec![0usize; d];

        for i in 0..d {
            origin[i] = coord[i] * self.z_tile[i];

            shape[i] = self.z_tile[i].min(self.z_naxis[i] - origin[i]);
        }

        (origin, shape)
    }

    fn get_reader(&mut self) -> &mut R {
        self.row_it.get_reader()
    }

    pub(crate) fn new(
        header: &Header<BinTable>,
        mut data: TableData<R>,
        config: &TileCompressedImage,
    ) -> Self {
        // This buffer is only used if tile compressed image in the gzip compression is to be found
        let TileCompressedImage {
            z_tilen,
            z_cmp_type,
            data_compressed_idx,
            z_naxisn,
            ..
        } = config;
        // Allocation of a buffer at init of the iterator that is the size of the biggest tiles we can found
        // on the tile compressed image. This is simply given by the ZTILEi keyword.
        // Some tiles found on the border of the image can be smaller
        let n_elems_max = z_tilen.iter().product::<usize>();

        let max_bytepix = if config.z_bitpix == Bitpix::F64 { 8 } else { 4 };
        let num_bytes_max_tile = n_elems_max * max_bytepix;

        let buf = vec![0_u8; num_bytes_max_tile];

        let desc = TileDesc::new(header, config);

        // do not read the heap, we will manage our way decompressing the tiles
        data.read_the_heap(false);
        Self {
            buf,
            bytepix: 4,
            max_bytepix,
            row_it: data.row_iter(),

            desc,

            tile_origin: vec![0; z_tilen.len()].into_boxed_slice(),
            tile_shape: vec![0; z_tilen.len()].into_boxed_slice(),

            data_compressed_idx: *data_compressed_idx,
            z_tile: z_tilen.clone(),
            z_naxis: z_naxisn
                .iter()
                .map(|znaxis| *znaxis as usize)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
            z_cmp_type: *z_cmp_type,
        }
    }

    /// Integer value of the pixel `idx` of the decompressed tile. A pixel of 8 bytes is the
    /// IEEE value of a float64 image, returned as its bits.
    fn tile_value(&self, idx: usize) -> i64 {
        let (buf, bytepix) = (&self.buf, self.bytepix);
        let mut be = [0_u8; 8];
        match self.z_cmp_type {
            // Big-endian values
            ZCmpType::Gzip1 => be[..bytepix].copy_from_slice(&buf[idx * bytepix..][..bytepix]),
            // GZIP_2 shuffles the bytes: the most significant byte of every pixel first, and so on
            ZCmpType::Gzip2 => {
                let n_pixels = self.desc.n_pixels as usize;
                for (k, b) in be[..bytepix].iter_mut().enumerate() {
                    *b = buf[k * n_pixels + idx];
                }
            }
            // The RICE decoder writes native-endian values
            ZCmpType::Rice { .. } => {
                let b = &buf[idx * bytepix..];
                return match bytepix {
                    1 => b[0] as i64,
                    2 => i16::from_ne_bytes([b[0], b[1]]) as i64,
                    _ => i32::from_ne_bytes([b[0], b[1], b[2], b[3]]) as i64,
                };
            }
            // Not supported compression/bitpix results in parsing the binary table as normal and thus this part is not reachable
            _ => unreachable!(),
        }
        match bytepix {
            // 8-bit FITS integers are unsigned
            1 => be[0] as i64,
            2 => i16::from_be_bytes([be[0], be[1]]) as i64,
            4 => i32::from_be_bytes([be[0], be[1], be[2], be[3]]) as i64,
            _ => i64::from_be_bytes(be),
        }
    }
}

/// Decompress a tile of `num_pixels` pixels from `reader` into `buf` and return the number of
/// bytes per pixel, which is at most `max_bytepix`.
fn decompress_tile<R: Read>(
    reader: &mut R,
    z_cmp_type: ZCmpType,
    buf: &mut Vec<u8>,
    num_pixels: usize,
    max_bytepix: usize,
) -> Result<usize, Error> {
    match z_cmp_type {
        ZCmpType::Gzip1 | ZCmpType::Gzip2 => {
            // As CFITSIO does, infer the number of bytes per pixel from the decompressed size:
            // tiles of 8- and 16-bit images hold 1 or 2 bytes per pixel (as CFITSIO and astropy
            // write them) or 4 bytes (as older writers did), and the IEEE values of a float64
            // image that is not quantized take 8 bytes.
            buf.clear();
            GzDecoder::new(reader)
                .take((max_bytepix * num_pixels) as u64 + 1)
                .read_to_end(buf)?;
            match buf.len().checked_div(num_pixels) {
                Some(bytepix @ (1 | 2 | 4 | 8))
                    if bytepix <= max_bytepix && bytepix * num_pixels == buf.len() =>
                {
                    Ok(bytepix)
                }
                _ => Err(Error::StaticError(
                    "GZIP tile size is not 1, 2 or 4 bytes per pixel, or 8 for a float64 image",
                )),
            }
        }
        ZCmpType::Rice { blocksize, bytepix } => {
            let (nblock, nx) = (blocksize as i32, num_pixels as i32);
            buf.resize(num_pixels * bytepix as usize, 0);
            match bytepix {
                1 => RICEDecoder::<_, u8>::new(reader, nblock, nx).read_exact(buf)?,
                2 => RICEDecoder::<_, i16>::new(reader, nblock, nx).read_exact(buf)?,
                4 => RICEDecoder::<_, i32>::new(reader, nblock, nx).read_exact(buf)?,
                _ => return Err(Error::StaticError("RICE BYTEPIX must be 1, 2 or 4")),
            }
            Ok(bytepix as usize)
        }
        // Other compression not supported, when parsing the bintable extension keywords
        // we ensured that z_image is `None` for other compressions than GZIP or RICE
        _ => unreachable!(),
    }
}

use std::fmt::Debug;
impl<R> Iterator for It<R, U8Keywords>
where
    R: Read + Seek + Debug,
{
    // Return a vec of fields because to take into account the repeat count value for that field
    type Item = (usize, u8);

    fn next(&mut self) -> Option<Self::Item> {
        // We first retrieve the whole row from the row data iterator
        if self.desc.remaining_pixels == 0 {
            let row_data = self.row_it.next()?;

            let (_, byte_offset) = match row_data[self.data_compressed_idx] {
                DataValue::VariableLengthArray32 {
                    num_elems,
                    offset_byte,
                } => (num_elems as u64, offset_byte as u64),
                DataValue::VariableLengthArray64 {
                    num_elems,
                    offset_byte,
                } => (num_elems, offset_byte),
                _ => unreachable!(),
            };

            let ctx = self.row_it.get_ctx();
            let row_idx = self.row_it.get_row_idx();

            // Update the tile compressed currently decompressed
            let (origin, shape) = self.tile_geometry(row_idx);

            self.tile_origin = origin.into_boxed_slice();
            self.tile_shape = shape.into_boxed_slice();

            let num_pixels = self.tile_shape.iter().product::<usize>() as u64;

            self.desc.n_pixels = num_pixels;
            self.desc.remaining_pixels = num_pixels;

            // We jump to the heap at the position of the tile
            // Then we decomp the tile and store it into out internal buf
            // Finally we go back to the main data table location before jumping to the heap
            let main_data_table_offset = row_idx * (ctx.naxis1 as usize);
            let off =
                // go back to the beginning of the main table data block
                - (main_data_table_offset as i64)
                // from the beginning of the main table go to the beginning of the heap
                + ctx.theap as i64
                // from the beginning of the heap go to the start of the array
                + byte_offset as i64;
            self.jump_to_location(
                |s| {
                    let It {
                        buf,
                        row_it,
                        z_cmp_type,
                        bytepix,
                        max_bytepix,
                        ..
                    } = s;
                    // For GZIP2, the byte shuffling is undone in the next method
                    *bytepix = decompress_tile(
                        row_it.get_reader(),
                        *z_cmp_type,
                        buf,
                        num_pixels as usize,
                        *max_bytepix,
                    )?;

                    Ok(())
                },
                SeekFrom::Current(off),
            )
            .ok()?;
        }

        // There is remaining pixels inside our buffer, we simply return the current one
        let idx = (self.desc.n_pixels - self.desc.remaining_pixels) as usize;

        let value = self.tile_value(idx) as u8;
        // Current pixel position inside the tile
        let mut local_idx = idx;

        // Convert tile-local linear index into global image index.
        // FITS ordering: axis 0 is the fastest varying axis.
        let mut image_idx = 0usize;
        let mut image_stride = 1usize;

        for axis in 0..self.z_naxis.len() {
            let local_coord = local_idx % self.tile_shape[axis];
            local_idx /= self.tile_shape[axis];

            let global_coord = self.tile_origin[axis] + local_coord;

            image_idx += global_coord * image_stride;

            image_stride *= self.z_naxis[axis];
        }

        self.desc.remaining_pixels -= 1;

        Some((image_idx, value))
    }
}

impl<R> Iterator for It<R, I16Keywords>
where
    R: Read + Seek + Debug,
{
    // Return a vec of fields because to take into account the repeat count value for that field
    type Item = (usize, i16);

    fn next(&mut self) -> Option<Self::Item> {
        // We first retrieve the whole row from the row data iterator
        if self.desc.remaining_pixels == 0 {
            let row_data = self.row_it.next()?;

            let (_, byte_offset) = match row_data[self.data_compressed_idx] {
                DataValue::VariableLengthArray32 {
                    num_elems,
                    offset_byte,
                } => (num_elems as u64, offset_byte as u64),
                DataValue::VariableLengthArray64 {
                    num_elems,
                    offset_byte,
                } => (num_elems, offset_byte),
                _ => unreachable!(),
            };

            let ctx = self.row_it.get_ctx();
            let row_idx = self.row_it.get_row_idx();

            // Update the tile compressed currently decompressed
            let (origin, shape) = self.tile_geometry(row_idx);

            self.tile_origin = origin.into_boxed_slice();
            self.tile_shape = shape.into_boxed_slice();

            let num_pixels = self.tile_shape.iter().product::<usize>() as u64;

            self.desc.n_pixels = num_pixels;
            self.desc.remaining_pixels = num_pixels;
            // We jump to the heap at the position of the tile
            // Then we decomp the tile and store it into out internal buf
            // Finally we go back to the main data table location before jumping to the heap
            let main_data_table_offset = row_idx * (ctx.naxis1 as usize);
            let off =
                // go back to the beginning of the main table data block
                - (main_data_table_offset as i64)
                // from the beginning of the main table go to the beginning of the heap
                + ctx.theap as i64
                // from the beginning of the heap go to the start of the array
                + byte_offset as i64;
            self.jump_to_location(
                |s| {
                    let It {
                        buf,
                        row_it,
                        z_cmp_type,
                        bytepix,
                        max_bytepix,
                        ..
                    } = s;
                    // For GZIP2, the byte shuffling is undone in the next method
                    *bytepix = decompress_tile(
                        row_it.get_reader(),
                        *z_cmp_type,
                        buf,
                        num_pixels as usize,
                        *max_bytepix,
                    )?;

                    Ok(())
                },
                SeekFrom::Current(off),
            )
            .ok()?;
        }

        // There is remaining pixels inside our buffer, we simply return the current one
        let idx = (self.desc.n_pixels - self.desc.remaining_pixels) as usize;

        let value = self.tile_value(idx) as i16;
        // Current pixel position inside the tile
        let mut local_idx = idx;

        // Convert tile-local linear index into global image index.
        // FITS ordering: axis 0 is the fastest varying axis.
        let mut image_idx = 0usize;
        let mut image_stride = 1usize;

        for axis in 0..self.z_naxis.len() {
            let local_coord = local_idx % self.tile_shape[axis];
            local_idx /= self.tile_shape[axis];

            let global_coord = self.tile_origin[axis] + local_coord;

            image_idx += global_coord * image_stride;

            image_stride *= self.z_naxis[axis];
        }

        self.desc.remaining_pixels -= 1;

        Some((image_idx, value))
    }
}

impl<R> Iterator for It<R, I32Keywords>
where
    R: Read + Seek + Debug,
{
    // Return a vec of fields because to take into account the repeat count value for that field
    type Item = (usize, i32);

    fn next(&mut self) -> Option<Self::Item> {
        // We first retrieve the whole row from the row data iterator
        if self.desc.remaining_pixels == 0 {
            let row_data = self.row_it.next()?;

            let (_, byte_offset) = match row_data[self.data_compressed_idx] {
                DataValue::VariableLengthArray32 {
                    num_elems,
                    offset_byte,
                } => (num_elems as u64, offset_byte as u64),
                DataValue::VariableLengthArray64 {
                    num_elems,
                    offset_byte,
                } => (num_elems, offset_byte),
                _ => unreachable!(),
            };

            let ctx = self.row_it.get_ctx();
            let row_idx = self.row_it.get_row_idx();

            // Update the tile compressed currently decompressed
            let (origin, shape) = self.tile_geometry(row_idx);

            self.tile_origin = origin.into_boxed_slice();
            self.tile_shape = shape.into_boxed_slice();

            let num_pixels = self.tile_shape.iter().product::<usize>() as u64;

            self.desc.n_pixels = num_pixels;
            self.desc.remaining_pixels = num_pixels;
            // We jump to the heap at the position of the tile
            // Then we decomp the tile and store it into out internal buf
            // Finally we go back to the main data table location before jumping to the heap
            let main_data_table_offset = row_idx * (ctx.naxis1 as usize);
            let off =
                // go back to the beginning of the main table data block
                - (main_data_table_offset as i64)
                // from the beginning of the main table go to the beginning of the heap
                + ctx.theap as i64
                // from the beginning of the heap go to the start of the array
                + byte_offset as i64;
            self.jump_to_location(
                |s| {
                    let It {
                        buf,
                        row_it,
                        z_cmp_type,
                        bytepix,
                        max_bytepix,
                        ..
                    } = s;
                    // For GZIP2, the byte shuffling is undone in the next method
                    *bytepix = decompress_tile(
                        row_it.get_reader(),
                        *z_cmp_type,
                        buf,
                        num_pixels as usize,
                        *max_bytepix,
                    )?;

                    Ok(())
                },
                SeekFrom::Current(off),
            )
            .ok()?;
        }

        // There is remaining pixels inside our buffer, we simply return the current one
        let idx = (self.desc.n_pixels - self.desc.remaining_pixels) as usize;

        let value = self.tile_value(idx) as i32;
        // Current pixel position inside the tile
        let mut local_idx = idx;

        // Convert tile-local linear index into global image index.
        // FITS ordering: axis 0 is the fastest varying axis.
        let mut image_idx = 0usize;
        let mut image_stride = 1usize;

        for axis in 0..self.z_naxis.len() {
            let local_coord = local_idx % self.tile_shape[axis];
            local_idx /= self.tile_shape[axis];

            let global_coord = self.tile_origin[axis] + local_coord;

            image_idx += global_coord * image_stride;

            image_stride *= self.z_naxis[axis];
        }

        self.desc.remaining_pixels -= 1;

        Some((image_idx, value))
    }
}

impl<R> Iterator for It<R, F32Keywords>
where
    R: Read + Seek + Debug,
{
    // Return a vec of fields because to take into account the repeat count value for that field
    type Item = (usize, f32);

    fn next(&mut self) -> Option<Self::Item> {
        // We first retrieve the whole row from the row data iterator
        if self.desc.remaining_pixels == 0 {
            let row_data = self.row_it.next()?;

            let (_, byte_offset) = match row_data[self.data_compressed_idx] {
                DataValue::VariableLengthArray32 {
                    num_elems,
                    offset_byte,
                } => (num_elems as u64, offset_byte as u64),
                DataValue::VariableLengthArray64 {
                    num_elems,
                    offset_byte,
                } => (num_elems, offset_byte),
                _ => unreachable!(),
            };

            let ctx = self.row_it.get_ctx();
            let row_idx = self.row_it.get_row_idx();

            // Update the tile compressed currently decompressed
            let (origin, shape) = self.tile_geometry(row_idx);

            self.tile_origin = origin.into_boxed_slice();
            self.tile_shape = shape.into_boxed_slice();

            let num_pixels = self.tile_shape.iter().product::<usize>() as u64;

            self.desc.n_pixels = num_pixels;
            self.desc.remaining_pixels = num_pixels;

            let TileDesc {
                keywords:
                    F32Keywords {
                        z_scale_idx,
                        z_zero_idx,
                        scale,
                        zero,
                        z_dither_0,
                        quantiz,
                        z_blank_idx,
                        z_blank,
                    },
                ..
            } = &mut self.desc;

            if let Some(Quantiz::SubtractiveDither1(seq) | Quantiz::SubtractiveDither2(seq)) =
                quantiz.as_mut()
            {
                *seq = DitherSequence::start(row_idx, *z_dither_0);
            }

            *scale = if let Some(z_scale_idx) = z_scale_idx {
                match row_data[*z_scale_idx] {
                    DataValue::Float { value, .. } => value as f64,
                    DataValue::Double { value, .. } => value,
                    _ => unreachable!(),
                }
            } else {
                1.0
            };

            *zero = if let Some(z_zero_idx) = z_zero_idx {
                match row_data[*z_zero_idx] {
                    DataValue::Float { value, .. } => value as f64,
                    DataValue::Double { value, .. } => value,
                    _ => unreachable!(),
                }
            } else {
                0.0
            };

            if let Some(idx) = z_blank_idx {
                *z_blank = match row_data[*idx] {
                    DataValue::UnsignedByte { value, .. } => Some(value as i32),
                    DataValue::Short { value, .. } => Some(value as i32),
                    DataValue::Integer { value, .. } => Some(value),
                    DataValue::Long { value, .. } => Some(value as i32),
                    _ => unreachable!(),
                }
            }

            // We jump to the heap at the position of the tile
            // Then we decomp the tile and store it into out internal buf
            // Finally we go back to the main data table location before jumping to the heap
            let main_data_table_offset = row_idx * (ctx.naxis1 as usize);
            let off =
                // go back to the beginning of the main table data block
                - (main_data_table_offset as i64)
                // from the beginning of the main table go to the beginning of the heap
                + ctx.theap as i64
                // from the beginning of the heap go to the start of the array
                + byte_offset as i64;
            self.jump_to_location(
                |s| {
                    let It {
                        buf,
                        row_it,
                        z_cmp_type,
                        bytepix,
                        max_bytepix,
                        ..
                    } = s;
                    // For GZIP2, the byte shuffling is undone in the next method
                    *bytepix = decompress_tile(
                        row_it.get_reader(),
                        *z_cmp_type,
                        buf,
                        num_pixels as usize,
                        *max_bytepix,
                    )?;

                    Ok(())
                },
                SeekFrom::Current(off),
            )
            .ok()?;
        }

        // There is remaining pixels inside our buffer, we simply return the current one
        let idx = (self.desc.n_pixels - self.desc.remaining_pixels) as usize;

        let value = self.desc.keywords.unquantize(self.tile_value(idx) as i32);
        // Current pixel position inside the tile
        let mut local_idx = idx;

        // Convert tile-local linear index into global image index.
        // FITS ordering: axis 0 is the fastest varying axis.
        let mut image_idx = 0usize;
        let mut image_stride = 1usize;

        for axis in 0..self.z_naxis.len() {
            let local_coord = local_idx % self.tile_shape[axis];
            local_idx /= self.tile_shape[axis];

            let global_coord = self.tile_origin[axis] + local_coord;

            image_idx += global_coord * image_stride;

            image_stride *= self.z_naxis[axis];
        }

        self.desc.remaining_pixels -= 1;

        Some((image_idx, value))
    }
}

impl<R> Iterator for It<R, F64Keywords>
where
    R: Read + Seek + Debug,
{
    // Return a vec of fields because to take into account the repeat count value for that field
    type Item = (usize, f64);

    fn next(&mut self) -> Option<Self::Item> {
        // We first retrieve the whole row from the row data iterator
        if self.desc.remaining_pixels == 0 {
            let row_data = self.row_it.next()?;

            let (_, byte_offset) = match row_data[self.data_compressed_idx] {
                DataValue::VariableLengthArray32 {
                    num_elems,
                    offset_byte,
                } => (num_elems as u64, offset_byte as u64),
                DataValue::VariableLengthArray64 {
                    num_elems,
                    offset_byte,
                } => (num_elems, offset_byte),
                _ => unreachable!(),
            };

            let ctx = self.row_it.get_ctx();
            let row_idx = self.row_it.get_row_idx();

            // Update the tile compressed currently decompressed
            let (origin, shape) = self.tile_geometry(row_idx);

            self.tile_origin = origin.into_boxed_slice();
            self.tile_shape = shape.into_boxed_slice();

            let num_pixels = self.tile_shape.iter().product::<usize>() as u64;

            self.desc.n_pixels = num_pixels;
            self.desc.remaining_pixels = num_pixels;

            let TileDesc {
                keywords:
                    F64Keywords {
                        z_scale_idx,
                        z_zero_idx,
                        scale,
                        zero,
                        z_dither_0,
                        quantiz,
                        z_blank_idx,
                        z_blank,
                    },
                ..
            } = &mut self.desc;

            if let Some(Quantiz::SubtractiveDither1(seq) | Quantiz::SubtractiveDither2(seq)) =
                quantiz.as_mut()
            {
                *seq = DitherSequence::start(row_idx, *z_dither_0);
            }

            *scale = if let Some(z_scale_idx) = z_scale_idx {
                match row_data[*z_scale_idx] {
                    DataValue::Float { value, .. } => value as f64,
                    DataValue::Double { value, .. } => value,
                    _ => unreachable!(),
                }
            } else {
                1.0
            };

            *zero = if let Some(z_zero_idx) = z_zero_idx {
                match row_data[*z_zero_idx] {
                    DataValue::Float { value, .. } => value as f64,
                    DataValue::Double { value, .. } => value,
                    _ => unreachable!(),
                }
            } else {
                0.0
            };

            if let Some(idx) = z_blank_idx {
                *z_blank = match row_data[*idx] {
                    DataValue::UnsignedByte { value, .. } => Some(value as i32),
                    DataValue::Short { value, .. } => Some(value as i32),
                    DataValue::Integer { value, .. } => Some(value),
                    DataValue::Long { value, .. } => Some(value as i32),
                    _ => unreachable!(),
                }
            }

            // We jump to the heap at the position of the tile
            // Then we decomp the tile and store it into out internal buf
            // Finally we go back to the main data table location before jumping to the heap
            let main_data_table_offset = row_idx * (ctx.naxis1 as usize);
            let off =
                // go back to the beginning of the main table data block
                - (main_data_table_offset as i64)
                // from the beginning of the main table go to the beginning of the heap
                + ctx.theap as i64
                // from the beginning of the heap go to the start of the array
                + byte_offset as i64;
            self.jump_to_location(
                |s| {
                    let It {
                        buf,
                        row_it,
                        z_cmp_type,
                        bytepix,
                        max_bytepix,
                        desc,
                        ..
                    } = s;
                    // For GZIP2, the byte shuffling is undone in the next method
                    *bytepix = decompress_tile(
                        row_it.get_reader(),
                        *z_cmp_type,
                        buf,
                        num_pixels as usize,
                        *max_bytepix,
                    )?;
                    // Quantized tiles hold integers of at most 4 bytes, the others IEEE values
                    if desc.keywords.quantiz.is_some() == (*bytepix == 8) {
                        return Err(Error::StaticError(
                            "Float64 tile must hold 8 bytes per pixel unless quantized, and at most 4 if quantized",
                        ));
                    }

                    Ok(())
                },
                SeekFrom::Current(off),
            )
            .ok()?;
        }

        // There is remaining pixels inside our buffer, we simply return the current one
        let idx = (self.desc.n_pixels - self.desc.remaining_pixels) as usize;

        let value = self.desc.keywords.unquantize(self.tile_value(idx));
        // Current pixel position inside the tile
        let mut local_idx = idx;

        // Convert tile-local linear index into global image index.
        // FITS ordering: axis 0 is the fastest varying axis.
        let mut image_idx = 0usize;
        let mut image_stride = 1usize;

        for axis in 0..self.z_naxis.len() {
            let local_coord = local_idx % self.tile_shape[axis];
            local_idx /= self.tile_shape[axis];

            let global_coord = self.tile_origin[axis] + local_coord;

            image_idx += global_coord * image_stride;

            image_stride *= self.z_naxis[axis];
        }

        self.desc.remaining_pixels -= 1;

        Some((image_idx, value))
    }
}

impl<R, K> It<R, K>
where
    R: Seek,
    K: Keywords,
{
    /// Jump to a specific location of the reader, perform an operation and jumps back to the original position
    pub(crate) fn jump_to_location<F>(&mut self, f: F, pos: SeekFrom) -> Result<(), Error>
    where
        F: FnOnce(&mut Self) -> Result<(), Error>,
    {
        let old_pos = SeekFrom::Start(self.get_reader().stream_position()?);

        self.get_reader().seek(pos)?;
        // Go back also when `f` fails, so that the next HDU can still be read
        let res = f(self);
        let _ = self.get_reader().seek(old_pos)?;

        res
    }
}
