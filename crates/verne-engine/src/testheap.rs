//! Small dumps written with the testkit builder and indexed in memory, for the tests of the
//! queries over [`verne_index::HeapView`]. Objects are named by their dump addresses; the
//! index's ids come from [`Built::id`].

#![allow(dead_code, clippy::unwrap_used, clippy::indexing_slicing)]

use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
use verne_hprof::{BasicType, GcRoot, GcRootKind, IdSize, LoadClass, Value};
use verne_index::{HeapIndex, HeapView, IndexOptions, Scan, build_index, scan};
use verne_store::MemorySource;

pub(crate) const C_OBJECT: u64 = 0x100;
pub(crate) const C_CLASS: u64 = 0x108;
pub(crate) const C_LOADER: u64 = 0x110;
pub(crate) const C_OBJECTS: u64 = 0x118;
pub(crate) const C_BYTES: u64 = 0x120;
pub(crate) const C_THREAD: u64 = 0x128;
pub(crate) const C_STRING: u64 = 0x130;

struct ClassDef {
    address: u64,
    name: String,
    superclass: u64,
    loader: u64,
    /// Own instance fields, then statics (name, referenced address).
    fields: Vec<(String, BasicType)>,
    statics: Vec<(String, u64)>,
}

enum Obj {
    Instance {
        address: u64,
        class: u64,
        values: Vec<Value>,
    },
    Array {
        address: u64,
        class: u64,
        elements: Vec<u64>,
    },
    Bytes {
        address: u64,
        len: u32,
    },
    Primitive {
        address: u64,
        ty: BasicType,
        len: u32,
        data: Vec<u8>,
    },
}

/// A heap to write.
pub(crate) struct TestHeap {
    classes: Vec<ClassDef>,
    objects: Vec<Obj>,
    roots: Vec<GcRoot>,
    next: u64,
}

impl TestHeap {
    /// `java.lang.Object`, `Class`, `ClassLoader`, `Object[]`, `byte[]`, `Thread` and `String`
    /// (with no fields) exist from the start.
    pub(crate) fn new() -> Self {
        let mut h = Self {
            classes: Vec::new(),
            objects: Vec::new(),
            roots: Vec::new(),
            next: 0x10_0000,
        };
        h.class_at(C_OBJECT, "java.lang.Object", 0, &[]);
        h.class_at(C_CLASS, "java.lang.Class", C_OBJECT, &[]);
        h.class_at(C_LOADER, "java.lang.ClassLoader", C_OBJECT, &["parent"]);
        h.class_at(C_OBJECTS, "java.lang.Object[]", C_OBJECT, &[]);
        h.class_at(C_BYTES, "byte[]", C_OBJECT, &[]);
        h.class_at(C_THREAD, "java.lang.Thread", C_OBJECT, &[]);
        h.class_at(C_STRING, "java.lang.String", C_OBJECT, &[]);
        h
    }

    fn fresh(&mut self) -> u64 {
        self.next += 0x10;
        self.next
    }

    fn class_at(&mut self, address: u64, name: &str, superclass: u64, fields: &[&str]) {
        let fields: Vec<(&str, BasicType)> =
            fields.iter().map(|&f| (f, BasicType::Object)).collect();
        self.typed_class_at(address, name, superclass, &fields);
    }

    fn typed_class_at(
        &mut self,
        address: u64,
        name: &str,
        superclass: u64,
        fields: &[(&str, BasicType)],
    ) {
        self.classes.push(ClassDef {
            address,
            name: name.to_owned(),
            superclass,
            loader: 0,
            fields: fields.iter().map(|&(f, t)| (f.to_owned(), t)).collect(),
            statics: Vec::new(),
        });
    }

    /// A class with fields of any type; returns its address.
    pub(crate) fn typed_class(
        &mut self,
        name: &str,
        superclass: u64,
        fields: &[(&str, BasicType)],
    ) -> u64 {
        let a = self.fresh();
        self.typed_class_at(a, name, superclass, fields);
        a
    }

