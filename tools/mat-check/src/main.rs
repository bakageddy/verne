//! `mat-check <dump.hprof> [--index-dir DIR]`: compares verne's index of a dump with Eclipse
//! MAT's index files
//! next to it (`<dump>.idx.index`, `.o2c.index`, `.a2s.index`, `.domIn.index`, `.o2ret.index`),
//! matching objects by address.
//!
//! For every reachable object it compares the immediate dominator, the retained size, the
//! class, and the shallow size where MAT stores one (arrays). It prints counts, and for each
//! column the first few mismatching addresses with both values. It never prints field or
//! string values.
//!
//! With `--index-dir`, verne's side is the on-disk index in that root (built with the full
//! stage if missing, then opened and read from its mappings); without, the in-memory index.

mod mat_index;

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use rayon::prelude::*;
use verne_index::verne_graph::VIRTUAL_ROOT;
use verne_index::disk::{BuildOptions, StoredIndex, ensure_index};
use verne_index::{FullView, HeapView, IndexOptions, build_index, scan};
use verne_store::index::{IndexRoot, Stage};
use verne_store::{FileSource, Fingerprint};

/// Mismatches shown per column.
const SAMPLES: usize = 5;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

fn mat_file(dump: &Path, kind: &str) -> PathBuf {
    let stem = dump.with_extension("");
    PathBuf::from(format!("{}.{kind}.index", stem.display()))
}

/// Reads and decodes one MAT index (the file is read-only; nothing is written).
fn load(dump: &Path, kind: &str, width: u32) -> Res<Vec<i64>> {
    let path = mat_file(dump, kind);
    let t = Instant::now();
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let values = mat_index::decode(&bytes, width)
        .map_err(|e| format!("{}: malformed ({})", path.display(), e.0))?;
    println!(
        "  {kind:<6} {:>11} entries  ({:.1} s)",
        values.len(),
        t.elapsed().as_secs_f64()
    );
    Ok(values)
}

/// One compared column: how many objects were compared and the mismatches.
struct Column {
    name: &'static str,
    compared: u64,
    mismatches: u64,
    /// `(address, verne value, MAT value, class)`, lowest addresses first.
    samples: Vec<(u64, String, String, String)>,
}

impl Column {
    fn print(&self) {
        println!(
            "{:<10} compared {:>11}  mismatches {:>9}",
            self.name, self.compared, self.mismatches
        );
        for (a, ours, theirs, class) in &self.samples {
            println!("    {a:#014x}  verne {ours:<20} MAT {theirs:<20} {class}");
        }
    }
}

/// Compares `f(verne id, MAT id)` over every matched reachable object. `f` returns `None` when
/// the object is not compared, `Some(None)` when it matches, `Some(Some((verne, mat)))` when not.
fn compare<F>(name: &'static str, hi: &HeapView<'_>, pairs: &[(u32, u32)], f: F) -> Column
where
    F: Fn(u32, usize) -> Option<Option<(String, String)>> + Sync,
{
    let (compared, mut bad) = pairs
        .par_chunks(1 << 16)
        .map(|chunk| {
            let mut compared = 0u64;
            let mut bad: Vec<(u64, u32, String, String)> = Vec::new();
            let mut mismatches = 0u64;
            for &(v, m) in chunk {
                match f(v, m as usize) {
                    None => {}
                    Some(None) => compared += 1,
                    Some(Some((ours, theirs))) => {
                        compared += 1;
                        mismatches += 1;
                        if bad.len() < SAMPLES {
                            bad.push((hi.address_of(v).unwrap_or(0), v, ours, theirs));
                        }
                    }
                }
            }
            ((compared, mismatches), bad)
        })
        .reduce(
            || ((0, 0), Vec::new()),
            |((c1, m1), mut b1), ((c2, m2), b2)| {
                b1.extend(b2);
                ((c1 + c2, m1 + m2), b1)
            },
        );
    bad.sort_by_key(|b| b.0);
    bad.truncate(SAMPLES);
    let class_name = |v: u32| {
        if v < hi.address_index.class_count() {
            return "(class object)".to_owned();
        }
        hi.class_of(v)
            .and_then(|c| hi.classes.get(c))
            .map_or("?".to_owned(), |c| c.name.clone())
    };
    Column {
        name,
        compared: compared.0,
        mismatches: compared.1,
        samples: bad
            .into_iter()
            .map(|(a, v, o, t)| (a, o, t, class_name(v)))
            .collect(),
    }
}

