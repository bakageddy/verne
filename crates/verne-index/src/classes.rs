//! The class table: every class of the dump, with the layout pass 2 needs to find reference
//! fields, and MAT's shallow sizes.
//!
//! Class index = position in this table = raw id of the class object. Dumped classes come first,
//! in `CLASS_DUMP` order, then placeholder classes in the order MAT creates them
//! (`HprofParserHandlerImpl.createRequiredFakeClasses`):
//!
//! 1. `java.lang.Class` and `java.lang.ClassLoader`, if the dump has no class of that name;
//! 2. classes of object arrays whose class id has no `CLASS_DUMP` (`unknown-class-N[]`);
//! 3. primitive array classes (`int[]`, ...) that instances need but no class has that name;
//! 4. classes of instances, and superclasses of dumped classes, with no `CLASS_DUMP`
//!    (`unknown-class-N`, with `int`/`short`/`byte` fields covering the instance size MAT
//!    derives: the field bytes of the last instance, else the subclass's instance size minus its
//!    own fields).
//!
//! Placeholders created for a class id take that id as address; the others get the lowest free
//! multiple of the object alignment. Their superclass is `java.lang.Object` and their loader the
//! system class loader (0). MAT numbers `unknown-class-N` in hash-map order; verne numbers them
//! in first-need order, so names of placeholder classes can differ from MAT's.

use verne_hprof::{BasicType, FieldDecl, IdSize};

use crate::address::{AddressBitmap, ClassAddressMap};
use crate::error::IndexError;
use crate::pass1::{ClassDumpRecord, IdMap, Pass1, StaticValue};
use crate::scan::Scan;

/// One class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassInfo {
    /// Address of the class object (`CLASS_DUMP` class id).
    pub address: u64,
    /// Java display name (`java.lang.String`, `int[]`, `java.lang.String[][]`).
    pub name: String,
    /// `UTF8` id of the name from `LOAD_CLASS`, if any.
    pub name_id: Option<u64>,
    /// Superclass address (0 for none).
    pub super_address: u64,
    /// Superclass index.
    pub super_index: Option<u32>,
    /// Class loader address as dumped (0 for the bootstrap loader).
    pub loader_address: u64,
    /// Instance size as the JVM declares it (0 for placeholders).
    pub declared_instance_size: u32,
    /// Declared instance fields of this class only. Placeholder fields have name id 0.
    pub fields: Box<[FieldDecl]>,
    pub statics: Box<[StaticValue]>,
    pub is_array: bool,
    pub placeholder: bool,
    /// MAT's shallow size of one instance (`calculateInstanceSize`); for array classes, the
    /// element size of object arrays (the reference size).
    pub instance_shallow: u32,
    /// MAT's shallow size of the class object (`calculateClassSize`: static fields, aligned).
    pub class_shallow: u32,
    /// Bytes of instance field data the class hierarchy declares (HPROF layout, identifier-sized
    /// references).
    pub field_bytes: u32,
    pub(crate) ref_start: u32,
    pub(crate) ref_len: u32,
}

/// All classes with their reference layouts.
#[derive(Debug, Clone)]
pub struct ClassTable {
    pub classes: Vec<ClassInfo>,
    /// Flattened reference-field offsets of every class, concatenated.
    pub(crate) ref_offsets: Vec<u32>,
    pub java_lang_class: u32,
    pub java_lang_class_loader: u32,
    pub java_lang_object: Option<u32>,
    /// Class of primitive arrays by element type, indexed by [`BasicType::index`].
    pub(crate) primitive_arrays: [Option<u32>; 9],
    /// `CLASS_DUMP` records whose address was already dumped (the first one wins lookups).
    pub duplicate_class_dumps: u64,
    /// Placeholder classes created.
    pub placeholders: u32,
}

