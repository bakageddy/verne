use std::path::{Path, PathBuf};

use super::*;
use crate::{Element, Fingerprint, MemorySource};

fn dump_info() -> DumpInfo {
    let fp =
        Fingerprint::compute(&MemorySource::new(vec![1u8, 2, 3]), std::time::UNIX_EPOCH).unwrap();
    DumpInfo::new(Path::new("/dumps/app.hprof"), &fp)
}

fn folder(tmp: &tempfile::TempDir) -> PathBuf {
    tmp.path()
        .join("root")
        .join("0123456789abcdef0123456789abcdef")
}

fn new_writer(dir: &Path) -> IndexWriter {
    IndexWriter::create(dir, dump_info(), WriterOptions::default()).unwrap()
}

fn values<T: Element + TryFrom<u64>>(n: u64) -> Vec<T> {
    (0..n)
        .map(|i| T::try_from(i % 100).ok().unwrap_or(T::ZERO))
        .collect()
}

fn check_type<T: Element + TryFrom<u64> + PartialEq + std::fmt::Debug>(w: &IndexWriter) {
    let want = values::<T>(1000);
    let name = T::TYPE.name();
    let mut a = w.array::<T>(&format!("mapped-{name}"), 1000).unwrap();
    assert!(a.iter().all(|&x| x == T::ZERO));
    a.copy_from_slice(&want);
    drop(a);
    w.write_array(&format!("written-{name}"), &want).unwrap();
}

fn read_type<T: Element + TryFrom<u64> + PartialEq + std::fmt::Debug>(idx: &Index) {
    let want = values::<T>(1000);
    let name = T::TYPE.name();
    assert_eq!(idx.array::<T>(&format!("mapped-{name}")).unwrap(), want);
    assert_eq!(idx.array::<T>(&format!("written-{name}")).unwrap(), want);
}

#[test]
fn every_element_type_round_trips() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    check_type::<u8>(&w);
    check_type::<u16>(&w);
    check_type::<u32>(&w);
    check_type::<u64>(&w);
    check_type::<i8>(&w);
    check_type::<i16>(&w);
    check_type::<i32>(&w);
    check_type::<i64>(&w);
    w.array::<u64>("empty-mapped", 0).unwrap();
    w.write_array::<u32>("empty-written", &[]).unwrap();
    w.write_bytes("blob", b"hello").unwrap();
    assert!(w.has_array("blob"));
    let meta = w
        .finish(Stage::Graph, &serde_json::json!({"objects": 7}))
        .unwrap();
    assert_eq!(meta.arrays.len(), 19);

    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.stage(), Stage::Graph);
    assert_eq!(idx.meta().dump, dump_info());
    read_type::<u8>(&idx);
    read_type::<u16>(&idx);
    read_type::<u32>(&idx);
    read_type::<u64>(&idx);
    read_type::<i8>(&idx);
    read_type::<i16>(&idx);
    read_type::<i32>(&idx);
    read_type::<i64>(&idx);
    assert_eq!(idx.array::<u64>("empty-mapped").unwrap(), &[] as &[u64]);
    assert_eq!(idx.array::<u32>("empty-written").unwrap(), &[] as &[u32]);
    assert_eq!(idx.bytes("blob").unwrap(), b"hello");
    // Mapped once and kept: the same memory both times.
    let a = idx.array::<u32>("mapped-u32").unwrap().as_ptr();
    assert_eq!(idx.array::<u32>("mapped-u32").unwrap().as_ptr(), a);

    assert!(matches!(
        idx.array::<u64>("mapped-u32"),
        Err(IndexError::TypeMismatch { .. })
    ));
    assert!(matches!(
        idx.array::<u32>("nope"),
        Err(IndexError::NoSuchArray { .. })
    ));
}

#[test]
fn indexer_section_round_trips_and_borrows() {
    #[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug)]
    struct Section<'a> {
        objects: u64,
        #[serde(borrow)]
        id_size: &'a str,
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    new_writer(&dir)
        .finish(
            Stage::Graph,
            &Section {
                objects: 42,
                id_size: "eight",
            },
        )
        .unwrap();
    let idx = Index::open(&dir).unwrap();
    let s: Section<'_> = idx.indexer().unwrap();
    assert_eq!(s.objects, 42);
    assert_eq!(s.id_size, "eight");
}