    /// Replaces the instance fields `class` declares.
    pub(crate) fn set_fields(&mut self, class: u64, fields: &[(&str, BasicType)]) {
        self.classes
            .iter_mut()
            .find(|c| c.address == class)
            .unwrap()
            .fields = fields.iter().map(|&(f, t)| (f.to_owned(), t)).collect();
    }

    /// The address of the class named `name`, if one was defined.
    pub(crate) fn class_named(&self, name: &str) -> Option<u64> {
        self.classes
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.address)
    }

    /// An instance of `class` with field values of any type (its class's own fields, then
    /// each superclass's).
    pub(crate) fn typed_object(&mut self, class: u64, values: &[Value]) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Instance {
            address: a,
            class,
            values: values.to_vec(),
        });
        a
    }

    /// An object array of class `class` (`T[]`, defined with [`TestHeap::class`]).
    pub(crate) fn typed_array(&mut self, class: u64, elements: &[u64]) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Array {
            address: a,
            class,
            elements: elements.to_vec(),
        });
        a
    }

    /// A primitive array of `len` elements of `ty` with raw big-endian `data` (its class is
    /// made by the index, by name).
    pub(crate) fn primitive(&mut self, ty: BasicType, len: u32, data: &[u8]) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Primitive {
            address: a,
            ty,
            len,
            data: data.to_vec(),
        });
        a
    }

    /// A `char[]` holding `text` (UTF-16, big-endian as HPROF writes it).
    pub(crate) fn chars(&mut self, text: &str) -> u64 {
        let units: Vec<u16> = text.encode_utf16().collect();
        let data: Vec<u8> = units.iter().flat_map(|u| u.to_be_bytes()).collect();
        self.primitive(BasicType::Char, u32::try_from(units.len()).unwrap(), &data)
    }

    /// A `byte[]` holding `data`.
    pub(crate) fn byte_array(&mut self, data: &[u8]) -> u64 {
        self.primitive(BasicType::Byte, u32::try_from(data.len()).unwrap(), data)
    }

    /// A class (Java name, `a.b.C`) with reference fields `fields`; returns its address.
    pub(crate) fn class(&mut self, name: &str, superclass: u64, fields: &[&str]) -> u64 {
        let a = self.fresh();
        self.class_at(a, name, superclass, fields);
        a
    }

    /// Makes `loader` the class loader of `class`.
    pub(crate) fn set_loader(&mut self, class: u64, loader: u64) {
        self.classes
            .iter_mut()
            .find(|c| c.address == class)
            .unwrap()
            .loader = loader;
    }

    /// A static reference field of `class`.
    pub(crate) fn static_ref(&mut self, class: u64, name: &str, target: u64) {
        self.classes
            .iter_mut()
            .find(|c| c.address == class)
            .unwrap()
            .statics
            .push((name.to_owned(), target));
    }

    /// An instance of `class`; `refs` are its fields' values (its class's own fields, then
    /// each superclass's), 0 for null.
    pub(crate) fn object(&mut self, class: u64, refs: &[u64]) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Instance {
            address: a,
            class,
            values: refs.iter().map(|&r| Value::Object(r)).collect(),
        });
        a
    }

    /// An `Object[]` with these elements.
    pub(crate) fn array(&mut self, elements: &[u64]) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Array {
            address: a,
            class: C_OBJECTS,
            elements: elements.to_vec(),
        });
        a
    }

    /// A `byte[]` of `len` bytes.
    pub(crate) fn bytes(&mut self, len: u32) -> u64 {
        let a = self.fresh();
        self.objects.push(Obj::Bytes { address: a, len });
        a
    }

    pub(crate) fn root(&mut self, kind: GcRootKind, object: u64) {
        self.roots.push(GcRoot {
            kind,
            object_id: object,
            thread_serial: None,
            frame: None,
            jni_global_ref_id: None,
            stack_trace_serial: None,
        });
    }

    /// A thread object (a `java.lang.Thread`) with serial `serial`, as a thread-object root.
    pub(crate) fn thread(&mut self, serial: u32) -> u64 {
        let t = self.object(C_THREAD, &[]);
        self.roots.push(GcRoot {
            kind: GcRootKind::ThreadObject,
            object_id: t,
            thread_serial: Some(serial),
            frame: None,
            jni_global_ref_id: None,
            stack_trace_serial: Some(0),
        });
        t
    }

    /// A Java-frame root of thread `serial` (an edge from its thread object in the index).
    pub(crate) fn local(&mut self, serial: u32, object: u64) {
        self.roots.push(GcRoot {
            kind: GcRootKind::JavaFrame,
            object_id: object,
            thread_serial: Some(serial),
            frame: Some(0),
            jni_global_ref_id: None,
            stack_trace_serial: None,
        });
    }

    fn write(&self) -> Vec<u8> {
        let mut b = HprofBuilder::new(IdSize::U8);
        let mut next_string = 1u64;
        let mut field_ids: Vec<(String, u64)> = Vec::new();
        let mut string_id = |b: &mut HprofBuilder, s: &str| {
            if let Some(&(_, id)) = field_ids.iter().find(|(n, _)| n == s) {
                return id;
            }
            next_string += 1;
            b.utf8(next_string, s);
            field_ids.push((s.to_owned(), next_string));
            next_string
        };
        for (serial, c) in (1u32..).zip(&self.classes) {
            let jvm = jvm_name(&c.name);
            let name = string_id(&mut b, &jvm);
            b.load_class(&LoadClass {
                class_serial: serial,
                class_id: c.address,
                stack_trace_serial: 0,
                name_id: name,
            });
        }
        let mut specs = Vec::new();
        for c in &self.classes {
            let fields: Vec<(u64, BasicType)> = c
                .fields
                .iter()
                .map(|(f, t)| (string_id(&mut b, f), *t))
                .collect();
            let statics: Vec<(u64, Value)> = c
                .statics
                .iter()
                .map(|(n, t)| (string_id(&mut b, n), Value::Object(*t)))
                .collect();
            specs.push((c, fields, statics));
        }
        b.begin_segment();
        for (c, fields, statics) in &specs {
            b.class_dump(&ClassDumpSpec {
                class_id: c.address,
                super_class_id: c.superclass,
                class_loader_id: c.loader,
                instance_size: fields
                    .iter()
                    .map(|&(_, t)| u32::from(t.size(IdSize::U8)))
                    .sum(),
                instance_fields: fields,
                static_fields: statics,
                ..ClassDumpSpec::default()
            });
        }
        for o in &self.objects {
            match o {
                Obj::Instance {
                    address,
                    class,
                    values,
                } => {
                    b.instance(*address, 0, *class, values);
                }
                Obj::Array {
                    address,
                    class,
                    elements,
                } => {
                    b.object_array(*address, 0, *class, elements);
                }
                Obj::Bytes { address, len } => {
                    let data = vec![0u8; *len as usize];
                    b.primitive_array_raw(*address, 0, BasicType::Byte, *len, &data);
                }
                Obj::Primitive {
                    address,
                    ty,
                    len,
                    data,
                } => {
                    b.primitive_array_raw(*address, 0, *ty, *len, data);
                }
            }
        }
        for r in &self.roots {
            b.root(r);
        }
        b.end_segment().heap_dump_end();
        b.finish()
    }

    /// Writes the dump and indexes it (both stages).
    pub(crate) fn build(&self) -> Built {
        let src = MemorySource::new(self.write());
        let scan = scan(&src).unwrap();
        let index = build_index(&src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
        Built { src, scan, index }
    }
}