/// Converts a JVM class name (`java/lang/String`, `[I`, `[[Ljava/lang/Object;`) to the Java
/// display name MAT uses (`java.lang.String`, `int[]`, `java.lang.Object[][]`).
pub fn display_name(raw: &[u8]) -> String {
    let s = String::from_utf8_lossy(raw);
    let dims = s.bytes().take_while(|&b| b == b'[').count();
    if dims == 0 {
        return s.replace('/', ".");
    }
    let e = s.get(dims..).unwrap_or_default();
    let base = match e {
        "Z" => "boolean",
        "B" => "byte",
        "C" => "char",
        "S" => "short",
        "I" => "int",
        "J" => "long",
        "F" => "float",
        "D" => "double",
        _ => e
            .strip_prefix('L')
            .and_then(|x| x.strip_suffix(';'))
            .unwrap_or(e),
    };
    let mut out = base.replace('/', ".");
    for _ in 0..dims {
        out.push_str("[]");
    }
    out
}

/// Display name of the array class for primitive element type `ty`.
pub const fn primitive_array_name(ty: BasicType) -> &'static str {
    match ty {
        BasicType::Boolean => "boolean[]",
        BasicType::Char => "char[]",
        BasicType::Float => "float[]",
        BasicType::Double => "double[]",
        BasicType::Byte => "byte[]",
        BasicType::Short => "short[]",
        BasicType::Int => "int[]",
        BasicType::Long => "long[]",
        BasicType::Object => "java.lang.Object[]",
    }
}

const fn align_up(n: u64, to: u64) -> u64 {
    if to == 0 {
        return n;
    }
    let r = n % to;
    if r == 0 { n } else { n + to - r }
}

/// Size of a field in HPROF instance data (references are identifier-sized).
fn hprof_size(ty: BasicType, id_size: IdSize) -> u32 {
    u32::from(ty.size(id_size))
}

/// Size MAT counts for a field in the heap (references are `ref_size`).
fn heap_size(ty: BasicType, ref_size: u32) -> u64 {
    if ty == BasicType::Object {
        u64::from(ref_size)
    } else {
        u64::from(ty.size(IdSize::U4))
    }
}

fn placeholder_fields(size: u32) -> Box<[FieldDecl]> {
    let mut f = Vec::new();
    for _ in 0..size / 4 {
        f.push(FieldDecl {
            name_id: 0,
            ty: BasicType::Int,
        });
    }
    if size & 2 != 0 {
        f.push(FieldDecl {
            name_id: 0,
            ty: BasicType::Short,
        });
    }
    if size & 1 != 0 {
        f.push(FieldDecl {
            name_id: 0,
            ty: BasicType::Byte,
        });
    }
    f.into_boxed_slice()
}

struct Builder<'a> {
    classes: Vec<ClassInfo>,
    by_address: IdMap<u32>,
    bitmap: &'a AddressBitmap,
    next_free: u64,
    align: u64,
    unknown: u32,
    /// Address of `java.lang.Object` (0 if none), the superclass of every placeholder. Looked up
    /// once: a lookup by name per placeholder was quadratic in the number of placeholders.
    object_address: u64,
}

