//! wasm smoke test: DataFusion (minimal features) + the verne heap tables over
//! an in-RAM column source, driven by a single-threaded executor.

use std::sync::Arc;

use df_spike::Heap;
use futures::executor::block_on;

/// Run `SELECT count(*), sum(shallow_size) FROM dominated(0)` on the tiny heap.
/// Returns count * 1_000_000 + sum (expected 4 * 1e6 + 80), or u64::MAX on error.
#[unsafe(no_mangle)]
pub extern "C" fn smoke() -> u64 {
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        // SAFETY: the host reads `len` bytes at `ptr` from our memory.
        unsafe { host_log(msg.as_ptr(), msg.len()) }
    }));
    block_on(async {
        let ctx = datafusion_ctx();
        df_spike::register(&ctx, Arc::new(Heap::tiny()), df_spike::scan::BufferMode::ZeroCopy).ok()?;
        let df = ctx.sql("SELECT count(*) AS n, sum(shallow_size) AS s FROM dominated(0)").await.ok()?;
        let batches = df.collect().await.ok()?;
        let b = batches.first()?;
        use df_spike::__arrow::array::AsArray;
        use df_spike::__arrow::datatypes::{Int64Type, UInt64Type};
        let n = b.column(0).as_primitive::<Int64Type>().value(0) as u64;
        let s = b.column(1).as_primitive::<UInt64Type>().value(0);
        Some(n * 1_000_000 + s)
    })
    .unwrap_or(u64::MAX)
}

fn datafusion_ctx() -> df_spike::__SessionContext {
    let cfg = df_spike::__SessionConfig::new().with_target_partitions(1);
    df_spike::__SessionContext::new_with_config(cfg)
}

/// getrandom "custom" backend for the smoke test only (NOT cryptographic):
/// DataFusion only needs randomness for ids and hash seeds here.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[unsafe(no_mangle)]
unsafe extern "Rust" fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static STATE: AtomicU64 = AtomicU64::new(0x853c_49e6_748f_ea9b);
    for i in 0..len {
        let x = STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
        let z = (x ^ (x >> 31)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        // SAFETY: getrandom guarantees `dest` is valid for `len` bytes.
        unsafe { *dest.add(i) = (z >> 56) as u8 };
    }
    Ok(())
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[link(wasm_import_module = "host")]
unsafe extern "C" {
    fn host_log(ptr: *const u8, len: usize);
}