/// `a.b.C` as the JVM writes it (`a/b/C`; arrays `[B`, `[La/b/C;`).
fn jvm_name(name: &str) -> String {
    let mut base = name;
    let mut dims = 0;
    while let Some(b) = base.strip_suffix("[]") {
        base = b;
        dims += 1;
    }
    if dims == 0 {
        return base.replace('.', "/");
    }
    let elem = match base {
        "byte" => "B".to_owned(),
        "int" => "I".to_owned(),
        "long" => "J".to_owned(),
        "char" => "C".to_owned(),
        "boolean" => "Z".to_owned(),
        "short" => "S".to_owned(),
        "float" => "F".to_owned(),
        "double" => "D".to_owned(),
        _ => format!("L{};", base.replace('.', "/")),
    };
    format!("{}{elem}", "[".repeat(dims))
}

/// A dump indexed in memory.
pub(crate) struct Built {
    pub(crate) src: MemorySource,
    pub(crate) scan: Scan,
    pub(crate) index: HeapIndex,
}

impl Built {
    /// The view with the full stage.
    pub(crate) fn view(&self) -> HeapView<'_> {
        self.index.view(&self.scan.strings).unwrap()
    }

    /// The view as if only the graph stage existed.
    pub(crate) fn graph_view(&self) -> HeapView<'_> {
        let mut v = self.view();
        v.full = None;
        v
    }

    /// The id of the object at `address`.
    pub(crate) fn id(&self, address: u64) -> u32 {
        self.view().address_index.raw_id(address).unwrap()
    }

    /// The class index of the class at `address`.
    pub(crate) fn class(&self, address: u64) -> u32 {
        self.id(address)
    }
}