impl Builder<'_> {
    fn find(&self, name: &str) -> Option<u32> {
        let i = self.classes.iter().position(|c| c.name == name)?;
        u32::try_from(i).ok()
    }

    fn push(&mut self, c: ClassInfo) -> Result<u32, IndexError> {
        let i = u32::try_from(self.classes.len()).map_err(|_| IndexError::TooManyObjects)?;
        self.by_address.entry(c.address).or_insert(i);
        self.classes.push(c);
        Ok(i)
    }

    /// Lowest free multiple of the alignment, as MAT picks addresses for invented classes.
    fn fresh_address(&mut self) -> u64 {
        loop {
            self.next_free += self.align;
            let a = self.next_free;
            if !self.bitmap.contains(a) && !self.by_address.contains_key(&a) {
                return a;
            }
        }
    }

    fn placeholder(&self, address: u64, name: String, fields: Box<[FieldDecl]>) -> ClassInfo {
        let super_address = self.object_address;
        let is_array = name.ends_with("[]");
        ClassInfo {
            address,
            name,
            name_id: None,
            super_address,
            super_index: None,
            loader_address: 0,
            declared_instance_size: 0,
            fields,
            statics: Box::new([]),
            is_array,
            placeholder: true,
            instance_shallow: 0,
            class_shallow: 0,
            field_bytes: 0,
            ref_start: 0,
            ref_len: 0,
        }
    }

    /// A class for a class id nothing dumped. MAT refuses ids that are other objects.
    fn require_id(&mut self, id: u64, array: bool, size: u32) -> Result<(), IndexError> {
        if self.by_address.contains_key(&id) {
            return Ok(());
        }
        if self.bitmap.contains(id) {
            return Err(IndexError::ClassIdIsNotAClass { address: id });
        }
        let n = self.unknown;
        self.unknown += 1;
        let (name, fields) = if array {
            (format!("unknown-class-{n}[]"), Box::default())
        } else {
            (format!("unknown-class-{n}"), placeholder_fields(size))
        };
        let c = self.placeholder(id, name, fields);
        self.push(c)?;
        Ok(())
    }
}

