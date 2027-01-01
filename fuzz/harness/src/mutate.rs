//! Structure-aware mutations of a dump: edit one length, count, tag, type or identifier, copy an
//! identifier to another place (self-references, superclass cycles, a class id that is an
//! array, duplicate addresses), duplicate, delete or move a sub-record while keeping the segment
//! length right, insert a crafted sub-record, or cut the file.
//!
//! Inputs the layout walk cannot describe (not HPROF at all) fall back to the caller's byte
//! mutator.

use std::sync::OnceLock;

use verne_hprof::{IdSize, sub_tag};

use crate::layout::{Kind, Layout, RECORD_TAGS, SUB_TAGS, Site, layout};
use crate::rng::Rng;

fn read(data: &[u8], s: &Site) -> Option<u64> {
    let b = data.get(s.offset..s.offset.checked_add(s.width)?)?;
    Some(b.iter().fold(0u64, |a, &x| (a << 8) | u64::from(x)))
}

fn write(data: &mut [u8], s: &Site, v: u64) -> bool {
    let Some(end) = s.offset.checked_add(s.width) else {
        return false;
    };
    let Some(b) = data.get_mut(s.offset..end) else {
        return false;
    };
    let bytes = v.to_be_bytes();
    let Some(src) = bytes.get(8 - s.width..) else {
        return false;
    };
    b.copy_from_slice(src);
    true
}

fn mask(width: usize) -> u64 {
    if width >= 8 {
        u64::MAX
    } else {
        (1u64 << (8 * width)) - 1
    }
}

fn interesting_number(rng: &mut Rng, old: u64, width: usize) -> u64 {
    let m = mask(width);
    let v = match rng.below(12) {
        0 => 0,
        1 => 1,
        2 => old.wrapping_add(1),
        3 => old.wrapping_sub(1),
        4 => old.wrapping_mul(2),
        5 => old / 2,
        6 => m,
        7 => m >> 1,
        8 => (m >> 1) + 1,
        9 => rng.next_u64() % 64,
        10 => old.wrapping_add(rng.next_u64() % 17).wrapping_sub(8),
        _ => rng.next_u64(),
    };
    v & m
}

fn ids_in(data: &[u8], l: &Layout) -> Vec<u64> {
    l.sites
        .iter()
        .filter(|s| s.kind == Kind::Id)
        .filter_map(|s| read(data, s))
        .filter(|&v| v != 0)
        .collect()
}

fn new_value(rng: &mut Rng, data: &[u8], l: &Layout, s: &Site) -> u64 {
    let old = read(data, s).unwrap_or(0);
    match s.kind {
        Kind::RecordTag => rng.pick(RECORD_TAGS).copied().map_or(0, u64::from),
        Kind::SubTag => rng.pick(SUB_TAGS).copied().map_or(0, u64::from),
        Kind::Type => {
            const TYPES: &[u64] = &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 0xff];
            rng.pick(TYPES).copied().unwrap_or(0)
        }
        Kind::Id => {
            let pool = ids_in(data, l);
            let id = l.id_size.map_or(8, IdSize::bytes);
            let m = mask(s.width);
            match rng.below(8) {
                0..=3 => rng.pick(&pool).copied().unwrap_or(0),
                4 => 0,
                5 => old.wrapping_add(id * (1 + rng.next_u64() % 4)) & m,
                6 => (old ^ (1 << rng.below(8 * s.width))) & m,
                _ => interesting_number(rng, old, s.width),
            }
        }
        Kind::RecordLen => {
            // Sometimes exactly to the end of the file, the largest a scan accepts.
            let to_end = data.len().saturating_sub(s.offset + 4);
            if rng.chance(4) {
                u64::try_from(to_end).unwrap_or(0) & mask(4)
            } else {
                interesting_number(rng, old, s.width)
            }
        }
        Kind::Len | Kind::Count | Kind::Count16 | Kind::Size | Kind::Other => {
            interesting_number(rng, old, s.width)
        }
    }
}

/// Adds `delta` to the `u4` segment length at `at`; false if it would not fit.
fn adjust_len(data: &mut [u8], at: usize, delta: i64) -> bool {
    let s = Site {
        offset: at,
        width: 4,
        kind: Kind::RecordLen,
    };
    let Some(old) = read(data, &s) else {
        return false;
    };
    let Some(new) = i64::try_from(old).ok().and_then(|o| o.checked_add(delta)) else {
        return false;
    };
    let Ok(new) = u32::try_from(new) else {
        return false;
    };
    write(data, &s, u64::from(new))
}

fn id_bytes(id: IdSize, v: u64) -> Vec<u8> {
    match id {
        IdSize::U4 => u32::try_from(v & 0xffff_ffff)
            .unwrap_or(0)
            .to_be_bytes()
            .to_vec(),
        IdSize::U8 => v.to_be_bytes().to_vec(),
    }
}

