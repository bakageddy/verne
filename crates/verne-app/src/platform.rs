//! The seams between the app and the machine: file access, the file dialog, the clipboard and
//! background work. Views call these and nothing else, so the browser build can swap them (no
//! files and no blocking threads there; the dump arrives as bytes), and the self-check can
//! stand in for the dialog and the clipboard without touching the user's desktop.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui_kit::{App, ClipboardItem, Global, PathPromptOptions, Task};

/// Set by the self-check: copies land here instead of on the system clipboard, and the file
/// dialog answers `dialog_answer` instead of opening.
#[derive(Debug, Default, Clone)]
pub(crate) struct Scripted {
    pub copied: Rc<RefCell<Vec<String>>>,
    pub dialogs_opened: Rc<RefCell<Vec<PathPromptOptions>>>,
    pub dialog_answer: Option<PathBuf>,
}

impl Global for Scripted {}

/// Puts `text` on the clipboard.
pub(crate) fn copy_text(cx: &mut App, text: String) {
    match cx.try_global::<Scripted>() {
        Some(s) => s.copied.borrow_mut().push(text),
        None => cx.write_to_clipboard(ClipboardItem::new_string(text)),
    }
}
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
    let options = PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Open heap dump".into()),
    };
    if let Some(s) = cx.try_global::<Scripted>() {
        s.dialogs_opened.borrow_mut().push(options);
        let answer = s.dialog_answer.clone();
        return Task::ready(Ok(answer));
    }
    let rx = cx.prompt_for_paths(options);
    cx.foreground_executor().spawn(async move {
        let picked = rx.await??;
        Ok(picked.and_then(|mut v| v.pop()))
    })
}