impl ClassTable {
    /// Builds the table from the scan's `LOAD_CLASS` names and pass 1's class dumps, whose
    /// field and static lists it takes over.
    ///
    /// `instance_sizes` holds, for instance classes without a `CLASS_DUMP`, the field byte
    /// length of their last instance (see [`crate::pass1`]); other classes need no entry.
    #[allow(clippy::too_many_lines, clippy::many_single_char_names)]
    pub(crate) fn build(
        scan: &Scan,
        p1: &Pass1,
        class_dumps: Vec<ClassDumpRecord>,
        instance_sizes: &IdMap<u32>,
    ) -> Result<Self, IndexError> {
        let id_size = p1.layout.id_size;
        let mut names: IdMap<u64> = IdMap::default();
        for lc in &scan.classes {
            // MAT keeps the last LOAD_CLASS name of a class id.
            names.insert(lc.class_id, lc.name_id);
        }
        let mut b = Builder {
            classes: Vec::with_capacity(class_dumps.len() + 16),
            by_address: IdMap::default(),
            bitmap: &p1.bitmap,
            next_free: 0,
            align: u64::from(p1.layout.object_alignment),
            unknown: 0,
            object_address: 0,
        };
        let mut duplicate_class_dumps = 0u64;
        for cd in class_dumps {
            let name_id = names.get(&cd.class_id).copied();
            let name = match name_id.and_then(|n| scan.strings.get(n)) {
                Some(raw) => display_name(raw),
                None => format!("unknown-name@0x{:x}", cd.class_id),
            };
            if b.by_address.contains_key(&cd.class_id) {
                duplicate_class_dumps += 1;
            }
            let is_array = name.ends_with("[]");
            b.push(ClassInfo {
                address: cd.class_id,
                name,
                name_id,
                super_address: cd.super_class_id,
                super_index: None,
                loader_address: cd.class_loader_id,
                declared_instance_size: cd.instance_size,
                fields: cd.fields,
                statics: cd.statics,
                is_array,
                placeholder: false,
                instance_shallow: 0,
                class_shallow: 0,
                field_bytes: 0,
                ref_start: 0,
                ref_len: 0,
            })?;
        }
        let dumped = b.classes.len();
        // Placeholders are never named java.lang.Object, so the dumped classes decide it.
        b.object_address = b
            .find("java.lang.Object")
            .and_then(|i| b.classes.get(usize::try_from(i).ok()?))
            .map_or(0, |c| c.address);

        // 1. java.lang.Class and java.lang.ClassLoader.
        for name in ["java.lang.Class", "java.lang.ClassLoader"] {
            if b.find(name).is_none() {
                let a = b.fresh_address();
                let c = b.placeholder(a, name.to_owned(), Box::default());
                b.push(c)?;
            }
        }
        // 2. Object array classes.
        for &id in &p1.array_classes {
            b.require_id(id, true, 0)?;
        }
        // 3. Primitive array classes, by name.
        let mut primitive_arrays = [None; 9];
        for ty in BasicType::PRIMITIVES {
            if !p1.primitive_types.get(ty.index()).copied().unwrap_or(false) {
                continue;
            }
            let name = primitive_array_name(ty);
            let idx = if let Some(i) = b.find(name) {
                i
            } else {
                let a = b.fresh_address();
                let c = b.placeholder(a, name.to_owned(), Box::default());
                b.push(c)?
            };
            if let Some(slot) = primitive_arrays.get_mut(ty.index()) {
                *slot = Some(idx);
            }
        }
        // 4. Instance classes (size known from an instance) and missing superclasses (size
        //    derived from the subclass). A known size wins.
        let mut required: Vec<(u64, u32)> = Vec::new();
        let mut required_at: IdMap<usize> = IdMap::default();
        for &id in &p1.instance_classes {
            if !b.by_address.contains_key(&id) {
                let payload = instance_sizes.get(&id).copied().unwrap_or(0);
                required_at.insert(id, required.len());
                required.push((id, payload));
            }
        }
        // A declared instance size is not backed by bytes of the file, and a placeholder gets a
        // field per 4 bytes of its size: the sizes derived from it are capped, together, at the
        // file's length, so a bogus size cannot make the table allocate without bound.
        let mut derived_budget = scan.file_len;
        for c in b.classes.iter().take(dumped) {
            if c.super_address == 0
                || b.by_address.contains_key(&c.super_address)
                || required_at.contains_key(&c.super_address)
            {
                continue;
            }
            let own: u32 = c.fields.iter().map(|f| hprof_size(f.ty, id_size)).sum();
            let size = c.declared_instance_size.saturating_sub(own);
            let size = u32::try_from(u64::from(size).min(derived_budget)).unwrap_or(0);
            derived_budget -= u64::from(size);
            required_at.insert(c.super_address, required.len());
            required.push((c.super_address, size));
        }
        for (id, size) in required {
            b.require_id(id, false, size)?;
        }

        let placeholders = u32::try_from(b.classes.len() - dumped).unwrap_or(u32::MAX);
        let mut classes = b.classes;
        let by_address = b.by_address;
        let index_of = |a: u64| by_address.get(&a).copied();
        let find = |name: &str| {
            classes
                .iter()
                .position(|c| c.name == name)
                .and_then(|i| u32::try_from(i).ok())
        };
        let java_lang_class = find("java.lang.Class").ok_or(IndexError::Internal("no Class"))?;
        let java_lang_class_loader =
            find("java.lang.ClassLoader").ok_or(IndexError::Internal("no ClassLoader"))?;
        let java_lang_object = find("java.lang.Object");

        for c in &mut classes {
            if c.super_address != 0 {
                c.super_index = index_of(c.super_address);
            }
        }

        // Layouts: own fields first, then each superclass's (HPROF instance data order).
        let n = classes.len();
        let mut ref_offsets = Vec::new();
        for i in 0..n {
            let start = u32::try_from(ref_offsets.len()).map_err(|_| IndexError::TooManyObjects)?;
            let mut offset: u32 = 0;
            let mut cur = Some(i);
            let mut depth = 0usize;
            while let Some(ci) = cur {
                depth += 1;
                if depth > n {
                    return Err(IndexError::ClassCycle {
                        address: classes.get(i).map_or(0, |c| c.address),
                    });
                }
                let Some(c) = classes.get(ci) else { break };
                for f in &c.fields {
                    if f.ty == BasicType::Object {
                        ref_offsets.push(offset);
                    }
                    offset = offset.saturating_add(hprof_size(f.ty, id_size));
                }
                cur = c
                    .super_index
                    .and_then(|s| usize::try_from(s).ok())
                    .filter(|_| c.super_address != 0);
            }
            let end = u32::try_from(ref_offsets.len()).map_err(|_| IndexError::TooManyObjects)?;
            if let Some(c) = classes.get_mut(i) {
                c.ref_start = start;
                c.ref_len = end - start;
                c.field_bytes = offset;
            }
        }

        // Shallow sizes (HprofParserHandlerImpl.calculateInstanceSize / calculateClassSize).
        let l = &p1.layout;
        let (pointer, refs, align) = (
            u64::from(l.pointer_size),
            u64::from(l.ref_size),
            u64::from(l.object_alignment),
        );
        let mut recursive: Vec<Option<u64>> = vec![None; n];
        for i in 0..n {
            // Walk up to the first class with a known (or no) superclass, then back down.
            let mut chain = Vec::new();
            let mut cur = i;
            let base = loop {
                if let Some(v) = recursive.get(cur).copied().flatten() {
                    break v;
                }
                let Some(c) = classes.get(cur) else { break 0 };
                let sup = c
                    .super_index
                    .and_then(|s| usize::try_from(s).ok())
                    .filter(|_| c.super_address != 0);
                chain.push(cur);
                if chain.len() > n {
                    return Err(IndexError::ClassCycle { address: c.address });
                }
                match sup {
                    Some(s) => cur = s,
                    None => break pointer + refs,
                }
            };
            let mut acc = base;
            for &ci in chain.iter().rev() {
                let Some(c) = classes.get(ci) else { continue };
                let has_super = c.super_address != 0 && c.super_index.is_some();
                let v = if has_super {
                    let own: u64 = c.fields.iter().map(|f| heap_size(f.ty, l.ref_size)).sum();
                    align_up(own + acc, refs)
                } else {
                    pointer + refs
                };
                if let Some(slot) = recursive.get_mut(ci) {
                    *slot = Some(v);
                }
                acc = v;
            }
        }
        for (i, c) in classes.iter_mut().enumerate() {
            let inst = if c.is_array {
                refs
            } else {
                align_up(recursive.get(i).copied().flatten().unwrap_or(0), align)
            };
            c.instance_shallow = u32::try_from(inst).unwrap_or(u32::MAX);
            let statics: u64 = c.statics.iter().map(|s| heap_size(s.ty, l.ref_size)).sum();
            c.class_shallow = u32::try_from(align_up(statics, align)).unwrap_or(u32::MAX);
        }

        Ok(Self {
            classes,
            ref_offsets,
            java_lang_class,
            java_lang_class_loader,
            java_lang_object,
            primitive_arrays,
            duplicate_class_dumps,
            placeholders,
        })
    }

