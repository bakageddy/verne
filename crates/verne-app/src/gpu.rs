//! The first-frame watchdog. When GPUI finds no usable GPU adapter it can hang with no window
//! and no error (seen with a `VK_ICD_FILENAMES` that points at drivers the system Vulkan loader
//! rejects). If no frame is painted within [`FIRST_FRAME_TIMEOUT`], the watchdog says what is
//! wrong; if `VK_ICD_FILENAMES` is set it restarts the app once without it (the loader then
//! finds the system drivers), otherwise it exits with status 3. It does not run in the browser,
//! which has no threads to wait on and no process to restart.

#[cfg(not(target_family = "wasm"))]
use std::ffi::OsString;
#[cfg(not(target_family = "wasm"))]
use std::process::Command;
use std::sync::atomic::AtomicBool;
#[cfg(not(target_family = "wasm"))]
use std::sync::atomic::Ordering;
use std::time::Duration;
#[cfg(not(target_family = "wasm"))]
use web_time::Instant;

#[cfg(not(target_family = "wasm"))]
use crate::metrics::FIRST_FRAME;
#[cfg(not(target_family = "wasm"))]
use crate::out;

/// Default wait for the first frame; `VERNE_APP_FIRST_FRAME_TIMEOUT_MS` overrides it.
#[cfg(not(target_family = "wasm"))]
pub(crate) const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(not(target_family = "wasm"))]
const TIMEOUT_ENV: &str = "VERNE_APP_FIRST_FRAME_TIMEOUT_MS";

#[cfg(not(target_family = "wasm"))]
fn timeout() -> Duration {
    std::env::var(TIMEOUT_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(FIRST_FRAME_TIMEOUT, Duration::from_millis)
}
/// Set in the restarted process (to the milliseconds the first attempt took) so it restarts at
/// most once and the self-check's time limit covers both attempts.
pub(crate) const RETRY_ENV: &str = "VERNE_APP_GPU_RETRY";
#[cfg(not(target_family = "wasm"))]
const ICD_ENV: &str = "VK_ICD_FILENAMES";
#[cfg(not(target_family = "wasm"))]
pub(crate) const EXIT_NO_GPU: i32 = 3;

/// Set once this process has started the restart: from then on the restarted process speaks
/// for the run, so this one prints no result and keeps its exit for the child's status.
pub(crate) static RESTARTING: AtomicBool = AtomicBool::new(false);

/// Whether this process is the restart without `VK_ICD_FILENAMES`.
pub(crate) fn is_retry() -> bool {
    std::env::var_os(RETRY_ENV).is_some()
}

/// Time the first attempt spent before this restart (zero when this is the first attempt).
pub(crate) fn time_before_retry() -> Duration {
    std::env::var(RETRY_ENV)
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(Duration::ZERO, Duration::from_millis)
}

/// Starts the watchdog thread.
#[cfg(not(target_family = "wasm"))]
pub(crate) fn watch(started: Instant) {
    let spawned = std::thread::Builder::new()
        .name("first-frame-watchdog".into())
        .spawn(move || {
            let limit = timeout();
            while started.elapsed() < limit {
                if FIRST_FRAME.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            if !FIRST_FRAME.load(Ordering::Acquire) {
                no_frame(limit, started);
            }
        });
    if let Err(e) = spawned {
        out::err(&format!(
            "verne-app: cannot start the first-frame watchdog: {e}"
        ));
    }
}

#[cfg(not(target_family = "wasm"))]
fn no_frame(limit: Duration, started: Instant) -> ! {
    out::err(&format!(
        "verne-app: no frame was drawn {:.1} s after start: the GPU renderer did not come up.",
        limit.as_secs_f64()
    ));
    let icd = std::env::var_os(ICD_ENV);
    if let Some(icd) = &icd {
        let first = icd.to_string_lossy();
        let first = first.split(':').next().unwrap_or_default();
        out::err(&format!(
            "  {ICD_ENV} is set (first entry {first}); the Vulkan loader may reject those drivers."
        ));
        if !is_retry() {
            out::err(&format!("  Restarting once without {ICD_ENV}."));
            restart_without_icd(started);
        }
    }
    out::err("  To fix it, run with the system's Vulkan driver, for example:");
    for f in system_icds() {
        out::err(&format!("    {ICD_ENV}={f} verne-app ..."));
    }
    out::err(&format!(
        "  or unset {ICD_ENV}. Check that `vulkaninfo --summary` lists a GPU."
    ));
    std::process::exit(EXIT_NO_GPU)
}

#[cfg(not(target_family = "wasm"))]
fn restart_without_icd(started: Instant) -> ! {
    let exe = std::env::current_exe();
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    RESTARTING.store(true, Ordering::Release);
    let status = exe.and_then(|exe| {
        Command::new(exe)
            .args(args)
            .env_remove(ICD_ENV)
            .env(
                RETRY_ENV,
                (time_before_retry() + started.elapsed())
                    .as_millis()
                    .to_string(),
            )
            .status()
    });
    match status {
        Ok(s) => std::process::exit(s.code().unwrap_or(EXIT_NO_GPU)),
        Err(e) => {
            out::err(&format!("verne-app: restart failed: {e}"));
            std::process::exit(EXIT_NO_GPU)
        }
    }
}

/// Vulkan driver manifests installed by the system (Linux).
#[cfg(not(target_family = "wasm"))]
fn system_icds() -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir("/usr/share/vulkan/icd.d")
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("json"))
        })
        .map(|p| p.display().to_string())
        .collect();
    v.sort();
    v
}