fn run(dump: &Path, index_dir: Option<&Path>) -> Res<bool> {
    let t = Instant::now();
    let src = FileSource::open(dump)?;
    let (in_memory, stored);
    let hi = if let Some(root) = index_dir {
        let fp = Fingerprint::of_file(&src)?;
        let dir = IndexRoot::new(root).folder(&fp);
        let r = ensure_index(
            &src,
            dump,
            &fp,
            &dir,
            Stage::Full,
            false,
            &BuildOptions::default(),
            &mut |_| {},
        )?;
        println!("verne: on-disk index {}", r.dir.display());
        stored = StoredIndex::open(&r.dir)?;
        stored.view()?
    } else {
        let s = scan(&src)?;
        let hi = build_index(&src, &s, &IndexOptions::default(), &mut |_| {})?;
        in_memory = (s, hi);
        in_memory.1.view(&in_memory.0.strings)?
    };
    let full: &FullView<'_> = hi.full.as_ref().ok_or("the index has no full stage")?;
    println!(
        "verne: {} objects, {} reachable ({} bytes), {} unreachable  ({:.1} s)",
        hi.objects,
        full.reachable,
        full.reachable_bytes,
        full.unreachable_objects,
        t.elapsed().as_secs_f64()
    );

    println!("MAT index files:");
    let mat_addr = load(dump, "idx", 64)?;
    if !mat_addr.windows(2).all(|w| (w[0] as u64) < (w[1] as u64)) {
        return Err("MAT addresses are not strictly ascending".into());
    }
    // Matched pairs (verne id, MAT id), by address, for every reachable verne object.
    let find = |a: u64| mat_addr.binary_search_by(|&x| (x as u64).cmp(&a)).ok();
    let pairs: Vec<(u32, u32)> = (0..hi.objects)
        .into_par_iter()
        .filter_map(|v| {
            if !full.is_reachable(v) {
                return None;
            }
            let m = find(hi.address_of(v)?)?;
            Some((v, u32::try_from(m).ok()?))
        })
        .collect();
    let mut mat_seen = vec![false; mat_addr.len()];
    for &(_, m) in &pairs {
        mat_seen[m as usize] = true;
    }
    let mat_unmatched = mat_seen.iter().filter(|&&b| !b).count();
    // MAT objects verne has but finds unreachable.
    let mat_unreachable_for_verne = (0..hi.objects)
        .into_par_iter()
        .filter(|&v| !full.is_reachable(v) && hi.address_of(v).and_then(find).is_some())
        .count();
    drop(mat_seen);
    println!(
        "objects: MAT {}, verne reachable {}, matched by address {}, verne reachable not in \
         MAT {}, MAT not matched {} (of which verne-unreachable {})",
        mat_addr.len(),
        full.reachable,
        pairs.len(),
        u64::from(full.reachable) - pairs.len() as u64,
        mat_unmatched,
        mat_unreachable_for_verne
    );

    let addr_of_mat = |m: i64| -> Option<u64> {
        usize::try_from(m)
            .ok()
            .and_then(|i| mat_addr.get(i))
            .map(|&a| a as u64)
    };
    let hex = |a: Option<u64>| a.map_or("<root>".to_owned(), |a| format!("{a:#x}"));
    let mut columns = Vec::new();

    // domIn holds the dominator's MAT id plus 2: 1 is the virtual root, 0 "no dominator"
    // (unreachable; MAT has removed those objects, so it should not occur).
    let dom = load(dump, "domIn", 32)?;
    let (roots, none, bad) = dom
        .iter()
        .fold((0u64, 0u64, 0u64), |(r, z, b), &d| match d {
            1 => (r + 1, z, b),
            0 => (r, z + 1, b),
            d if d < 0 || d - 2 >= mat_addr.len() as i64 => (r, z, b + 1),
            _ => (r, z, b),
        });
    println!(
        "  domIn: {roots} dominated by the virtual root, {none} without dominator, {bad} out of range"
    );
    columns.push(compare("idom", &hi, &pairs, |v, m| {
        let ours = match full.idom[v as usize] {
            VIRTUAL_ROOT => None,
            d => hi.address_of(d),
        };
        let theirs = match dom[m] {
            1 => None,
            d => Some(addr_of_mat(d - 2).unwrap_or(u64::MAX)),
        };
        Some((ours != theirs).then(|| (hex(ours), hex(theirs))))
    }));
    drop(dom);

    let ret = load(dump, "o2ret", 64)?;
    columns.push(compare("retained", &hi, &pairs, |v, m| {
        let (ours, theirs) = (full.retained[v as usize], ret[m] as u64);
        Some((ours != theirs).then(|| (ours.to_string(), theirs.to_string())))
    }));
    drop(ret);

    let o2c = load(dump, "o2c", 32)?;
    columns.push(compare("class", &hi, &pairs, |v, m| {
        let ours = hi.class_of(v).and_then(|c| hi.address_of(c));
        let theirs = addr_of_mat(o2c[m]);
        Some((ours != theirs).then(|| (hex(ours), hex(theirs))))
    }));
    drop(o2c);

    let a2s = load(dump, "a2s", 32)?;
    columns.push(compare("shallow", &hi, &pairs, |v, m| {
        if a2s[m] == 0 {
            return None; // MAT stores shallow sizes of arrays only.
        }
        let (ours, theirs) = (
            hi.shallow_of(v).unwrap_or(0),
            mat_index::expand_size(a2s[m]),
        );
        Some((ours != theirs).then(|| (ours.to_string(), theirs.to_string())))
    }));
    drop(a2s);

    println!();
    for c in &columns {
        c.print();
    }
    let clean = columns.iter().all(|c| c.mismatches == 0)
        && pairs.len() == full.reachable as usize
        && pairs.len() == mat_addr.len();
    println!(
        "{}  ({:.1} s)",
        if clean { "MATCH" } else { "MISMATCH" },
        t.elapsed().as_secs_f64()
    );
    Ok(clean)
}

fn main() -> ExitCode {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let (dump, index_dir) = match args.as_slice() {
        [d] => (d, None),
        [d, flag, dir] if flag.as_os_str() == "--index-dir" => (d, Some(dir.as_path())),
        _ => {
            eprintln!("usage: mat-check <dump.hprof> [--index-dir DIR]");
            return ExitCode::from(2);
        }
    };
    match run(dump, index_dir) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(2)
        }
    }
}