#[test]
fn threads_write_one_file_array() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    let n = 1u64 << 20;
    let mut a = w.array::<u32>("ids", n).unwrap();
    std::thread::scope(|s| {
        for (c, chunk) in a.chunks_mut(1 << 17).enumerate() {
            s.spawn(move || {
                let base = c << 17;
                for (i, x) in chunk.iter_mut().enumerate() {
                    *x = u32::try_from(base + i).unwrap();
                }
            });
        }
    });
    drop(a);
    w.finish(Stage::Graph, &()).unwrap();
    let idx = Index::open(&dir).unwrap();
    let ids = idx.array::<u32>("ids").unwrap();
    assert_eq!(ids.len() as u64, n);
    assert!(ids.iter().enumerate().all(|(i, &x)| x as usize == i));
}

#[test]
fn extending_adds_a_stage_and_leaves_earlier_files_alone() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("offset", &values::<u64>(5000)).unwrap();
    w.write_array("class", &values::<u32>(5000)).unwrap();
    let first = w
        .finish(Stage::Graph, &serde_json::json!({"a": 1}))
        .unwrap();

    let snapshot = |name: &str| {
        let p = dir.join(array_file(name));
        let m = std::fs::metadata(&p).unwrap();
        (std::fs::read(&p).unwrap(), m.modified().unwrap())
    };
    let before = [snapshot("offset"), snapshot("class")];

    // Leftovers of an interrupted extension are removed.
    std::fs::write(dir.join("stray.bin"), b"junk").unwrap();
    let w = IndexWriter::extend(&dir, WriterOptions { sync: true }).unwrap();
    assert!(!dir.join("stray.bin").exists());
    assert_eq!(w.dump(), &first.dump);
    assert!(matches!(
        w.write_array("offset", &[1u64]),
        Err(IndexError::NameTaken { .. })
    ));
    // Readers see the first stage while the second is being written.
    assert_eq!(Index::open(&dir).unwrap().stage(), Stage::Graph);
    let mut idom = w.array::<u32>("idom", 5000).unwrap();
    idom.fill(9);
    drop(idom);
    let second = w.finish(Stage::Full, &serde_json::json!({"a": 2})).unwrap();
    assert_eq!(second.created_unix_ms, first.created_unix_ms);

    assert_eq!([snapshot("offset"), snapshot("class")], before);
    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.stage(), Stage::Full);
    assert_eq!(idx.array::<u64>("offset").unwrap(), values::<u64>(5000));
    assert!(idx.array::<u32>("idom").unwrap().iter().all(|&x| x == 9));
    assert_eq!(idx.meta().indexer.get().replace(' ', ""), "{\"a\":2}");
}

#[test]
fn damaged_indexes_give_distinct_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);

    // No metadata: an interrupted build.
    let w = new_writer(&dir);
    w.write_array("offset", &[1u64, 2, 3]).unwrap();
    drop(w);
    assert!(matches!(Index::open(&dir), Err(IndexError::Missing { .. })));
    assert!(matches!(
        IndexWriter::extend(&dir, WriterOptions::default()),
        Err(IndexError::Missing { .. })
    ));
    assert!(matches!(
        Index::open(&tmp.path().join("absent")),
        Err(IndexError::Missing { .. })
    ));

    // Creating again clears the leftovers.
    let w = new_writer(&dir);
    assert!(!dir.join("offset.bin").exists());
    w.write_array("offset", &[1u64, 2, 3]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    assert!(matches!(
        IndexWriter::create(&dir, dump_info(), WriterOptions::default()),
        Err(IndexError::AlreadyComplete { .. })
    ));

    // A truncated array file.
    let arr = dir.join("offset.bin");
    let bytes = std::fs::read(&arr).unwrap();
    std::fs::write(&arr, &bytes[..20]).unwrap();
    assert!(matches!(
        Index::open(&dir),
        Err(IndexError::ArraySize {
            expected: 24,
            actual: 20,
            ..
        })
    ));
    std::fs::write(&arr, &bytes).unwrap();
    Index::open(&dir).unwrap();

    // Another format version.
    let meta_path = dir.join(META_FILE);
    let meta = std::fs::read_to_string(&meta_path).unwrap();
    let other = meta.replacen(
        &format!("\"format_version\": {}", crate::INDEX_FORMAT_VERSION),
        "\"format_version\": 999",
        1,
    );
    assert_ne!(meta, other);
    std::fs::write(&meta_path, other).unwrap();
    assert!(matches!(
        Index::open(&dir),
        Err(IndexError::FormatVersion { found: 999, .. })
    ));

    // Garbage metadata.
    std::fs::write(&meta_path, "{").unwrap();
    assert!(matches!(
        Index::open(&dir),
        Err(IndexError::CorruptMeta { .. })
    ));
}

