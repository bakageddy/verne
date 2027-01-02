//! `--selfcheck-errors <fixture>`: the error screens, each provoked for real in scratch folders
//! under `VERNE_INDEX_DIR` (deleted at the end):
//!
//! - a locked index: the run holds the index folder's lock itself, the window offers to wait,
//!   the script clicks "Wait", releases the lock, and the dump opens;
//! - a truncated dump: a copy of the first half of the fixture (synthetic, so copying it is
//!   fine), which the window reports as unreadable and goes back to the start screen;
//! - a dump that changes while it is indexed (a source whose modification time moves): the
//!   window reports it, its index folder is gone, and "Quit" asks for exit status 3 (recorded
//!   through the platform seam instead of quitting).

use std::path::{Path, PathBuf};

use gpui_kit::{Context, Window};
use verne_store::index::{DumpInfo, IndexRoot, IndexWriter, WriterOptions};
use verne_store::{FileSource, Fingerprint};

use super::views::click;
use super::{Phase, SelfCheck};
use crate::open::Failure;
use crate::platform::Scripted;
use crate::ui::shell::{EXIT_DUMP_CHANGED, Screen, Shell};

#[derive(Default)]
pub(super) struct State {
    step: u32,
    root: Option<PathBuf>,
    /// Holds the lock of the index folder while the locked screen is checked.
    pub writer: Option<IndexWriter>,
}

impl std::fmt::Debug for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("State")
            .field("step", &self.step)
            .finish_non_exhaustive()
    }
}

fn dump(cx: &gpui_kit::App) -> Option<PathBuf> {
    cx.try_global::<Scripted>()
        .and_then(|s| s.dialog_answer.clone())
}

fn set_root(cx: &mut Context<Shell>, root: PathBuf) {
    cx.global_mut::<Scripted>().index_root = Some(root);
}

fn folder_of(root: &Path, dump: &Path) -> Option<(PathBuf, Fingerprint)> {
    let src = FileSource::open(dump).ok()?;
    let fp = Fingerprint::of_file(&src).ok()?;
    Some((IndexRoot::new(root).folder(&fp), fp))
}

/// The failure on screen, if any.
fn failure(shell: &Shell) -> Option<(Failure, bool)> {
    match &shell.screen {
        Screen::Failed {
            failure, waiting, ..
        } => Some((failure.clone(), *waiting)),
        _ => None,
    }
}

impl SelfCheck {
    fn err_step(&mut self, step: u32) {
        self.es.step = step;
        self.n = 0;
        self.phase_start = web_time::Instant::now();
    }

    /// Clicks the failure screen's button once this frame is painted. The place is read then,
    /// not now: this runs while the frame renders, when the cell still holds where the screen
    /// before painted its button, and two failure screens need not wrap their text alike.
    fn click_failure_button(shell: &Shell, window: &mut Window, cx: &mut Context<Shell>) -> bool {
        if shell.failure_button.get().is_none() {
            return false;
        }
        let button = shell.failure_button.clone();
        window.defer(cx, move |window, cx| {
            if let Some(b) = button.get() {
                click(window, cx, b);
            }
        });
        true
    }

    pub(super) fn err_locked(
        &mut self,
        shell: &mut Shell,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let Some(path) = dump(cx) else {
            self.next(Phase::Done);
            return;
        };
        match self.es.step {
            0 => {
                Self::release_gate(cx);
                let Some(root) = super::scratch_dir("errors") else {
                    self.check(
                        "errors_need_a_scratch_index_dir",
                        false,
                        "set VERNE_INDEX_DIR to a folder under target/".into(),
                    );
                    self.next(Phase::Done);
                    return;
                };
                let locked = root.join("locked");
                self.es.root = Some(root);
                let writer = folder_of(&locked, &path).and_then(|(dir, fp)| {
                    IndexWriter::create(&dir, DumpInfo::new(&path, &fp), WriterOptions::default())
                        .ok()
                });
                if writer.is_none() {
                    self.check(
                        "locked_index_offers_to_wait",
                        false,
                        "cannot take the lock".into(),
                    );
                    self.next(Phase::ErrTruncated);
                    return;
                }
                self.es.writer = writer;
                set_root(cx, locked);
                shell.open(path, window, cx);
                self.err_step(1);
            }
            1 => match failure(shell) {
                Some((Failure::Locked { .. }, false)) => {
                    if Self::click_failure_button(shell, window, cx) {
                        self.check("locked_index_offers_to_wait", true, String::new());
                        self.err_step(2);
                    }
                }
                Some((f, _)) => {
                    self.check("locked_index_offers_to_wait", false, format!("{f:?}"));
                    self.es.writer = None;
                    self.err_step(0);
                    self.next(Phase::ErrTruncated);
                }
                None => {
                    if self.timed_out("locked_index_offers_to_wait") {
                        self.es.writer = None;
                        self.err_step(0);
                        self.next(Phase::ErrTruncated);
                    }
                }
            },
            2 => {
                if self.n < 3 {
                    return;
                }
                let waiting = matches!(failure(shell), Some((Failure::Locked { .. }, true)));
                self.check("locked_index_wait_keeps_trying", waiting, String::new());
                self.es.writer = None; // the other "process" is done
                self.err_step(3);
            }
            _ => {
                if matches!(shell.screen, Screen::Ready(_)) {
                    self.check("locked_index_opens_once_released", true, String::new());
                } else if !self.timed_out("locked_index_opens_once_released") {
                    return;
                }
                self.err_step(0);
                self.next(Phase::ErrTruncated);
            }
        }
    }

