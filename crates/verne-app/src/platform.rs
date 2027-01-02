//! The seams between the app and the machine: file access, the file dialog, the clipboard,
//! the settings the app remembers, and background work. Views call these and nothing else, so
//! the browser build can swap them (no files and no blocking threads there; the dump arrives
//! as bytes), and the self-check can stand in for the dialog, the clipboard and the config
//! file without touching the user's desktop.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{App, ClipboardItem, Global, PathPromptOptions, Task};
use verne_store::config::Config;
use verne_store::{DumpSource, FileSource};

use crate::open::Gate;

/// Set by the self-check and the screenshot tour: copies land here instead of on the system
/// clipboard, the file dialog answers `dialog_answer` instead of opening, and quitting with a
/// status is recorded instead of done. The rest are hooks into opening a dump.
#[derive(Debug, Default, Clone)]
pub(crate) struct Scripted {
    pub copied: Rc<RefCell<Vec<String>>>,
    pub dialogs_opened: Rc<RefCell<Vec<PathPromptOptions>>>,
    pub dialog_answer: Option<PathBuf>,
    /// The status the app asked to quit with.
    pub exit_asked: Rc<Cell<Option<i32>>>,
    /// Holds the full stage back until released.
    pub gate: Option<Arc<Gate>>,
    /// Holds the graph stage's build back, once its first step started, until released.
    pub hold_graph: Option<Arc<Gate>>,
    /// The index root to use instead of the configured one.
    pub index_root: Option<PathBuf>,
    /// Make the next dump opened look changed while it is indexed.
    pub fake_change: Rc<Cell<bool>>,
    /// Theme ids the app asked to remember: recorded here, never written to the config file.
    pub themes_saved: Rc<RefCell<Vec<String>>>,
    /// The theme the screenshot tour captures every stop in (`--theme <id>`); `None` captures
    /// the app's own dark and light.
    pub shots_theme: Option<crate::ui::style::Choice>,
}

impl Global for Scripted {}

/// Puts `text` on the clipboard.
pub(crate) fn copy_text(cx: &mut App, text: String) {
    match cx.try_global::<Scripted>() {
        Some(s) => s.copied.borrow_mut().push(text),
        None => cx.write_to_clipboard(ClipboardItem::new_string(text)),
    }
}
/// Quits the app with exit status `code` (under [`Scripted`], records it instead).
pub(crate) fn quit_with(cx: &mut App, code: i32) {
    if let Some(s) = cx.try_global::<Scripted>() {
        s.exit_asked.set(Some(code));
        return;
    }
    crate::selfcheck::EXIT_CODE.store(code, std::sync::atomic::Ordering::Release);
    cx.quit();
}

/// Remembers the theme picked: `theme = "<id>"` in the config file (that one line rewritten or
/// appended, the rest of the file kept). Under [`Scripted`] it is recorded instead, so an
/// automated run never writes the user's config.
pub(crate) fn save_theme(cx: &App, id: &str) -> anyhow::Result<()> {
    if let Some(s) = cx.try_global::<Scripted>() {
        s.themes_saved.borrow_mut().push(id.to_owned());
        return Ok(());
    }
    write_theme(id)
}

#[cfg(not(target_family = "wasm"))]
fn write_theme(id: &str) -> anyhow::Result<()> {
    let path = verne_store::config::config_path()
        .ok_or_else(|| anyhow::anyhow!("there is no config directory"))?;
    verne_store::config::save_key(&path, "theme", &format!("\"{id}\""))
        .map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
}

/// The browser has no config file: the theme lasts until the page is closed.
#[cfg(target_family = "wasm")]
fn write_theme(_: &str) -> anyhow::Result<()> {
    anyhow::bail!("the browser has no config file to remember the theme in")
}

/// Runs `f` off the UI thread on GPUI's background executor.
pub(crate) fn background<T: Send + 'static>(
    cx: &App,
    f: impl FnOnce() -> T + Send + 'static,
) -> Task<T> {
    cx.background_executor().spawn(async move { f() })
}

/// Opens a dump for reading, mapped unless the config file says `mmap = false`. The file is
/// never written.
pub(crate) fn open_dump(path: &Path, config: &Config) -> anyhow::Result<Box<dyn DumpSource>> {
    Ok(Box::new(FileSource::open_with(path, config.read_mode())?))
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