#[test]
fn second_writer_on_a_folder_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let first = new_writer(&dir);
    first.write_array("a", &[1u8]).unwrap();
    match IndexWriter::create(&dir, dump_info(), WriterOptions::default()) {
        Err(IndexError::Locked { holder, .. }) => {
            // Windows locks are mandatory: the holder's note cannot be read while locked.
            if cfg!(windows) {
                assert_eq!(holder, None);
            } else {
                let holder = holder.unwrap();
                assert!(
                    holder.contains(&format!("pid {}", std::process::id())),
                    "{holder}"
                );
            }
        }
        other => panic!("expected Locked, got {other:?}"),
    }
    // The first writer is undisturbed.
    assert!(dir.join("a.bin").exists());
    first.finish(Stage::Graph, &()).unwrap();
    // Released by finish: extending works now.
    IndexWriter::extend(&dir, WriterOptions::default()).unwrap();
}

#[test]
fn names_are_checked() {
    let tmp = tempfile::tempdir().unwrap();
    let w = new_writer(&folder(&tmp));
    for bad in [
        "",
        "../x",
        "a/b",
        "A",
        ".hidden",
        "-x",
        &"x".repeat(65),
        "meta json",
    ] {
        assert!(
            matches!(w.write_bytes(bad, b""), Err(IndexError::InvalidName { .. })),
            "{bad:?}"
        );
    }
    for good in ["offset", "graph.out.edges", "class_2", "x-y", "0"] {
        w.write_bytes(good, b"").unwrap();
    }
    assert!(matches!(
        w.array::<u8>("offset", 3),
        Err(IndexError::NameTaken { .. })
    ));
    assert!(matches!(
        w.array::<u64>("huge", u64::MAX / 4),
        Err(IndexError::TooLarge { .. })
    ));
}

#[cfg(unix)]
#[test]
fn folders_and_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_bytes("blob", b"x").unwrap();
    drop(w.array::<u32>("arr", 10).unwrap());
    w.finish(Stage::Graph, &()).unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir), 0o700);
    assert_eq!(mode(dir.parent().unwrap()), 0o700);
    for f in ["blob.bin", "arr.bin", META_FILE, LOCK_FILE, USED_FILE] {
        assert_eq!(mode(&dir.join(f)), 0o600, "{f}");
    }
}

/// Opening does not touch array files: one that cannot be read only fails when asked for.
#[cfg(unix)]
#[test]
fn opening_maps_nothing() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("a", &[1u32, 2]).unwrap();
    w.write_array("b", &[3u32]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    let b = dir.join("b.bin");
    std::fs::set_permissions(&b, std::fs::Permissions::from_mode(0o000)).unwrap();
    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.array::<u32>("a").unwrap(), [1, 2]);
    // Root can read anything; only check the failure where permissions apply.
    if std::fs::File::open(&b).is_err() {
        assert!(matches!(idx.array::<u32>("b"), Err(IndexError::Io { .. })));
    }
}

#[test]
fn truncated_file_arrays_shrink_their_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    let mut a = w.array::<u32>("bound", 1 << 20).unwrap();
    for (i, x) in a.iter_mut().take(1000).enumerate() {
        *x = u32::try_from(i).unwrap();
    }
    a.truncate(1000);
    assert_eq!(a.len(), 1000);
    a.truncate(5000);
    assert_eq!(a.len(), 1000);
    drop(a);
    let meta = w.finish(Stage::Graph, &()).unwrap();
    assert_eq!(meta.array("bound").unwrap().len, 1000);
    assert_eq!(
        std::fs::metadata(dir.join("bound.bin")).unwrap().len(),
        4000
    );
    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.array::<u32>("bound").unwrap(), values_u32(1000));
}

fn values_u32(n: u32) -> Vec<u32> {
    (0..n).collect()
}

#[test]
fn large_arrays_are_written_in_parallel_parts() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    // 80 MiB: three parts of at least 32 MiB each.
    let data: Vec<u64> = (0..10u64 << 20)
        .map(|i| i.wrapping_mul(0x9E37_79B9))
        .collect();
    w.write_array("big", &data).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.array::<u64>("big").unwrap(), data.as_slice());
}