/// A small sub-record built from identifiers already in the dump.
fn crafted(rng: &mut Rng, id: IdSize, pool: &[u64]) -> Vec<u8> {
    let mut pick = || {
        if rng.chance(5) {
            0
        } else {
            rng.pick(pool).copied().unwrap_or(0x1000)
        }
    };
    let (a, b, c) = (pick(), pick(), pick());
    let mut out = Vec::new();
    match rng.below(5) {
        0 => {
            // A class dump whose superclass is another dumped id (or itself), with one
            // reference field and one reference static.
            out.push(sub_tag::CLASS_DUMP);
            out.extend(id_bytes(id, a));
            out.extend(0u32.to_be_bytes());
            out.extend(id_bytes(id, if rng.chance(2) { a } else { b }));
            for _ in 0..5 {
                out.extend(id_bytes(id, 0));
            }
            out.extend(id_bytes(id, c));
            out.extend(8u32.to_be_bytes());
            out.extend(0u16.to_be_bytes());
            out.extend(1u16.to_be_bytes());
            out.extend(id_bytes(id, 0x110));
            out.push(2);
            out.extend(id_bytes(id, b));
            out.extend(1u16.to_be_bytes());
            out.extend(id_bytes(id, 0x110));
            out.push(2);
        }
        1 => {
            // An instance of an existing id, pointing at other existing ids.
            out.push(sub_tag::INSTANCE_DUMP);
            out.extend(id_bytes(id, a));
            out.extend(0u32.to_be_bytes());
            out.extend(id_bytes(id, b));
            let fields = [id_bytes(id, c), id_bytes(id, a)].concat();
            out.extend(u32::try_from(fields.len()).unwrap_or(0).to_be_bytes());
            out.extend(fields);
        }
        2 => {
            out.push(sub_tag::OBJECT_ARRAY_DUMP);
            out.extend(id_bytes(id, a));
            out.extend(0u32.to_be_bytes());
            out.extend(2u32.to_be_bytes());
            out.extend(id_bytes(id, b));
            out.extend(id_bytes(id, a));
            out.extend(id_bytes(id, c));
        }
        3 => {
            out.push(sub_tag::ROOT_THREAD_OBJECT);
            out.extend(id_bytes(id, a));
            out.extend(u32::try_from(rng.below(3)).unwrap_or(0).to_be_bytes());
            out.extend(0u32.to_be_bytes());
        }
        _ => {
            let kinds = [
                sub_tag::ROOT_JNI_GLOBAL,
                sub_tag::ROOT_STICKY_CLASS,
                sub_tag::ROOT_JAVA_FRAME,
            ];
            let k = rng.pick(&kinds).copied().unwrap_or(sub_tag::ROOT_UNKNOWN);
            out.push(k);
            out.extend(id_bytes(id, a));
            match k {
                sub_tag::ROOT_JNI_GLOBAL => out.extend(id_bytes(id, 0)),
                sub_tag::ROOT_JAVA_FRAME => {
                    out.extend(u32::try_from(rng.below(3)).unwrap_or(0).to_be_bytes());
                    out.extend(0u32.to_be_bytes());
                }
                _ => {}
            }
        }
    }
    out
}

