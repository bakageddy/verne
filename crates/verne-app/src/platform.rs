//! The seams between the app and the machine: file access, the file dialog and background
//! work. Views call these and nothing else, so the browser build can swap them (no files and no
//! blocking threads there; the dump arrives as bytes).

use std::path::{Path, PathBuf};

use gpui_kit::{App, PathPromptOptions, Task};
use verne_store::{DumpSource, FileSource};

/// Runs `f` off the UI thread on GPUI's background executor.
pub(crate) fn background<T: Send + 'static>(
    cx: &App,
    f: impl FnOnce() -> T + Send + 'static,
) -> Task<T> {
    cx.background_executor().spawn(async move { f() })
}

/// Opens a dump for reading. The file is never written.
pub(crate) fn open_dump(path: &Path) -> anyhow::Result<Box<dyn DumpSource>> {
    Ok(Box::new(FileSource::open(path)?))
}

/// Shows the system file dialog; resolves to the chosen file (`None` when cancelled).
pub(crate) fn pick_dump(cx: &App) -> Task<anyhow::Result<Option<PathBuf>>> {
    let rx = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Open heap dump".into()),
    });
    cx.foreground_executor().spawn(async move {
        let picked = rx.await??;
        Ok(picked.and_then(|mut v| v.pop()))
    })
}