#[test]
fn discarding_removes_the_whole_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("a", &[1u32, 2]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    let w = IndexWriter::extend(&dir, WriterOptions::default()).unwrap();
    w.write_array("b", &[3u32]).unwrap();
    w.discard().unwrap();
    assert!(!dir.exists());
    assert_eq!(std::fs::read_dir(dir.parent().unwrap()).unwrap().count(), 0);
}

#[test]
fn outputs_place_columns_by_name() {
    use crate::{Backing, Outputs, Placement};
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    let policy = |name: &str| {
        if name.starts_with("f.") {
            Placement::File
        } else {
            Placement::Ram
        }
    };
    let out = Outputs::to_index(&w, &policy);
    let mut f = out.array::<u32>("f.one", 10, Backing::Heap).unwrap();
    let mut r = out.array::<u64>("r.two", 3, Backing::Heap).unwrap();
    assert_eq!(f.placement(), Placement::File);
    assert_eq!(r.placement(), Placement::Ram);
    f[9] = 9;
    r[2] = 7;
    out.save("f.one", &f).unwrap();
    out.save("r.two", &r).unwrap();
    drop((f, r));
    let ram = Outputs::ram()
        .array::<u32>("f.one", 2, Backing::Heap)
        .unwrap();
    assert_eq!(ram.placement(), Placement::Ram);
    w.finish(Stage::Graph, &()).unwrap();
    let idx = Index::open(&dir).unwrap();
    assert_eq!(idx.array::<u32>("f.one").unwrap()[9], 9);
    assert_eq!(idx.array::<u64>("r.two").unwrap(), &[0, 0, 7]);
}

/// A shared array is the same mapping as the borrowed one and outlives the `Index`.
#[test]
fn shared_arrays_outlive_the_index() {
    fn owner<T: AsRef<[u8]> + Send + Sync + 'static>(t: T) -> T {
        t
    }
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("a", &[1u32, 2, 3]).unwrap();
    w.write_array::<u64>("empty", &[]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    let idx = Index::open(&dir).unwrap();
    let borrowed = idx.array::<u32>("a").unwrap().as_ptr();
    let a = owner(idx.shared_array("a").unwrap());
    let empty = idx.shared_array("empty").unwrap();
    drop(idx);
    assert_eq!(a.elements::<u32>().unwrap(), [1, 2, 3]);
    assert_eq!(a.elements::<u32>().unwrap().as_ptr(), borrowed);
    assert!(a.elements::<u64>().is_none());
    assert_eq!((a.len(), a.element_type()), (3, crate::ElementType::U32));
    assert_eq!(a.as_ref().len(), 12);
    assert!(empty.is_empty() && empty.bytes().is_empty());
    let idx = Index::open(&dir).unwrap();
    assert!(matches!(
        idx.shared_array("missing"),
        Err(IndexError::NoSuchArray { .. })
    ));
}

/// An array read by position is the one read by name, with the same errors.
#[test]
fn arrays_by_position_are_arrays_by_name() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("a", &[1u32, 2, 3]).unwrap();
    w.write_array("b", &[4u64]).unwrap();
    w.write_array::<u8>("empty", &[]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    let idx = Index::open(&dir).unwrap();
    for name in ["a", "b", "empty"] {
        let p = idx.position(name).unwrap();
        assert_eq!(idx.meta().arrays[p].name, name);
    }
    let a = idx.position("a").unwrap();
    let b = idx.position("b").unwrap();
    let empty = idx.position("empty").unwrap();
    assert_eq!(
        idx.array_at::<u32>(a).unwrap().as_ptr(),
        idx.array::<u32>("a").unwrap().as_ptr()
    );
    assert_eq!(idx.array_at::<u64>(b).unwrap(), &[4]);
    assert_eq!(idx.array_at::<u8>(empty).unwrap(), [0u8; 0]);
    assert!(matches!(
        idx.array_at::<u64>(a),
        Err(IndexError::TypeMismatch { .. })
    ));
    assert!(matches!(
        idx.array_at::<u32>(99),
        Err(IndexError::NoSuchArray { .. })
    ));
    assert_eq!(idx.position("missing"), None);
}

