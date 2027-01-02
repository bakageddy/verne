//! The server side of the protocol: holds the heap and the open sources, and answers each
//! [`Request`] with one [`Reply`].

use std::collections::HashMap;
use std::sync::Arc;

use super::dump::GetDumpInfo;
use super::proto::{
    AskKind, Envelope, Handle, PageRow, Reply, Request, RowsHead, RowsKind, decode, encode,
};
use super::{Ask, FromSpec};
use crate::adapter::Heap;
use crate::sources::Histogram;

/// An open source of any [`FromSpec`] type, as the server holds it.
trait Open: Send + Sync {
    /// Its head, under `handle`.
    fn head(&self, handle: Handle) -> Result<RowsHead, String>;
    /// Rows `start..end`, clamped to the row count.
    fn page(&self, start: u64, end: u64) -> Vec<PageRow>;
    /// The row whose key is `key`.
    fn find(&self, key: u32) -> Option<u64>;
    /// The same rows ordered by `col`, when the source sorts itself by that column.
    fn sorted(&self, col: usize, descending: bool) -> Option<Box<dyn Open>>;
}

impl<S: FromSpec> Open for S {
    fn head(&self, handle: Handle) -> Result<RowsHead, String> {
        let columns = self.columns();
        let sortable = (0..columns.len()).map(|c| self.sortable(c)).collect();
        let sort_order = self
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap_or(u32::MAX), d));
        let info = encode(&self.info()).map_err(|e| format!("cannot encode the info: {e}"))?;
        Ok(RowsHead {
            handle,
            columns,
            row_count: self.row_count(),
            sortable,
            sort_order,
            owner_sorts: self.owner_sorts(),
            info,
        })
    }

    fn page(&self, start: u64, end: u64) -> Vec<PageRow> {
        let end = end.min(self.row_count());
        let start = start.min(end);
        self.fetch(start..end)
            .into_iter()
            .zip(start..)
            .map(|(row, i)| PageRow {
                row,
                key: self.row_key(i),
                target: self.target(i),
            })
            .collect()
    }

    fn find(&self, key: u32) -> Option<u64> {
        self.row_of_key(key)
    }

    fn sorted(&self, col: usize, descending: bool) -> Option<Box<dyn Open>> {
        if self.owner_sorts() || !self.sortable(col) {
            return None;
        }
        self.sorted_by(col, descending)
            .map(|s| Box::new(s) as Box<dyn Open>)
    }
}

/// Serves one heap's sources and questions to a client that only sends messages.
#[derive(Default)]
pub(crate) struct Server {
    /// `None` until [`Server::set_heap`].
    heap: Option<Arc<Heap>>,
    open: HashMap<Handle, Box<dyn Open>>,
    /// The handle the next opened source gets.
    next: Handle,
}

fn unknown(rows: Handle) -> Reply {
    Reply::Failed(format!("no open rows with handle {rows}"))
}

impl Server {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Serves this heap from now on; every open source is dropped.
    pub(crate) fn set_heap(&mut self, heap: Arc<Heap>) {
        self.heap = Some(heap);
        self.open.clear();
    }

    /// Answers one request.
    pub(crate) fn handle(&mut self, req: Request) -> Reply {
        let Some(heap) = self.heap.clone() else {
            return Reply::Failed("no heap is open".to_owned());
        };
        match req {
            Request::OpenRows { kind, spec } => match kind {
                RowsKind::Histogram => self.open_rows::<Histogram>(&heap, &spec),
            },
            Request::Fetch { rows, start, end } => match self.open.get(&rows) {
                Some(s) => Reply::Page(s.page(start, end)),
                None => unknown(rows),
            },
            Request::SortRows {
                rows,
                col,
                descending,
            } => {
                let Some(s) = self.open.get(&rows) else {
                    return unknown(rows);
                };
                match s.sorted(usize::try_from(col).unwrap_or(usize::MAX), descending) {
                    Some(sorted) => self.insert(sorted),
                    None => Reply::Failed(format!("these rows do not sort by column {col}")),
                }
            }
            Request::RowOfKey { rows, key } => match self.open.get(&rows) {
                Some(s) => Reply::RowOfKey(s.find(key)),
                None => unknown(rows),
            },
            Request::CloseRows { rows } => match self.open.remove(&rows) {
                Some(_) => Reply::Closed,
                None => unknown(rows),
            },
            Request::Ask { kind, body } => match kind {
                AskKind::DumpInfo => answer::<GetDumpInfo>(&heap, &body),
            },
        }
    }

