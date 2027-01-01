//! Decoder for Eclipse MAT's one-value-per-object index files (`*.idx.index`,
//! `*.o2c.index`, `*.a2s.index`, `*.domIn.index`, `*.o2ret.index`).
//!
//! Written from the file layout, not from MAT's code. A file is:
//!
//! - a run of pages, each holding up to `page_size` values bit-packed: one byte with the number
//!   of bits that vary (`bits`), one byte with the number of low zero bits every value has
//!   (`shift`), then each value's `bits` varying bits, most significant first, packed back to
//!   back from the most significant bit of each byte;
//! - the file offset where each page starts, plus one more (the end of the last page), as
//!   big-endian `i64`s;
//! - the page size as a big-endian `i32`;
//! - the value count as a big-endian `i32`, or, when negative, minus the number of values in
//!   the last page.
//!
//! 32-bit indexes store `i32` values in 32 bits, so a negative value decodes with its sign.

use rayon::prelude::*;

/// A decoding error: the file does not have the layout above.
#[derive(Debug)]
pub struct Malformed(pub &'static str);

fn be_u32(b: &[u8], at: usize) -> Result<u32, Malformed> {
    let s = b.get(at..at + 4).ok_or(Malformed("short file"))?;
    Ok(u32::from_be_bytes(
        s.try_into().map_err(|_| Malformed("short file"))?,
    ))
}

fn be_u64(b: &[u8], at: usize) -> Result<u64, Malformed> {
    let s = b.get(at..at + 8).ok_or(Malformed("short file"))?;
    Ok(u64::from_be_bytes(
        s.try_into().map_err(|_| Malformed("short file"))?,
    ))
}

/// Reads value `i` of a page body with `bits` varying bits per value.
#[inline]
fn unpack(body: &[u8], bits: u32, i: usize) -> u64 {
    let mut pos = i as u64 * u64::from(bits);
    let mut left = bits;
    let mut v = 0u64;
    while left > 0 {
        let byte = u64::from(body[(pos >> 3) as usize]);
        let used = (pos & 7) as u32;
        let take = (8 - used).min(left);
        let chunk = (byte >> (8 - used - take)) & ((1u64 << take) - 1);
        v = (v << take) | chunk;
        pos += u64::from(take);
        left -= take;
    }
    v
}

/// Decodes every value of the index in `file`. `width` is 32 or 64 (bits per stored value):
/// 32-bit values are sign-extended.
pub fn decode(file: &[u8], width: u32) -> Result<Vec<i64>, Malformed> {
    let end = file.len();
    if end < 16 {
        return Err(Malformed("short file"));
    }
    let page_size = be_u32(file, end - 8)? as usize;
    let count_code = be_u32(file, end - 4)? as i32;
    let table_start = be_u64(file, end - 16)? as usize;
    if table_start > end - 8 || !(end - 8 - table_start).is_multiple_of(8) || page_size == 0 {
        return Err(Malformed("bad page table"));
    }
    let starts: Vec<usize> = (0..(end - 8 - table_start) / 8)
        .map(|k| be_u64(file, table_start + 8 * k).map(|v| v as usize))
        .collect::<Result<_, _>>()?;
    let pages = starts.len().saturating_sub(1);
    let count = if count_code >= 0 {
        count_code as usize
    } else {
        pages.saturating_sub(1) * page_size + count_code.unsigned_abs() as usize
    };
    let mut out = vec![0i64; count];
    out.par_chunks_mut(page_size).enumerate().try_for_each(
        |(p, chunk)| -> Result<(), Malformed> {
            let (a, b) = (starts[p], starts[p + 1]);
            let page = file.get(a..b).ok_or(Malformed("page out of range"))?;
            let (&bits, rest) = page.split_first().ok_or(Malformed("empty page"))?;
            let (&shift, body) = rest.split_first().ok_or(Malformed("empty page"))?;
            let (bits, shift) = (u32::from(bits), u32::from(shift));
            if bits + shift > width || u64::from(bits) * chunk.len() as u64 > body.len() as u64 * 8
            {
                return Err(Malformed("page too short"));
            }
            for (i, o) in chunk.iter_mut().enumerate() {
                let raw = if bits == 0 {
                    0
                } else {
                    unpack(body, bits, i) << shift
                };
                *o = if width == 32 {
                    i64::from(raw as u32 as i32)
                } else {
                    raw as i64
                };
            }
            Ok(())
        },
    )?;
    if pages * page_size < count {
        return Err(Malformed("fewer pages than values"));
    }
    Ok(out)
}

/// MAT's 32-bit encoding of sizes up to 16 GiB in `a2s.index`: values up to `i32::MAX` as they
/// are; larger ones are stored as `size / 8 + 0x7000_0000` (as an `i32`, so negative).
pub fn expand_size(v: i64) -> u64 {
    let x = v as i32;
    if x >= 0 {
        x as u64
    } else if x as u32 >= 0xf000_0000 {
        0x4_0000_0000
    } else {
        (u64::from(x as u32) & 0x7fff_ffff) * 8 + 0x8000_0000
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a file with the layout above from pages of already-packed values.
    fn file(pages: &[(u8, u8, Vec<u64>)], page_size: u32, count: i32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut starts = Vec::new();
        for (bits, shift, values) in pages {
            starts.push(out.len() as u64);
            out.push(*bits);
            out.push(*shift);
            let mut acc: Vec<bool> = Vec::new();
            for &v in values {
                let v = v >> shift;
                for k in (0..*bits).rev() {
                    acc.push(v >> k & 1 == 1);
                }
            }
            for byte in acc.chunks(8) {
                let mut b = 0u8;
                for (k, &bit) in byte.iter().enumerate() {
                    b |= u8::from(bit) << (7 - k);
                }
                out.push(b);
            }
        }
        starts.push(out.len() as u64);
        for s in starts {
            out.extend_from_slice(&s.to_be_bytes());
        }
        out.extend_from_slice(&page_size.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        out
    }

    #[test]
    fn decodes_packed_pages() {
        let f = file(&[(3, 2, vec![4, 28, 0]), (5, 0, vec![31, 1])], 3, 5);
        assert_eq!(decode(&f, 64).unwrap(), vec![4, 28, 0, 31, 1]);
        // Negative count: entries in the last page.
        let f = file(&[(3, 2, vec![4, 28, 0]), (5, 0, vec![31, 1])], 3, -2);
        assert_eq!(decode(&f, 64).unwrap(), vec![4, 28, 0, 31, 1]);
        // 32-bit values keep their sign.
        let f = file(&[(32, 0, vec![0xffff_ffff, 7])], 4, 2);
        assert_eq!(decode(&f, 32).unwrap(), vec![-1, 7]);
    }

    #[test]
    fn expands_sizes() {
        assert_eq!(expand_size(1234), 1234);
        let big: u64 = 0x1_0000_0000;
        let code = i64::from((big / 8 + 0x7000_0000) as u32 as i32);
        assert_eq!(expand_size(code), big);
    }
}