/// One structure-aware mutation. Returns false if none applied (the input is not a dump the
/// layout walk understands, or the chosen edit did not fit).
pub fn mutate(data: &mut Vec<u8>, max_size: usize, rng: &mut Rng) -> bool {
    let l = layout(data);
    let Some(id) = l.id_size else {
        return false;
    };
    let subs: Vec<(usize, usize, usize)> = l
        .segments
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.subs.iter().map(move |&(a, b)| (i, a, b)))
        .collect();
    match rng.below(16) {
        0..=6 => {
            let Some(s) = rng.pick(&l.sites).copied() else {
                return false;
            };
            let v = new_value(rng, data, &l, &s);
            write(data, &s, v)
        }
        7 | 8 => {
            // Copy one identifier over another.
            let ids: Vec<Site> = l
                .sites
                .iter()
                .copied()
                .filter(|s| s.kind == Kind::Id)
                .collect();
            let (Some(a), Some(b)) = (rng.pick(&ids).copied(), rng.pick(&ids).copied()) else {
                return false;
            };
            let v = read(data, &a).unwrap_or(0);
            write(data, &b, v)
        }
        9 => {
            // Duplicate a sub-record in place.
            let Some(&(seg, a, b)) = rng.pick(&subs) else {
                return false;
            };
            let Some(bytes) = data.get(a..b).map(<[u8]>::to_vec) else {
                return false;
            };
            if data.len() + bytes.len() > max_size {
                return false;
            }
            let Some(s) = l.segments.get(seg) else {
                return false;
            };
            if !adjust_len(data, s.len_at, i64::try_from(bytes.len()).unwrap_or(0)) {
                return false;
            }
            data.splice(b..b, bytes);
            true
        }
        10 => {
            // Delete a sub-record.
            let Some(&(seg, a, b)) = rng.pick(&subs) else {
                return false;
            };
            let Some(s) = l.segments.get(seg) else {
                return false;
            };
            if !adjust_len(data, s.len_at, -i64::try_from(b - a).unwrap_or(0)) {
                return false;
            }
            data.drain(a..b);
            true
        }
        11 => {
            // Move a sub-record to the start of the same or another segment.
            let Some(&(seg, a, b)) = rng.pick(&subs) else {
                return false;
            };
            let Some(to) = rng.pick(&l.segments).cloned() else {
                return false;
            };
            let Some(from) = l.segments.get(seg) else {
                return false;
            };
            let Some(bytes) = data.get(a..b).map(<[u8]>::to_vec) else {
                return false;
            };
            let n = i64::try_from(bytes.len()).unwrap_or(0);
            if to.body_start > a {
                // Insert first so that `a..b` stays put.
                if !adjust_len(data, to.len_at, n) {
                    return false;
                }
                data.splice(to.body_start..to.body_start, bytes);
                adjust_len(data, from.len_at, -n);
                data.drain(a..b);
            } else {
                adjust_len(data, from.len_at, -n);
                data.drain(a..b);
                if !adjust_len(data, to.len_at, n) {
                    return false;
                }
                data.splice(to.body_start..to.body_start, bytes);
            }
            true
        }
        12 | 13 => {
            // Insert a crafted sub-record into a segment.
            let Some(s) = rng.pick(&l.segments).cloned() else {
                return false;
            };
            let pool = ids_in(data, &l);
            let rec = crafted(rng, id, &pool);
            if data.len() + rec.len() > max_size {
                return false;
            }
            let at = match rng.pick(&s.subs) {
                Some(&(a, _)) if rng.chance(2) => a,
                _ => s.body_end,
            };
            if !adjust_len(data, s.len_at, i64::try_from(rec.len()).unwrap_or(0)) {
                return false;
            }
            data.splice(at..at, rec);
            true
        }
        14 => {
            // Cut the file at a field boundary.
            let Some(s) = rng.pick(&l.sites) else {
                return false;
            };
            data.truncate(s.offset + rng.below(s.width + 1));
            true
        }
        _ => {
            // Swap the contents of two whole records.
            let (Some(&(a0, a1)), Some(&(b0, b1))) = (rng.pick(&l.records), rng.pick(&l.records))
            else {
                return false;
            };
            if a0 == b0 {
                return false;
            }
            let (x, y) = if a0 < b0 {
                ((a0, a1), (b0, b1))
            } else {
                ((b0, b1), (a0, a1))
            };
            let Some(first) = data.get(x.0..x.1).map(<[u8]>::to_vec) else {
                return false;
            };
            let Some(second) = data.get(y.0..y.1).map(<[u8]>::to_vec) else {
                return false;
            };
            data.splice(y.0..y.1, first);
            data.splice(x.0..x.1, second);
            true
        }
    }
}

fn raw_only() -> bool {
    static RAW: OnceLock<bool> = OnceLock::new();
    *RAW.get_or_init(|| std::env::var_os("VERNE_FUZZ_RAW").is_some())
}

/// libFuzzer's custom mutator hook: one to three structure-aware edits two times in three, the
/// byte mutator otherwise (always, with `VERNE_FUZZ_RAW` set, to compare the two).
pub fn libfuzzer(
    data: &mut [u8],
    size: usize,
    max_size: usize,
    seed: u32,
    fallback: fn(&mut [u8], usize, usize) -> usize,
) -> usize {
    let mut rng = Rng::new(u64::from(seed).wrapping_mul(0x2545_F491_4F6C_DD1D));
    let cap = max_size.min(data.len());
    if raw_only() || rng.chance(3) {
        return fallback(data, size, max_size);
    }
    let mut v = data.get(..size.min(cap)).unwrap_or_default().to_vec();
    let mut changed = false;
    for _ in 0..1 + rng.below(3) {
        changed |= mutate(&mut v, cap, &mut rng);
    }
    if !changed || v.len() > cap {
        return fallback(data, size, max_size);
    }
    if let Some(dst) = data.get_mut(..v.len()) {
        dst.copy_from_slice(&v);
    }
    v.len()
}

/// Byte-level mutation for the deterministic smoke test (no libFuzzer there): flip, set or
/// insert a few bytes.
pub fn bytes(data: &mut Vec<u8>, rng: &mut Rng) {
    for _ in 0..1 + rng.below(4) {
        let n = data.len();
        match rng.below(4) {
            0 if n > 0 => {
                let i = rng.below(n);
                if let Some(b) = data.get_mut(i) {
                    *b ^= 1 << rng.below(8);
                }
            }
            1 if n > 0 => {
                let i = rng.below(n);
                if let Some(b) = data.get_mut(i) {
                    *b = [0, 1, 0x7f, 0x80, 0xff][rng.below(5)];
                }
            }
            2 if n > 0 => {
                data.truncate(rng.below(n));
            }
            _ => {
                let i = rng.below(n + 1);
                data.insert(i, u8::try_from(rng.below(256)).unwrap_or(0));
            }
        }
    }
}
