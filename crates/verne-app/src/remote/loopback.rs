//! A server on a thread of this process, behind a [`Client`]: the protocol end to end
//! without a Web Worker.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Weak};
use std::thread;

use super::client::{Client, Transport};
use super::server::{Opener, Server};
use crate::adapter::Heap;

/// What the server thread takes: a message of the protocol, or this process's baseline.
enum Msg {
    Request(Vec<u8>),
    /// For [`Server::set_baseline`]: a heap never crosses the protocol.
    Baseline(Option<Arc<Heap>>),
}

/// Hands each message to the server thread.
struct Loopback(Sender<Msg>);

impl Transport for Loopback {
    fn send(&self, msg: Vec<u8>) -> Result<(), String> {
        self.0
            .send(Msg::Request(msg))
            .map_err(|_| "the server is gone".to_owned())
    }
}

/// Hands the server thread what is not in the protocol, in order with the client's requests.
#[derive(Clone)]
pub(crate) struct Control(Sender<Msg>);

impl Control {
    /// The server compares with `baseline` from now on (see [`Server::set_baseline`]).
    pub(crate) fn set_baseline(&self, baseline: Option<Arc<Heap>>) {
        // A server gone has nothing to compare.
        self.0.send(Msg::Baseline(baseline)).ok();
    }
}

/// A client of a server that serves `heap` (see [`spawn`]).
#[cfg(test)]
pub(crate) fn connect(heap: Arc<Heap>) -> Arc<Client> {
    connect_controlled(heap).0
}

/// A client of a server that serves `heap`, and the server's [`Control`]. The thread also
/// lives while the control does.
pub(crate) fn connect_controlled(heap: Arc<Heap>) -> (Arc<Client>, Control) {
    let mut server = Server::new();
    server.set_heap(heap);
    spawn(server)
}

/// A client of a server without a heap that opens dumps with `opener` (see [`spawn`]).
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "the native host of a remote open calls this")
)]
pub(crate) fn connect_with(opener: Opener) -> Arc<Client> {
    spawn(Server::with_opener(opener)).0
}

/// A client of `server` on a thread named `verne-remote`. The thread ends, and lets go of the
/// server's heap, when the last `Arc` of the client is dropped.
fn spawn(server: Server) -> (Arc<Client>, Control) {
    let (tx, rx) = mpsc::channel::<Msg>();
    let control = Control(tx.clone());
    let client = Client::new(Loopback(tx));
    let weak = Arc::downgrade(&client);
    let spawned = thread::Builder::new()
        .name("verne-remote".to_owned())
        .spawn(move || serve(server, &rx, &weak));
    if spawned.is_err() {
        client.disconnect();
    }
    (client, control)
}

