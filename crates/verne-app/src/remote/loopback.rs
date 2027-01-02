//! A server on a thread of this process, behind a [`Client`]: the protocol end to end
//! without a Web Worker.

use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Weak};
use std::thread;

use super::client::{Client, Transport};
use super::server::Server;
use crate::adapter::Heap;

/// Hands each message to the server thread.
struct Loopback(Sender<Vec<u8>>);

impl Transport for Loopback {
    fn send(&self, msg: Vec<u8>) -> Result<(), String> {
        self.0
            .send(msg)
            .map_err(|_| "the server is gone".to_owned())
    }
}

/// A client of a server that serves `heap` on a thread named `verne-remote`. The thread ends,
/// and lets go of the heap, when the last `Arc` of the client is dropped.
pub(crate) fn connect(heap: Arc<Heap>) -> Arc<Client> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let client = Client::new(Loopback(tx));
    let weak = Arc::downgrade(&client);
    let spawned = thread::Builder::new()
        .name("verne-remote".to_owned())
        .spawn(move || serve(&heap, &rx, &weak));
    if spawned.is_err() {
        client.disconnect();
    }
    client
}

/// Answers messages until the client, and with it the sending end, is gone.
fn serve(heap: &Arc<Heap>, rx: &mpsc::Receiver<Vec<u8>>, client: &Weak<Client>) {
    let mut server = Server::new();
    server.set_heap(Arc::clone(heap));
    while let Ok(msg) = rx.recv() {
        let reply = server.handle_bytes(&msg);
        let Some(client) = client.upgrade() else {
            return;
        };
        client.deliver(&reply);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use futures::executor::block_on;
    use futures::future::join_all;

    use super::super::client::{Client, RemoteRows, Transport};
    use super::super::dump::GetDumpInfo;
    use super::super::proto::{Reply, Request};
    use super::super::testheap::{heap_of, tiny_dump};
    use super::super::{Ask, FromSpec};
    use super::connect;
    use crate::sources::{HistInfo, HistQuery, Histogram};
    use crate::ui::paged::RowSource;

    fn failed(r: &Reply) -> bool {
        matches!(r, Reply::Failed(_))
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
}