    /// One encoded `Envelope<Request>` in, one encoded `Envelope<Reply>` out (same id).
    pub(crate) fn handle_bytes(&mut self, msg: &[u8]) -> Vec<u8> {
        let (id, body) = match decode::<Envelope<Request>>(msg) {
            Ok(env) => (env.id, self.handle(env.body)),
            // The id leads the envelope: answer under it when it at least decodes.
            Err(e) => (
                postcard::take_from_bytes::<u64>(msg).map_or(0, |(id, _)| id),
                Reply::Failed(format!("undecodable request: {e}")),
            ),
        };
        encode(&Envelope { id, body })
            .or_else(|e| {
                encode(&Envelope {
                    id,
                    body: Reply::Failed(format!("cannot encode the reply: {e}")),
                })
            })
            .unwrap_or_default()
    }

    /// Builds an `S` from the postcard `spec` and opens it.
    fn open_rows<S: FromSpec>(&mut self, heap: &Arc<Heap>, spec: &[u8]) -> Reply {
        match decode::<S::Spec>(spec) {
            Ok(spec) => self.insert(Box::new(S::build(heap, &spec))),
            Err(e) => Reply::Failed(format!("undecodable spec: {e}")),
        }
    }

    /// Opens `src` under a fresh handle.
    fn insert(&mut self, src: Box<dyn Open>) -> Reply {
        let handle = self.next;
        let Some(next) = handle.checked_add(1) else {
            return Reply::Failed("out of handles".to_owned());
        };
        self.next = next;
        match src.head(handle) {
            Ok(head) => {
                self.open.insert(handle, src);
                Reply::Rows(head)
            }
            Err(e) => Reply::Failed(e),
        }
    }
}