    pub(super) fn err_truncated(
        &mut self,
        shell: &mut Shell,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let (Some(path), Some(root)) = (dump(cx), self.es.root.clone()) else {
            self.next(Phase::Done);
            return;
        };
        match self.es.step {
            0 => {
                let copy = root.join("truncated.hprof");
                let ok = std::fs::read(&path)
                    .and_then(|b| std::fs::write(&copy, b.get(..b.len() / 2).unwrap_or_default()))
                    .is_ok();
                if !ok {
                    self.check(
                        "truncated_dump_reported",
                        false,
                        "cannot write the copy".into(),
                    );
                    self.next(Phase::ErrChanged);
                    return;
                }
                set_root(cx, root.join("truncated"));
                shell.open(copy, window, cx);
                self.err_step(1);
            }
            1 => match failure(shell) {
                Some((f, _)) => {
                    let ok = matches!(f, Failure::Unreadable(_) | Failure::Changed(_));
                    self.check(
                        "truncated_dump_opens_its_readable_part_or_is_reported",
                        ok,
                        match f {
                            Failure::Unreadable(_) => "unreadable".into(),
                            Failure::Changed(_) => "changed".into(),
                            Failure::Locked { .. } => "locked".into(),
                        },
                    );
                    if matches!(f, Failure::Unreadable(_))
                        && Self::click_failure_button(shell, window, cx)
                    {
                        self.err_step(2);
                    } else {
                        self.err_step(0);
                        self.next(Phase::ErrChanged);
                    }
                }
                None if matches!(shell.screen, Screen::Ready(_)) => {
                    // The indexer keeps the records before a cut (a dump from a JVM that died
                    // while writing it): the readable part opens.
                    self.check(
                        "truncated_dump_opens_its_readable_part_or_is_reported",
                        true,
                        "opened the records before the cut".into(),
                    );
                    // Cut inside the file header: nothing readable.
                    let copy = root.join("header-only.hprof");
                    let ok = std::fs::read(&path)
                        .and_then(|b| std::fs::write(&copy, b.get(..10).unwrap_or_default()))
                        .is_ok();
                    if ok {
                        shell.open(copy, window, cx);
                        self.err_step(3);
                    } else {
                        self.err_step(0);
                        self.next(Phase::ErrChanged);
                    }
                }
                None => {
                    if self.timed_out("truncated_dump_opens_its_readable_part_or_is_reported") {
                        self.err_step(0);
                        self.next(Phase::ErrChanged);
                    }
                }
            },
            3 => match failure(shell) {
                Some((f, _)) => {
                    let unreadable = matches!(f, Failure::Unreadable(_));
                    self.check("unreadable_dump_reported", unreadable, String::new());
                    if unreadable && Self::click_failure_button(shell, window, cx) {
                        self.err_step(2);
                    } else {
                        self.err_step(0);
                        self.next(Phase::ErrChanged);
                    }
                }
                None => {
                    if self.timed_out("unreadable_dump_reported") {
                        self.err_step(0);
                        self.next(Phase::ErrChanged);
                    }
                }
            },
            _ => {
                if self.n < 3 {
                    return;
                }
                self.check(
                    "unreadable_dump_back_to_the_start_screen",
                    matches!(shell.screen, Screen::Start { .. }),
                    String::new(),
                );
                self.err_step(0);
                self.next(Phase::ErrChanged);
            }
        }
    }

    pub(super) fn err_changed(
        &mut self,
        shell: &mut Shell,
        window: &mut Window,
        cx: &mut Context<Shell>,
    ) {
        let (Some(path), Some(root)) = (dump(cx), self.es.root.clone()) else {
            self.next(Phase::Done);
            return;
        };
        let changed = root.join("changed");
        match self.es.step {
            0 => {
                cx.global_mut::<Scripted>().fake_change.set(true);
                set_root(cx, changed);
                shell.open(path, window, cx);
                self.err_step(1);
            }
            1 => match failure(shell) {
                Some((Failure::Changed(_), _)) => {
                    let gone = folder_of(&changed, &path).is_some_and(|(d, _)| !d.exists());
                    self.check("changed_dump_reported", true, String::new());
                    self.check("changed_dump_index_thrown_away", gone, String::new());
                    if Self::click_failure_button(shell, window, cx) {
                        self.err_step(2);
                    }
                }
                Some((f, _)) => {
                    self.check("changed_dump_reported", false, format!("{f:?}"));
                    self.next(Phase::Done);
                }
                None => {
                    if self.timed_out("changed_dump_reported") {
                        self.next(Phase::Done);
                    }
                }
            },
            _ => {
                if self.n < 2 {
                    return;
                }
                let asked = cx.try_global::<Scripted>().and_then(|s| s.exit_asked.get());
                self.check(
                    "changed_dump_quit_exits_with_3",
                    asked == Some(EXIT_DUMP_CHANGED),
                    format!("exit asked {asked:?}"),
                );
                self.next(Phase::Done);
            }
        }
    }
}