/// Answers messages until the client, and with it the sending end, is gone.
fn serve(mut server: Server, rx: &mpsc::Receiver<Msg>, client: &Weak<Client>) {
    while let Ok(msg) = rx.recv() {
        let msg = match msg {
            Msg::Request(msg) => msg,
            Msg::Baseline(b) => {
                server.set_baseline(b);
                continue;
            }
        };
        let mut gone = false;
        server.handle_bytes(&msg, &mut |reply| match client.upgrade() {
            Some(client) => client.deliver(&reply),
            None => gone = true,
        });
        if gone {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use futures::executor::block_on;
    use futures::future::join_all;
    use verne_index::Cancel;
    use verne_store::MemorySource;

    use super::super::client::{Client, RemoteRows, RemoteTree, Transport};
    use super::super::dump::{DumpInfo, GetDumpInfo};
    use super::super::proto::{DumpRef, Envelope, Reply, Request, encode};
    use super::super::server::Server;
    use super::super::testheap::{heap_of, tiny_dump, tiny_opener};
    use super::super::tree::tests::{check_flat, first_expandable};
    use super::super::{Ask, FromSpec, FromTreeSpec};
    use super::{connect, connect_controlled, connect_with, spawn};
    use crate::adapter::DOM_ROOT;
    use crate::adapter::Heap;
    use crate::lazy_tree::ChildList;
    use crate::open::index_in_memory;
    use crate::records::Records;
    use crate::sources::{DomSpec, Dominators, HistInfo, HistQuery, Histogram};
    use crate::ui::paged::RowSource;
    use crate::ui::tree_table::TreeSource;
    use crate::ui::views::summary::{DiffAsk, DiffKind, DiffSpec, NO_BASELINE};

    fn failed(r: &Reply) -> bool {
        matches!(r, Reply::Failed(_))
    }

    fn tiny() -> DumpRef {
        DumpRef::Path("tiny".to_owned())
    }

    /// The tiny dump indexed here, as the server does it, and the stages it reported.
    fn direct_open() -> (Arc<Heap>, Vec<String>) {
        let mut stages = Vec::new();
        let heap = index_in_memory(
            Arc::new(MemorySource::new(tiny_dump())),
            PathBuf::from("tiny"),
            &Cancel::default(),
            web_time::Instant::now(),
            None,
            &mut |s| stages.push(s.to_owned()),
        )
        .unwrap();
        (Arc::new(heap), stages)
    }

    /// Opens `source` through `client`; the result and the stages reported on the way.
    fn open_dump(client: &Client, source: DumpRef) -> (Result<DumpInfo, String>, Vec<String>) {
        let stages = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&stages);
        let got = block_on(client.open_dump(source, move |s| seen.lock().unwrap().push(s)));
        let stages = stages.lock().unwrap().clone();
        (got, stages)
    }

    fn no_heap(client: &Arc<Client>) -> bool {
        block_on(RemoteRows::open::<Histogram>(client, &HistQuery::default())).is_err()
    }

    #[test]
    fn open_dump_reports_its_stages_and_serves_the_dump() {
        let client = connect_with(tiny_opener());
        assert!(no_heap(&client));
        let (got, stages) = open_dump(&client, tiny());
        let got = got.unwrap();
        let (heap, want_stages) = direct_open();
        assert_eq!(stages.first().map(String::as_str), Some("scan"));
        assert!(stages.len() > 1, "{stages:?}");
        assert_eq!(stages, want_stages);

        let want = GetDumpInfo.answer(&heap);
        assert_eq!(got.counts, want.counts);
        assert_eq!(got.has_full, want.has_full);
        assert_eq!(got.fingerprint, want.fingerprint);
        assert_eq!(got.run.path, want.run.path);
        assert_eq!(got.run.file_bytes, want.run.file_bytes);
        assert_eq!(got.run.built_graph, want.run.built_graph);
        assert_eq!(got.run.built_full, want.run.built_full);
        let names = |i: &DumpInfo| -> Vec<String> {
            i.run.graph_times.iter().map(|(s, _)| s.clone()).collect()
        };
        assert_eq!(names(&got), names(&want));

        let q = HistQuery::default();
        let direct = <Histogram as FromSpec>::build(&heap, &q);
        let rows = block_on(RemoteRows::open::<Histogram>(&client, &q)).unwrap();
        let n = direct.row_count();
        assert!(n >= 7);
        assert_eq!(rows.head().row_count, n);
        assert_eq!(rows.info::<Histogram>().unwrap(), direct.info());
        let page = block_on(rows.fetch(0..n)).unwrap();
        let want = direct.fetch(0..n);
        assert_eq!(page.len(), want.len());
        for ((got, want), i) in page.iter().zip(&want).zip(0u64..) {
            assert_eq!(got.row.cells, want.cells, "row {i}");
            assert_eq!(got.key, direct.row_key(i), "row {i}");
            assert_eq!(got.target, direct.target(i), "row {i}");
        }
    }

    #[test]
    fn a_dump_that_does_not_open_leaves_no_heap() {
        let client = connect_with(tiny_opener());
        let (got, stages) = open_dump(&client, DumpRef::Path("missing".to_owned()));
        assert!(got.unwrap_err().contains("missing"));
        assert_eq!(stages, Vec::<String>::new());
        assert!(no_heap(&client));
        let (got, _) = open_dump(&client, DumpRef::Path("junk".to_owned()));
        assert!(got.is_err());
        assert!(no_heap(&client));
        // A server given its heap opens no dumps.
        let client = connect(heap_of(tiny_dump()));
        assert!(open_dump(&client, tiny()).0.is_err());
        assert!(!no_heap(&client));
    }

    #[test]
    fn a_dump_over_the_object_limit_fails() {
        let objects = direct_open().0.counts().objects;
        let max = objects - 1;
        let mut server = Server::with_opener(tiny_opener());
        server.max_objects = Some(max);
        let client = spawn(server).0;
        let e = open_dump(&client, tiny()).0.unwrap_err();
        assert!(e.contains(&format!("{objects} objects")), "{e}");
        assert!(e.contains(&format!("limit of {max}")), "{e}");
        assert!(no_heap(&client));
    }

    #[test]
    fn opening_another_dump_drops_the_open_sources() {
        let client = connect_with(tiny_opener());
        open_dump(&client, tiny()).0.unwrap();
        let rows = block_on(RemoteRows::open::<Histogram>(
            &client,
            &HistQuery::default(),
        ))
        .unwrap();
        assert!(block_on(rows.fetch(0..1)).is_ok());
        open_dump(&client, tiny()).0.unwrap();
        assert!(block_on(rows.fetch(0..1)).is_err());
        assert!(!no_heap(&client));
    }

    #[test]
    fn progress_for_a_call_that_takes_none_is_ignored() {
        let client = Client::new(Silent);
        let waiting = client.call(Request::CloseRows { rows: 0 });
        // The first call's id.
        let reply = |body| encode(&Envelope { id: 1, body }).unwrap();
        client.deliver(&reply(Reply::Progress("scan".to_owned())));
        client.deliver(&reply(Reply::Closed));
        assert!(matches!(block_on(waiting), Reply::Closed));
    }

    #[test]
    fn remote_histogram_matches_the_direct_one() {
        let heap = heap_of(tiny_dump());
        let client = connect(Arc::clone(&heap));
        let q = HistQuery::default();
        let direct = <Histogram as FromSpec>::build(&heap, &q);
        let rows = block_on(RemoteRows::open::<Histogram>(&client, &q)).unwrap();
        let opened = rows.head();
        let columns = direct.columns();
        assert_eq!(opened.columns.len(), columns.len());
        for (got, want) in opened.columns.iter().zip(&columns) {
            assert_eq!(got.name, want.name);
            assert_eq!(got.kind, want.kind);
        }
        let n = direct.row_count();
        assert!(n >= 7);
        assert_eq!(opened.row_count, n);
        let sortable: Vec<bool> = (0..columns.len()).map(|c| direct.sortable(c)).collect();
        assert_eq!(opened.sortable, sortable);
        let order = direct
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap(), d));
        assert_eq!(opened.sort_order, order);
        assert_eq!(opened.owner_sorts, direct.owner_sorts());
        let info: HistInfo = rows.info::<Histogram>().unwrap();
        assert_eq!(info, direct.info());

        let step = 3;
        for start in (0..n).step_by(usize::try_from(step).unwrap()) {
            let page = block_on(rows.fetch(start..start + step)).unwrap();
            let want = direct.fetch(start..(start + step).min(n));
            assert_eq!(page.len(), want.len(), "at {start}");
            for ((got, want), i) in page.iter().zip(&want).zip(start..) {
                assert_eq!(got.row.cells, want.cells, "row {i}");
                assert_eq!(got.row.kind, want.kind, "row {i}");
                assert_eq!(got.key, direct.row_key(i), "row {i}");
                assert_eq!(got.target, direct.target(i), "row {i}");
                if let Some(key) = got.key {
                    let row = block_on(rows.row_of_key(key)).unwrap();
                    assert_eq!(row, direct.row_of_key(key));
                }
            }
        }
        assert_eq!(block_on(rows.row_of_key(0x7fff_0000)).unwrap(), None);
        // The histogram is sorted by its owner.
        assert!(block_on(rows.sorted(1, true)).is_err());
    }

    #[test]
    fn remote_dump_info_matches_the_direct_answer() {
        let heap = heap_of(tiny_dump());
        let client = connect(Arc::clone(&heap));
        let got = block_on(client.ask(&GetDumpInfo)).unwrap();
        assert_eq!(got, GetDumpInfo.answer(&heap));
    }

    #[test]
    fn calls_in_flight_resolve_to_their_own_replies() {
        let heap = heap_of(tiny_dump());
        let client = connect(Arc::clone(&heap));
        let q = HistQuery::default();
        let direct = <Histogram as FromSpec>::build(&heap, &q);
        let n = direct.row_count();
        let rows = block_on(RemoteRows::open::<Histogram>(&client, &q)).unwrap();
        let calls: Vec<_> = (0..200u64).map(|i| rows.fetch(i % n..i % n + 1)).collect();
        let pages = block_on(join_all(calls));
        for (page, i) in pages.into_iter().zip(0u64..) {
            let page = page.unwrap();
            let want = direct.fetch(i % n..i % n + 1);
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].row.cells, want[0].cells, "call {i}");
        }
    }

    #[test]
    fn dropping_remote_rows_closes_them() {
        let heap = heap_of(tiny_dump());
        let client = connect(heap);
        let rows = block_on(RemoteRows::open::<Histogram>(
            &client,
            &HistQuery::default(),
        ))
        .unwrap();
        let handle = rows.head().handle;
        let fetch = || Request::Fetch {
            rows: handle,
            start: 0,
            end: 1,
        };
        assert!(matches!(block_on(client.call(fetch())), Reply::Page(_)));
        drop(rows);
        assert!(failed(&block_on(client.call(fetch()))));
    }

    /// The tiny heap's dominator tree through a loopback server, and built here.
    fn remote_tree() -> (Arc<Client>, RemoteTree, Dominators) {
        let heap = heap_of(tiny_dump());
        let client = connect(Arc::clone(&heap));
        let direct = <Dominators as FromTreeSpec>::build(&heap, &DomSpec::default());
        let tree = block_on(RemoteTree::open::<Dominators>(&client, &DomSpec::default())).unwrap();
        (client, tree, direct)
    }

    #[test]
    fn remote_tree_matches_the_direct_one() {
        let (_client, tree, direct) = remote_tree();
        let opened = tree.head();
        let columns = direct.columns();
        assert_eq!(opened.columns.len(), columns.len());
        for (got, want) in opened.columns.iter().zip(&columns) {
            assert_eq!(got.name, want.name);
            assert_eq!(got.kind, want.kind);
        }
        assert_eq!(opened.row_count, direct.children(DOM_ROOT).count());
        let sortable: Vec<bool> = (0..columns.len()).map(|c| direct.sortable(c)).collect();
        assert_eq!(opened.sortable, sortable);
        let order = direct
            .sort_order()
            .map(|(c, d)| (u32::try_from(c).unwrap(), d));
        assert_eq!(opened.sort_order, order);
        tree.info::<Dominators>().unwrap();
        let page = block_on(tree.rows(0..opened.row_count)).unwrap();
        assert_eq!(page.len() as u64, opened.row_count);
        check_flat(&page, &direct);
    }

    #[test]
    fn remote_tree_toggles() {
        let (_client, tree, direct) = remote_tree();
        let count = tree.head().row_count;
        let (i, node) = first_expandable(&direct, DOM_ROOT).unwrap();
        let kids = direct.children(node).count();
        let n = block_on(tree.toggle(u64::from(i))).unwrap();
        assert_eq!(n, count + kids);
        let page = block_on(tree.rows(0..n)).unwrap();
        assert_eq!(page.len() as u64, n);
        check_flat(&page, &direct);
        let i = usize::try_from(i).unwrap();
        assert!(page[i].expanded);
        let below = &page[i + 1..=i + usize::try_from(kids).unwrap()];
        assert!(
            below
                .iter()
                .all(|r| r.depth == 1 && r.path[0] == page[i].path[0])
        );
        assert_eq!(
            block_on(tree.toggle(u64::try_from(i).unwrap())).unwrap(),
            count
        );
    }

    #[test]
    fn remote_tree_sorts_under_the_same_handle() {
        let (_client, tree, direct) = remote_tree();
        let opened = tree.head();
        let col = (0..opened.columns.len())
            .find(|&c| direct.sortable(c) && direct.sort_order().map(|(o, _)| o) != Some(c))
            .unwrap();
        let after = block_on(tree.sort(col, false)).unwrap();
        assert_eq!(after.handle, opened.handle);
        assert_eq!(after.sort_order, Some((u32::try_from(col).unwrap(), false)));
        let sorted = direct.sorted_by(col, false).unwrap();
        let page = block_on(tree.rows(0..after.row_count)).unwrap();
        assert_eq!(page.len() as u64, after.row_count);
        check_flat(&page, &sorted);
        // A column that does not exist.
        assert!(block_on(tree.sort(99, false)).is_err());
    }

    #[test]
    fn remote_tree_reveals() {
        let (_client, tree, direct) = remote_tree();
        let (_, a) = first_expandable(&direct, DOM_ROOT).unwrap();
        let (_, b) = first_expandable(&direct, a).unwrap();
        let (_, c) = first_expandable(&direct, b).unwrap();
        let (row, count) = block_on(tree.reveal(c)).unwrap();
        let row = row.unwrap();
        assert!(count > tree.head().row_count);
        let page = block_on(tree.rows(0..count)).unwrap();
        assert_eq!(page.len() as u64, count);
        check_flat(&page, &direct);
        let got = &page[usize::try_from(row).unwrap()];
        assert_eq!(got.target, direct.target(c));
        assert_eq!(got.depth, 2);
        // Not in the tree: nothing changes.
        assert_eq!(block_on(tree.reveal(u32::MAX)).unwrap(), (None, count));
    }

    #[test]
    fn dropping_a_remote_tree_closes_it() {
        let (client, tree, _) = remote_tree();
        let handle = tree.head().handle;
        let rows = || Request::TreeRows {
            tree: handle,
            start: 0,
            end: 1,
        };
        assert!(matches!(block_on(client.call(rows())), Reply::TreePage(_)));
        drop(tree);
        assert!(failed(&block_on(client.call(rows()))));
    }

    #[test]
    fn remote_tree_calls_are_served_in_order() {
        let (_client, tree, direct) = remote_tree();
        let (i, node) = first_expandable(&direct, DOM_ROOT).unwrap();
        let toggle = tree.toggle(u64::from(i));
        let rows = tree.rows(0..u64::MAX);
        let (n, page) = block_on(async { (toggle.await, rows.await) });
        let n = n.unwrap();
        assert_eq!(n, tree.head().row_count + direct.children(node).count());
        let page = page.unwrap();
        assert_eq!(page.len() as u64, n);
        check_flat(&page, &direct);
    }

    #[test]
    fn a_comparison_needs_the_baseline_and_goes_with_it() {
        let heap = heap_of(tiny_dump());
        let (client, control) = connect_controlled(Arc::clone(&heap));
        let spec = DiffSpec {
            kind: DiffKind::Histogram,
            ask: DiffAsk::default(),
        };
        let Err(e) = block_on(RemoteTree::open_diff(&client, &spec)) else {
            panic!("a comparison without a baseline opened");
        };
        assert_eq!(e, NO_BASELINE);
        control.set_baseline(Some(Arc::clone(&heap)));
        let tree = block_on(RemoteTree::open_diff(&client, &spec)).unwrap();
        let direct = spec.build(&heap, &heap);
        assert_eq!(tree.info::<Records>().unwrap().status, direct.info().status);
        let n = tree.head().row_count;
        assert!(n > 0);
        assert_eq!(block_on(tree.rows(0..n)).unwrap().len() as u64, n);
        control.set_baseline(None);
        assert!(block_on(tree.rows(0..n)).is_err());
    }

    /// Takes every message and never answers.
    struct Silent;

    impl Transport for Silent {
        fn send(&self, _msg: Vec<u8>) -> Result<(), String> {
            Ok(())
        }
    }

    /// Refuses every message.
    struct Gone;

    impl Transport for Gone {
        fn send(&self, _msg: Vec<u8>) -> Result<(), String> {
            Err("gone".to_owned())
        }
    }

    #[test]
    fn disconnect_fails_waiting_and_later_calls() {
        let client = Client::new(Silent);
        let waiting = client.call(Request::CloseRows { rows: 0 });
        client.disconnect();
        assert!(failed(&block_on(waiting)));
        assert!(failed(&block_on(
            client.call(Request::CloseRows { rows: 0 })
        )));
        assert!(block_on(client.ask(&GetDumpInfo)).is_err());

        let client = Client::new(Gone);
        assert!(failed(&block_on(
            client.call(Request::CloseRows { rows: 0 })
        )));

        let heap = heap_of(tiny_dump());
        let client = connect(heap);
        assert!(block_on(client.ask(&GetDumpInfo)).is_ok());
        client.disconnect();
        assert!(block_on(client.ask(&GetDumpInfo)).is_err());
    }

    #[test]
    fn the_loopback_thread_ends_with_the_last_client() {
        let heap = heap_of(tiny_dump());
        let weak = Arc::downgrade(&heap);
        let client = connect(heap);
        let rows = block_on(RemoteRows::open::<Histogram>(
            &client,
            &HistQuery::default(),
        ))
        .unwrap();
        let pending = rows.fetch(0..1);
        drop(client);
        assert!(weak.upgrade().is_some(), "the rows still hold the client");
        drop(rows);
        let deadline = Instant::now() + Duration::from_millis(300);
        while weak.upgrade().is_some() {
            assert!(Instant::now() < deadline, "the heap outlived the client");
            std::thread::sleep(Duration::from_millis(5));
        }
        // A call whose client is gone resolves anyway.
        drop(block_on(pending));
    }

    /// What the browser's self-test reports of each fixture, natively, to compare with it:
    /// prints one JSON line per dump in `${VERNE_FIXTURES}`.
    #[test]
    #[ignore = "needs VERNE_FIXTURES"]
    fn fixture_probe_for_the_browser() {
        let dir = std::env::var("VERNE_FIXTURES")
            .expect("set VERNE_FIXTURES to the folder that holds the fixtures");
        for name in ["graph-g1", "collections-g1"] {
            let path = PathBuf::from(&dir).join(format!("{name}.hprof"));
            let client = connect_with(Box::new(|source| match source {
                DumpRef::Path(p) => verne_store::FileSource::open(p)
                    .map(|s| Arc::new(s) as Arc<dyn verne_store::DumpSource>)
                    .map_err(|e| e.to_string()),
                other => Err(format!("no such dump: {other:?}")),
            }));
            let source = DumpRef::Path(path.display().to_string());
            let report = block_on(super::super::probe::probe(&client, "path", |stages| {
                client.open_dump(source, stages)
            }))
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            println!("{name}: {report}");
        }
    }
}
