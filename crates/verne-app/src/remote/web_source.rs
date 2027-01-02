//! The worker's dump sources: a URL read with synchronous Range requests, and a `File` the
//! user picked read with `FileReaderSync`. Both sit behind one block cache, so the indexer's
//! small probes cost at most one request each and repeats are served from memory.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use js_sys::{ArrayBuffer, Uint8Array};
use wasm_bindgen::JsCast;
use web_sys::{File, FileReaderSync, XmlHttpRequest, XmlHttpRequestResponseType};

use verne_store::{DumpSource, StoreError};

/// The bytes of one cache block (the last block of a source may be shorter).
const BLOCK: u64 = 256 << 10;

/// The most blocks the cache keeps.
const MAX_BLOCKS: usize = 64;

/// Reads byte ranges of one backing store; only called on the worker's thread.
trait Fetch: Send + Sync + 'static {
    /// The bytes `start..end`, as one JS array (checked for its length by the caller).
    fn fetch(&self, start: u64, end: u64) -> Result<Uint8Array, String>;
}

/// A JS error value in a few words.
fn js_error(e: &wasm_bindgen::JsValue) -> String {
    e.as_string().unwrap_or_else(|| format!("{e:?}"))
}

/// A dump at a URL, read with synchronous `GET`s with a `Range` header.
struct UrlFetch {
    url: String,
}

impl UrlFetch {
    /// A synchronous request of `method` to the URL, sent.
    fn send(
        &self,
        method: &str,
        setup: impl FnOnce(&XmlHttpRequest) -> Result<(), wasm_bindgen::JsValue>,
    ) -> Result<XmlHttpRequest, String> {
        let xhr = XmlHttpRequest::new().map_err(|e| js_error(&e))?;
        xhr.open_with_async(method, &self.url, false)
            .map_err(|e| js_error(&e))?;
        setup(&xhr).map_err(|e| js_error(&e))?;
        xhr.send()
            .map_err(|e| format!("{method} {} failed: {}", self.url, js_error(&e)))?;
        Ok(xhr)
    }

    /// The length from a `HEAD`'s `Content-Length`.
    fn len(&self) -> Result<u64, String> {
        let xhr = self.send("HEAD", |_| Ok(()))?;
        let status = xhr.status().map_err(|e| js_error(&e))?;
        if status != 200 {
            return Err(format!("HEAD {} answered status {status}", self.url));
        }
        let header = xhr
            .get_response_header("Content-Length")
            .map_err(|e| js_error(&e))?
            .ok_or_else(|| format!("HEAD {} answered no Content-Length", self.url))?;
        header
            .trim()
            .parse()
            .map_err(|_| format!("HEAD {} answered Content-Length {header:?}", self.url))
    }
}

impl Fetch for UrlFetch {
    fn fetch(&self, start: u64, end: u64) -> Result<Uint8Array, String> {
        let last = end.saturating_sub(1);
        let xhr = self.send("GET", |xhr| {
            xhr.set_response_type(XmlHttpRequestResponseType::Arraybuffer);
            xhr.set_request_header("Range", &format!("bytes={start}-{last}"))
        })?;
        let status = xhr.status().map_err(|e| js_error(&e))?;
        if status != 206 {
            return Err(format!(
                "GET {} bytes {start}-{last} answered status {status}",
                self.url
            ));
        }
        let buf = xhr
            .response()
            .map_err(|e| js_error(&e))?
            .dyn_into::<ArrayBuffer>()
            .map_err(|_| format!("GET {} answered no array buffer", self.url))?;
        Ok(Uint8Array::new(&buf))
    }
}

/// A picked file and the reader of its slices, in [`FILES`].
struct Picked {
    file: File,
    reader: FileReaderSync,
}

thread_local! {
    /// The picked files the open sources read, by the key their [`FileFetch`] holds. The JS
    /// handles stay on the worker's thread; sources only carry keys.
    static FILES: RefCell<HashMap<u64, Picked>> = RefCell::new(HashMap::new());
    /// The key the next file gets.
    static NEXT: Cell<u64> = const { Cell::new(0) };
}

/// A picked file under its key in [`FILES`]; dropping it lets go of the file.
struct FileFetch(u64);

impl Fetch for FileFetch {
    fn fetch(&self, start: u64, end: u64) -> Result<Uint8Array, String> {
        FILES.with_borrow(|files| {
            let p = files
                .get(&self.0)
                .ok_or_else(|| "the picked file is gone".to_owned())?;
            // Offsets of a dump that fits in wasm32 memory are exact in an f64.
            #[expect(clippy::cast_precision_loss, reason = "offsets below 2^53")]
            let blob = p
                .file
                .slice_with_f64_and_f64(start as f64, end as f64)
                .map_err(|e| js_error(&e))?;
            let buf = p
                .reader
                .read_as_array_buffer(&blob)
                .map_err(|e| format!("cannot read the picked file: {}", js_error(&e)))?;
            Ok(Uint8Array::new(&buf))
        })
    }
}

impl Drop for FileFetch {
    fn drop(&mut self) {
        FILES.with_borrow_mut(|files| files.remove(&self.0));
    }
}

/// One cached block and when it was last used.
struct Block {
    bytes: Box<[u8]>,
    used: u64,
}

/// The blocks kept, by index (offset / [`BLOCK`]).
#[derive(Default)]
struct Cache {
    blocks: HashMap<u64, Block>,
    /// Counts uses, to find the least recently used block.
    clock: u64,
}