#[test]
fn a_full_disk_is_its_own_error() {
    let path = Path::new("/index/a.bin");
    let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
    assert!(matches!(
        create_err(path, 42, full),
        IndexError::NoSpace { path: p, bytes: 42 } if p == path
    ));
    #[cfg(target_os = "linux")]
    assert!(matches!(
        create_err(path, 42, std::io::Error::from_raw_os_error(libc::ENOSPC)),
        IndexError::NoSpace { .. }
    ));
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    assert!(matches!(
        create_err(path, 42, denied),
        IndexError::Io { path: p, .. } if p == path
    ));
}

/// The space is reserved with the asked length. Allocated blocks are not checked: the test
/// folder's file system may not reserve space, and then the file is sparse.
#[cfg(target_os = "linux")]
#[test]
fn reserved_file_arrays_have_their_length() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    let mut a = w.array::<u64>("reserved", 1 << 19).unwrap();
    assert_eq!(
        std::fs::metadata(dir.join("reserved.bin")).unwrap().len(),
        4 << 20
    );
    assert!(a.iter().all(|&x| x == 0));
    a[(1 << 19) - 1] = 7;
    drop(a);
    w.finish(Stage::Graph, &()).unwrap();
    assert_eq!(
        Index::open(&dir).unwrap().array::<u64>("reserved").unwrap()[(1 << 19) - 1],
        7
    );
}

#[test]
fn scratch_arrays_live_in_files_outside_the_index() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("kept", &[1u32, 2]).unwrap();
    // A scratch name may repeat an array's; truncating it leaves the array's length alone.
    let mut s = w.scratch_array::<u32>("kept", 1000).unwrap();
    let file = dir.join("kept.scratch");
    assert!(file.exists());
    assert!(s.iter().all(|&x| x == 0));
    for (i, x) in s.iter_mut().enumerate() {
        *x = u32::try_from(i).unwrap();
    }
    assert_eq!(&s[..], values_u32(1000).as_slice());
    s.truncate(10);
    assert_eq!(&s[..], values_u32(10).as_slice());
    assert!(!w.has_array("nope") && w.has_array("kept"));
    drop(s);
    assert!(!file.exists());
    assert!(matches!(
        w.scratch_array::<u8>("Bad", 1),
        Err(IndexError::InvalidName { .. })
    ));
    let empty = w.scratch_array::<u64>("empty", 0).unwrap();
    assert!(empty.is_empty());
    drop(empty);
    let meta = w.finish(Stage::Graph, &()).unwrap();
    assert_eq!(meta.arrays.len(), 1);
    assert_eq!(meta.array("kept").unwrap().len, 2);
    let json = std::fs::read_to_string(dir.join(META_FILE)).unwrap();
    assert!(!json.contains("scratch") && !json.contains("empty"));
    assert!(!dir.join("empty.scratch").exists());
}

#[test]
fn scratch_places_arrays_in_ram_or_files() {
    use crate::{Backing, Placement, Scratch};
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    assert_eq!(Scratch::ram().placement(), Placement::Ram);
    assert_eq!(Scratch::RAM.placement(), Placement::Ram);
    assert_eq!(Scratch::default().placement(), Placement::Ram);
    let files = Scratch::files(&w);
    assert_eq!(files.placement(), Placement::File);

    let mut r = Scratch::ram()
        .array::<u32>("s", 100, Backing::Heap)
        .unwrap();
    let mut f = files.array::<u32>("s", 100, Backing::Heap).unwrap();
    assert_eq!(r.placement(), Placement::Ram);
    assert_eq!(f.placement(), Placement::File);
    for c in [&mut r, &mut f] {
        assert_eq!(c.len(), 100);
        assert!(c.iter().all(|&x| x == 0));
        c[99] = 5;
        c.truncate(50);
        assert_eq!(c.len(), 50);
    }
    assert!(dir.join("s.scratch").exists());
    drop((r, f));
    assert!(!dir.join("s.scratch").exists());
    w.finish(Stage::Graph, &()).unwrap();
}

#[test]
fn extending_removes_stray_scratch_files() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = folder(&tmp);
    let w = new_writer(&dir);
    w.write_array("a", &[1u32]).unwrap();
    w.finish(Stage::Graph, &()).unwrap();
    std::fs::write(dir.join("x.scratch"), b"left by a crash").unwrap();
    let w = IndexWriter::extend(&dir, WriterOptions::default()).unwrap();
    assert!(!dir.join("x.scratch").exists());
    assert!(dir.join("a.bin").exists());
    drop(w);
}
