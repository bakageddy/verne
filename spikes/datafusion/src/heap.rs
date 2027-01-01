//! Column source: one fixed-width column per attribute, indexed by object id.
//!
//! Every column is an Arrow `Buffer`. On native it wraps a read-only memory map
//! (zero-copy); on wasm (or in tests) it wraps a `Vec` in RAM. Table code only
//! sees `Buffer`s, so both backends share one code path.

use std::sync::{Arc, OnceLock};

use datafusion::arrow::buffer::Buffer;

/// Sentinel stored in `dominator_id` for objects dominated by the virtual root.
pub const NO_DOMINATOR: u32 = u32::MAX;

#[derive(Debug, Clone)]
pub struct Heap {
    pub n: usize,
    pub class_id: Buffer, // u32 x n
    pub shallow: Buffer,  // u32 x n
    pub retained: Buffer, // u64 x n
    pub idom: Buffer,     // u32 x n
    pub subtree: Buffer,  // u32 x n
    pub out_off: Buffer,  // u64 x (n + 1)
    pub out_edges: Buffer, // u32 x edges
    pub class_names: Arc<Vec<String>>,
    /// Objects per class, computed on first use (the real index stores it).
    pub class_counts: Arc<OnceLock<Vec<u64>>>,
}

pub const FILES: [&str; 7] = [
    "class_id.u32",
    "shallow.u32",
    "retained.u64",
    "idom.u32",
    "subtree.u32",
    "out_off.u64",
    "out_edges.u32",
];

impl Heap {
    pub fn u32s(b: &Buffer) -> &[u32] {
        b.typed_data::<u32>()
    }
    pub fn u64s(b: &Buffer) -> &[u64] {
        b.typed_data::<u64>()
    }
    pub fn subtree_of(&self, id: u32) -> u32 {
        Self::u32s(&self.subtree)[id as usize]
    }
    pub fn class_count(&self, class: u32) -> u64 {
        let counts = self.class_counts.get_or_init(|| {
            let mut c = vec![0u64; self.class_names.len().max(1)];
            for &k in Self::u32s(&self.class_id) {
                if let Some(slot) = c.get_mut(k as usize) {
                    *slot += 1;
                }
            }
            c
        });
        counts.get(class as usize).copied().unwrap_or(0)
    }
    pub fn edge_count(&self) -> usize {
        self.out_edges.len() / 4
    }

    /// Build a heap from columns already in RAM (wasm path, tests).
    #[allow(clippy::too_many_arguments)]
    pub fn from_vecs(
        class_id: Vec<u32>,
        shallow: Vec<u32>,
        retained: Vec<u64>,
        idom: Vec<u32>,
        subtree: Vec<u32>,
        out_off: Vec<u64>,
        out_edges: Vec<u32>,
        class_names: Vec<String>,
    ) -> Self {
        Heap {
            n: class_id.len(),
            class_id: Buffer::from_vec(class_id),
            shallow: Buffer::from_vec(shallow),
            retained: Buffer::from_vec(retained),
            idom: Buffer::from_vec(idom),
            subtree: Buffer::from_vec(subtree),
            out_off: Buffer::from_vec(out_off),
            out_edges: Buffer::from_vec(out_edges),
            class_names: Arc::new(class_names),
            class_counts: Default::default(),
        }
    }

    /// A tiny hand-made heap for unit tests and the wasm smoke build.
    ///
    /// ```text
    /// 0 (root)        retained 16+24+8+32 = 80
    /// ├─ 1            retained 24+8 = 32
    /// │  └─ 2
    /// └─ 3            retained 32
    /// 4 (root)        retained 40
    /// ```
    pub fn tiny() -> Self {
        Heap::from_vecs(
            vec![0, 1, 1, 2, 0],
            vec![16, 24, 8, 32, 40],
            vec![80, 32, 8, 32, 40],
            vec![NO_DOMINATOR, 0, 1, 0, NO_DOMINATOR],
            vec![4, 2, 1, 1, 1],
            vec![0, 2, 3, 4, 5, 6],
            vec![1, 3, 2, 0, 0, 0],
            vec!["java.lang.Object".into(), "java.lang.String".into(), "byte[]".into()],
        )
    }
}

#[cfg(feature = "native")]
pub mod mmap {
    use super::*;
    use std::{fs::File, path::Path, ptr::NonNull};

    fn map(path: &Path) -> std::io::Result<Buffer> {
        let file = File::open(path)?;
        // SAFETY: the index files are written once by the generator and never
        // modified while mapped (the real verne-store gives the same guarantee).
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        let len = mmap.len();
        if len == 0 {
            return Ok(Buffer::from_vec(Vec::<u8>::new()));
        }
        let ptr = NonNull::new(mmap.as_ptr() as *mut u8).expect("mmap pointer is non-null");
        // SAFETY: ptr/len describe the mapping, which `owner` keeps alive for as
        // long as any Buffer (or slice of it) exists.
        Ok(unsafe { Buffer::from_custom_allocation(ptr, len, Arc::new(mmap)) })
    }

    impl Heap {
        pub fn open(dir: &Path) -> std::io::Result<Self> {
            let m = |name: &str| map(&dir.join(name));
            let class_id = m(FILES[0])?;
            let names = std::fs::read_to_string(dir.join("class_names.txt"))?;
            Ok(Heap {
                n: class_id.len() / 4,
                class_id,
                shallow: m(FILES[1])?,
                retained: m(FILES[2])?,
                idom: m(FILES[3])?,
                subtree: m(FILES[4])?,
                out_off: m(FILES[5])?,
                out_edges: m(FILES[6])?,
                class_names: Arc::new(names.lines().map(str::to_owned).collect()),
                class_counts: Default::default(),
            })
        }
    }
}