    pub fn len(&self) -> usize {
        self.classes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.classes.is_empty()
    }

    pub fn get(&self, index: u32) -> Option<&ClassInfo> {
        self.classes.get(usize::try_from(index).ok()?)
    }

    /// Reference-field offsets within an instance's field bytes, own fields first, then each
    /// superclass's, in declaration order.
    pub fn ref_offsets(&self, index: u32) -> &[u32] {
        let Some(c) = self.get(index) else {
            return &[];
        };
        let (s, l) = (c.ref_start as usize, c.ref_len as usize);
        self.ref_offsets.get(s..s + l).unwrap_or_default()
    }

    /// Class of primitive arrays of element type `ty` (only for types the dump uses).
    pub fn primitive_array_class(&self, ty: BasicType) -> Option<u32> {
        self.primitive_arrays.get(ty.index()).copied().flatten()
    }

    /// Address → class index over all classes. On duplicate addresses the first index wins.
    pub fn address_map(&self) -> ClassAddressMap {
        ClassAddressMap::new(self.classes.iter().map(|c| c.address))
    }

    /// Indices of classes whose display name is `name` (several loaders may define one).
    pub fn by_name<'a>(&'a self, name: &'a str) -> impl Iterator<Item = u32> + 'a {
        self.classes
            .iter()
            .enumerate()
            .filter(move |(_, c)| c.name == name)
            .filter_map(|(i, _)| u32::try_from(i).ok())
    }
}