/// Answers the postcard question `body` of type `A`.
fn answer<A: Ask>(heap: &Arc<Heap>, body: &[u8]) -> Reply {
    let q = match decode::<A>(body) {
        Ok(q) => q,
        Err(e) => return Reply::Failed(format!("undecodable question: {e}")),
    };
    match encode(&q.answer(heap)) {
        Ok(a) => Reply::Answer(a),
        Err(e) => Reply::Failed(format!("cannot encode the answer: {e}")),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;

    use verne_engine::{HistogramGrouping, Session};
    use verne_hprof::testkit::{ClassDumpSpec, HprofBuilder};
    use verne_hprof::{BasicType, GcRoot, GcRootKind, IdSize, LoadClass, Value};
    use verne_index::{IndexOptions, build_index, scan};
    use verne_store::MemorySource;

    use super::super::dump::{DumpInfo, GetDumpInfo};
    use super::super::proto::{Envelope, Reply, Request, RowsHead, decode, encode};
    use super::super::{Ask, FromSpec};
    use super::Server;
    use crate::adapter::{Heap, RunInfo};
    use crate::sources::{HistCol, HistInfo, HistQuery, HistScope, Histogram};
    use crate::ui::paged::RowSource;

    /// Indexes `dump` in memory (both stages).
    fn heap_of(dump: Vec<u8>) -> Arc<Heap> {
        let src = MemorySource::new(dump);
        let scan = scan(&src).unwrap();
        let index = build_index(&src, &scan, &IndexOptions::default(), &mut |_| {}).unwrap();
        let session = Session::in_memory(index, scan, Arc::new(src)).unwrap();
        Arc::new(Heap::new(session, RunInfo::default()))
    }

    /// A few classes in two packages, one with its own loader, a reference chain, an array,
    /// a `byte[]` and an object no root reaches.
    fn tiny_dump() -> Vec<u8> {
        const OBJECT: u64 = 0x100;
        const CLASS: u64 = 0x108;
        const LOADER: u64 = 0x110;
        const OBJECTS: u64 = 0x118;
        const ALPHA: u64 = 0x200;
        const BETA: u64 = 0x208;
        const MY_LOADER: u64 = 0x210;
        let classes: [(u64, &str, u64, bool); 7] = [
            (OBJECT, "java/lang/Object", 0, false),
            (CLASS, "java/lang/Class", OBJECT, false),
            (LOADER, "java/lang/ClassLoader", OBJECT, false),
            (OBJECTS, "[Ljava/lang/Object;", OBJECT, false),
            (ALPHA, "com/example/a/Alpha", OBJECT, true),
            (BETA, "com/example/b/Beta", OBJECT, true),
            (MY_LOADER, "com/example/Loader", LOADER, false),
        ];
        let mut b = HprofBuilder::new(IdSize::U8);
        let next_field = 1;
        b.utf8(next_field, "next");
        for (serial, &(id, name, _, _)) in (1u32..).zip(&classes) {
            let name_id = 0x1000 + u64::from(serial);
            b.utf8(name_id, name);
            b.load_class(&LoadClass {
                class_serial: serial,
                class_id: id,
                stack_trace_serial: 0,
                name_id,
            });
        }
        let loader = 0x5000;
        b.begin_segment();
        for &(id, _, superclass, has_next) in &classes {
            let fields: &[(u64, BasicType)] = if has_next {
                &[(next_field, BasicType::Object)]
            } else {
                &[]
            };
            b.class_dump(&ClassDumpSpec {
                class_id: id,
                super_class_id: superclass,
                class_loader_id: if id == BETA { loader } else { 0 },
                instance_size: if has_next { 8 } else { 0 },
                instance_fields: fields,
                static_fields: &[],
                ..ClassDumpSpec::default()
            });
        }
        let (a1, a2, a3, b1, b2, arr, bytes) =
            (0x6000, 0x6010, 0x6020, 0x6030, 0x6040, 0x6050, 0x6060);
        b.instance(loader, 0, MY_LOADER, &[]);
        b.instance(a1, 0, ALPHA, &[Value::Object(a2)]);
        b.instance(a2, 0, ALPHA, &[Value::Object(a3)]);
        b.instance(a3, 0, ALPHA, &[Value::Object(0)]);
        b.instance(b1, 0, BETA, &[Value::Object(bytes)]);
        b.instance(b2, 0, BETA, &[Value::Object(a1)]);
        b.object_array(arr, 0, OBJECTS, &[a1, b1]);
        b.primitive_array_raw(bytes, 0, BasicType::Byte, 100, &[0u8; 100]);
        for object in [arr, loader] {
            b.root(&GcRoot {
                kind: GcRootKind::JniGlobal,
                object_id: object,
                thread_serial: None,
                frame: None,
                jni_global_ref_id: None,
                stack_trace_serial: None,
            });
        }
        b.end_segment().heap_dump_end();
        b.finish()
    }

    /// Sends `req` through the codec with a fresh id; checks the reply carries it.
    fn call(server: &mut Server, id: &mut u64, req: Request) -> Reply {
        *id += 1;
        let msg = encode(&Envelope { id: *id, body: req }).unwrap();
        let env: Envelope<Reply> = decode(&server.handle_bytes(&msg)).unwrap();
        assert_eq!(env.id, *id);
        env.body
    }

    fn open(server: &mut Server, id: &mut u64, q: &HistQuery) -> RowsHead {
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: encode(q).unwrap(),
        };
        match call(server, id, req) {
            Reply::Rows(head) => head,
            r => panic!("{q:?}: {r:?}"),
        }
    }

    fn failed(r: &Reply) -> bool {
        matches!(r, Reply::Failed(_))
    }

    /// Opens `q` through the server and checks every fact and row against the direct build.
    fn compare(server: &mut Server, heap: &Arc<Heap>, q: &HistQuery, id: &mut u64) {
        let direct = Histogram::build(Arc::clone(heap), q);
        let rows = open(server, id, q);
        let columns = direct.columns();
        assert_eq!(rows.columns.len(), columns.len(), "{q:?}");
        for (got, want) in rows.columns.iter().zip(&columns) {
            assert_eq!(got.name, want.name);
            assert_eq!(got.width.to_bits(), want.width.to_bits());
            assert_eq!(got.kind, want.kind);
            assert_eq!(got.flex, want.flex);
        }
        let n = direct.row_count();
        assert_eq!(rows.row_count, n, "{q:?}");
        let sortable: Vec<bool> = (0..columns.len()).map(|c| direct.sortable(c)).collect();
        assert_eq!(rows.sortable, sortable, "{q:?}");
        let order = direct
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap(), d));
        assert_eq!(rows.sort_order, order, "{q:?}");
        assert_eq!(rows.owner_sorts, direct.owner_sorts());
        assert_eq!(decode::<HistInfo>(&rows.info).unwrap(), direct.info());

        // Pages that do not divide the rows evenly, the last one past the end.
        let step = 3;
        let mut start = 0;
        while start < n {
            let req = Request::Fetch {
                rows: rows.handle,
                start,
                end: start + step,
            };
            let Reply::Page(page) = call(server, id, req) else {
                panic!("fetch {start}");
            };
            let want = direct.fetch(start..(start + step).min(n));
            assert_eq!(page.len(), want.len(), "{q:?} at {start}");
            for ((got, want), i) in page.iter().zip(&want).zip(start..) {
                assert_eq!(got.row.cells, want.cells, "{q:?} row {i}");
                assert_eq!(got.row.kind, want.kind, "{q:?} row {i}");
                assert_eq!(got.key, direct.row_key(i), "{q:?} row {i}");
                assert_eq!(got.target, direct.target(i), "{q:?} row {i}");
                if let Some(key) = got.key {
                    let req = Request::RowOfKey {
                        rows: rows.handle,
                        key,
                    };
                    let Reply::RowOfKey(row) = call(server, id, req) else {
                        panic!("row of key {key}");
                    };
                    assert_eq!(row, direct.row_of_key(key));
                }
            }
            start += step;
        }
        let req = Request::RowOfKey {
            rows: rows.handle,
            key: 0x7fff_0000,
        };
        let Reply::RowOfKey(row) = call(server, id, req) else {
            panic!("row of a missing key");
        };
        assert_eq!(row, direct.row_of_key(0x7fff_0000));
        let req = Request::CloseRows { rows: rows.handle };
        assert!(matches!(call(server, id, req), Reply::Closed));
    }

    #[test]
    fn histogram_through_the_server_matches_the_direct_one() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let mut id = 0;
        compare(&mut server, &heap, &HistQuery::default(), &mut id);
        let filtered = HistQuery {
            sort: HistCol::Name,
            descending: false,
            filter: "example".to_owned(),
            regex: false,
            grouping: HistogramGrouping::Package,
            scope: HistScope::Heap,
        };
        compare(&mut server, &heap, &filtered, &mut id);
        // `com.example` (the loader), `com.example.a` and `com.example.b`.
        assert_eq!(
            Histogram::build(Arc::clone(&heap), &filtered).row_count(),
            3
        );
        assert!(Histogram::build(Arc::clone(&heap), &HistQuery::default()).row_count() >= 7);
        let bad_regex = HistQuery {
            filter: "(".to_owned(),
            regex: true,
            ..HistQuery::default()
        };
        compare(&mut server, &heap, &bad_regex, &mut id);
        assert!(
            Histogram::build(Arc::clone(&heap), &bad_regex)
                .error
                .is_some()
        );
    }

    #[test]
    fn dump_info_matches_the_direct_answer() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let req = Request::Ask {
            kind: GetDumpInfo::KIND,
            body: encode(&GetDumpInfo).unwrap(),
        };
        let Reply::Answer(bytes) = call(&mut server, &mut 0, req) else {
            panic!("no answer");
        };
        let got: DumpInfo = decode(&bytes).unwrap();
        assert_eq!(got, GetDumpInfo.answer(&heap));
        assert!(got.counts.objects > 0);
    }

    #[test]
    fn what_cannot_be_served_fails() {
        let heap = heap_of(tiny_dump());
        let mut server = Server::new();
        let mut id = 0;
        let q = HistQuery::default();
        // No heap yet.
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: encode(&q).unwrap(),
        };
        assert!(failed(&call(&mut server, &mut id, req)));

        server.set_heap(Arc::clone(&heap));
        // Unknown handle.
        let fetch = |rows| Request::Fetch {
            rows,
            start: 0,
            end: 10,
        };
        assert!(failed(&call(&mut server, &mut id, fetch(99))));
        // Closed handle.
        let first = open(&mut server, &mut id, &q).handle;
        let close = Request::CloseRows { rows: first };
        assert!(matches!(
            call(&mut server, &mut id, close.clone()),
            Reply::Closed
        ));
        assert!(failed(&call(&mut server, &mut id, fetch(first))));
        assert!(failed(&call(&mut server, &mut id, close)));
        // The histogram is sorted by its owner, not by the server.
        let second = open(&mut server, &mut id, &q).handle;
        assert_ne!(second, first);
        let sort = Request::SortRows {
            rows: second,
            col: 1,
            descending: true,
        };
        assert!(failed(&call(&mut server, &mut id, sort)));
        // A new heap drops the open rows; handles are not reused.
        server.set_heap(Arc::clone(&heap));
        assert!(failed(&call(&mut server, &mut id, fetch(second))));
        let third = open(&mut server, &mut id, &q).handle;
        assert!(third != first && third != second);
        // A spec, a question or a message that does not decode.
        let req = Request::OpenRows {
            kind: Histogram::KIND,
            spec: vec![0xff, 0xff],
        };
        assert!(failed(&call(&mut server, &mut id, req)));
        let req = Request::Ask {
            kind: GetDumpInfo::KIND,
            body: vec![1, 2, 3],
        };
        assert!(failed(&call(&mut server, &mut id, req)));
        let env: Envelope<Reply> = decode(&server.handle_bytes(&[7, 0xff, 0xff])).unwrap();
        assert_eq!(env.id, 7);
        assert!(failed(&env.body));
        let env: Envelope<Reply> = decode(&server.handle_bytes(&[])).unwrap();
        assert!(failed(&env.body));
    }

    /// The same comparison over `${VERNE_FIXTURES}/graph-g1.hprof`, for every grouping, scope,
    /// column and direction.
    #[test]
    #[ignore = "needs VERNE_FIXTURES"]
    fn fixture_histograms_through_the_server_match() {
        let dir = std::env::var("VERNE_FIXTURES")
            .expect("set VERNE_FIXTURES to the folder that holds graph-g1.hprof");
        let path = std::path::Path::new(&dir).join("graph-g1.hprof");
        let dump =
            std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
        let heap = heap_of(dump);
        let mut server = Server::new();
        server.set_heap(Arc::clone(&heap));
        let mut id = 0;
        for grouping in [
            HistogramGrouping::Class,
            HistogramGrouping::Superclass,
            HistogramGrouping::ClassLoader,
            HistogramGrouping::Package,
        ] {
            for scope in [HistScope::Heap, HistScope::Unreachable] {
                for col in 0..5 {
                    for descending in [false, true] {
                        let q = HistQuery {
                            sort: HistCol::from_index(col),
                            descending,
                            grouping,
                            scope,
                            ..HistQuery::default()
                        };
                        compare(&mut server, &heap, &q, &mut id);
                    }
                }
            }
        }
    }
}