/// A small pseudo-random generator for the randomised tests.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, n: u32) -> u32 {
        u32::try_from(self.next() % u64::from(n.max(1))).unwrap()
    }
}

/// A random heap: `n` objects of three classes (two reference fields each; two packages, two
/// loaders) and `Object[]` arrays, random references, a few roots and a thread with locals.
/// Returns the heap and the objects' addresses.
pub(crate) fn random_heap(rng: &mut Rng, n: u32) -> (TestHeap, Vec<u64>) {
    let mut h = TestHeap::new();
    let lc = h.class("com.example.Loader", C_LOADER, &[]);
    let classes = [
        h.class("com.example.a.Alpha", C_OBJECT, &["x", "y"]),
        h.class("com.example.a.Beta", C_OBJECT, &["x", "y"]),
        h.class("com.example.b.Gamma", C_OBJECT, &["x", "y"]),
    ];
    // Addresses are handed out in order, so they are known before the objects are written.
    let base = h.next;
    let addr = |i: u32| base + 0x10 * (u64::from(i) + 1);
    let mut addrs = Vec::new();
    for i in 0..n {
        let pick = |rng: &mut Rng| {
            if rng.below(4) == 0 {
                0
            } else {
                addr(rng.below(n))
            }
        };
        let a = if rng.below(5) == 0 {
            let len = rng.below(4);
            let elems: Vec<u64> = (0..len).map(|_| pick(rng)).collect();
            h.array(&elems)
        } else {
            let c = classes[rng.below(3) as usize];
            let refs = [pick(rng), pick(rng)];
            h.object(c, &refs)
        };
        assert_eq!(a, addr(i));
        addrs.push(a);
    }
    let loader = h.object(lc, &[0]);
    h.root(GcRootKind::JniGlobal, loader);
    h.set_loader(classes[2], loader);
    for _ in 0..=rng.below(3) {
        let r = addrs[rng.below(n) as usize];
        h.root(GcRootKind::JniGlobal, r);
    }
    if rng.below(2) == 0 {
        h.thread(1);
        for _ in 0..=rng.below(2) {
            let r = addrs[rng.below(n) as usize];
            h.local(1, r);
        }
    }
    (h, addrs)
}