impl Cache {
    /// Keeps `bytes` as block `index`, dropping the least recently used block when full.
    fn insert(&mut self, index: u64, bytes: Box<[u8]>) {
        if self.blocks.len() >= MAX_BLOCKS
            && let Some(&oldest) = self
                .blocks
                .iter()
                .min_by_key(|(_, b)| b.used)
                .map(|(i, _)| i)
        {
            self.blocks.remove(&oldest);
        }
        self.clock += 1;
        self.blocks.insert(
            index,
            Block {
                bytes,
                used: self.clock,
            },
        );
    }

    /// Block `index`, marked as used now.
    fn get(&mut self, index: u64) -> Option<&[u8]> {
        self.clock += 1;
        let clock = self.clock;
        self.blocks.get_mut(&index).map(|b| {
            b.used = clock;
            &*b.bytes
        })
    }
}

/// A [`DumpSource`] over a [`Fetch`], with a block cache for small reads.
struct WebSource<F> {
    fetch: F,
    len: u64,
    cache: Mutex<Cache>,
}

fn read_error(offset: u64, len: usize, why: String) -> StoreError {
    StoreError::Read {
        offset,
        len: u64::try_from(len).unwrap_or(u64::MAX),
        source: io::Error::other(why),
    }
}

/// `n` as an index of a JS array (reads of a wasm32 source fit).
fn js_index(n: u64) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

impl<F: Fetch> WebSource<F> {
    fn new(fetch: F, len: u64) -> Self {
        Self {
            fetch,
            len,
            cache: Mutex::new(Cache::default()),
        }
    }

    /// The bytes `start..end` from the backing store, checked for their length.
    fn fetch_exact(&self, start: u64, end: u64) -> Result<Uint8Array, String> {
        let arr = self.fetch.fetch(start, end)?;
        let got = u64::from(arr.length());
        if got == end - start {
            Ok(arr)
        } else {
            Err(format!(
                "asked for {} bytes at {start}, got {got}",
                end - start
            ))
        }
    }

    /// The end of block `index`.
    fn block_end(&self, index: u64) -> u64 {
        (index + 1).saturating_mul(BLOCK).min(self.len)
    }
}

impl<F: Fetch> DumpSource for WebSource<F> {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), StoreError> {
        let n = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        let end =
            offset
                .checked_add(n)
                .filter(|&end| end <= self.len)
                .ok_or(StoreError::OutOfRange {
                    offset,
                    len: n,
                    source_len: self.len,
                })?;
        if n == 0 {
            return Ok(());
        }
        if n >= BLOCK {
            let arr = self
                .fetch_exact(offset, end)
                .map_err(|e| read_error(offset, buf.len(), e))?;
            arr.copy_to(buf);
            return Ok(());
        }
        // A read shorter than a block spans one block or two.
        let first = offset / BLOCK;
        let last = (end - 1) / BLOCK;
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let missing: Vec<u64> = (first..=last).filter(|&i| cache.get(i).is_none()).collect();
        if let (Some(&lo), Some(&hi)) = (missing.first(), missing.last()) {
            // One request for the missing blocks (they are adjacent).
            let start = lo * BLOCK;
            let arr = self
                .fetch_exact(start, self.block_end(hi))
                .map_err(|e| read_error(offset, buf.len(), e))?;
            for i in lo..=hi {
                let (a, b) = (i * BLOCK - start, self.block_end(i) - start);
                let mut bytes = vec![0; usize::try_from(b - a).unwrap_or(0)].into_boxed_slice();
                arr.subarray(js_index(a), js_index(b)).copy_to(&mut bytes);
                cache.insert(i, bytes);
            }
        }
        let mut at = offset;
        while at < end {
            let i = at / BLOCK;
            let block = cache
                .get(i)
                .ok_or_else(|| read_error(offset, buf.len(), "a block left the cache".into()))?;
            let from = usize::try_from(at - i * BLOCK).unwrap_or(usize::MAX);
            let upto = self.block_end(i).min(end);
            let to = usize::try_from(upto - i * BLOCK).unwrap_or(usize::MAX);
            let dst_from = usize::try_from(at - offset).unwrap_or(usize::MAX);
            let dst_to = usize::try_from(upto - offset).unwrap_or(usize::MAX);
            let (Some(src), Some(dst)) = (block.get(from..to), buf.get_mut(dst_from..dst_to))
            else {
                return Err(read_error(offset, buf.len(), "a short block".into()));
            };
            dst.copy_from_slice(src);
            at = upto;
        }
        Ok(())
    }
}

/// The dump at `url` (its length from a `HEAD`).
pub(crate) fn open_url(url: &str) -> Result<Arc<dyn DumpSource>, String> {
    let fetch = UrlFetch {
        url: url.to_owned(),
    };
    let len = fetch.len()?;
    Ok(Arc::new(WebSource::new(fetch, len)))
}

/// The picked `file`.
pub(crate) fn open_file(file: File) -> Result<Arc<dyn DumpSource>, String> {
    let reader = FileReaderSync::new().map_err(|e| js_error(&e))?;
    let size = file.size();
    if !(size >= 0.0 && size.fract() == 0.0) {
        return Err(format!("the picked file has size {size}"));
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a whole, non-negative size"
    )]
    let len = size as u64;
    let key = NEXT.get();
    NEXT.set(key + 1);
    FILES.with_borrow_mut(|files| files.insert(key, Picked { file, reader }));
    Ok(Arc::new(WebSource::new(FileFetch(key), len)))
}
