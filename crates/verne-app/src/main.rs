//! The verne desktop app: open a heap dump, watch it index, browse its class histogram and its
//! dominator tree.
//!
//! ```text
//! verne-app                      start screen (file dialog)
//! verne-app <dump.hprof>         open a dump directly
//! verne-app --selfcheck <dump>   scripted run of the tables, one JSON object on stdout
//! verne-app --selfcheck-views <dump>
//!                                scripted run of the object views (instances, object panel,
//!                                path, dominator navigation, history, threads, fields)
//! verne-app --selfcheck-errors <fixture>
//!                                scripted run of the error screens (locked index, truncated
//!                                dump, dump changed while indexed; needs VERNE_INDEX_DIR)
//! ```
//!
//! The hidden flag `--in-memory` indexes in memory with no index folder (the browser build's
//! way), for checking that path. The hidden flag `--remote` has the views that read through
//! [`data::Data`] go through an in-process server, as in the browser build, and the
//! self-check compare their pages with the same rows read directly.
//!
//! Layout: [`scroll`], [`paging`] and [`lazy_tree`] are the widgets' logic without GPUI (tested
//! without a window); [`ui::vtable`] is the row-index table widget, [`ui::paged`] and
//! [`ui::tree_table`] its two models; [`adapter`] is the only module that reads the index;
//! [`sources`] turns it into rows; [`platform`] holds the file and thread seams.

// GPUI's builder methods and listeners take ownership and closures everywhere; these pedantic
// lints flag its idioms rather than mistakes.
#![allow(clippy::needless_pass_by_value)]
// GPUI's `Context<'a, T>` is written `Context<T>` throughout GPUI and its docs; spelling out
// `Context<'_, T>` in every listener adds noise, not information.
#![allow(elided_lifetimes_in_paths)]

mod adapter;
mod contents;
mod data;
mod format;
mod gpu;
mod inspector;
mod lazy_tree;
mod metrics;
mod objects;
mod open;
mod out;
mod paging;
mod platform;
mod records;
mod remote;
mod scroll;
mod selfcheck;
mod sources;
#[cfg(feature = "sql")]
mod sql_result;
mod ui;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use web_time::Instant;

use gpui_kit::{AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowOptions, px, size};

use selfcheck::SelfCheck;
use ui::shell::Shell;

const USAGE: &str = "usage: verne-app [--storage auto|memory|file] [<dump.hprof>]
       verne-app --selfcheck | --selfcheck-views | --selfcheck-errors <dump.hprof> [--in-memory]
       verne-app --shots <dump.hprof> [--theme <id>]   (prints SHOT lines, waits for a line on
                                                    stdin at each; --theme: every stop in it)
  --storage: where an index build keeps its scratch arrays; auto (the default, else the config
             file's storage) builds dumps over 2 GiB file-backed: little memory, slower";

struct Args {
    dump: Option<PathBuf>,
    selfcheck: Option<selfcheck::Mode>,
    /// Hidden: index in memory, both stages at once, with no index folder (the browser's way).
    in_memory: bool,
    /// `--theme <id>` of the screenshot tour.
    theme: Option<ui::style::Choice>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        dump: None,
        selfcheck: None,
        in_memory: false,
        theme: None,
    };
    let mut it = std::env::args_os().skip(1);
    while let Some(a) = it.next() {
        match a.to_str() {
            Some("--in-memory") => args.in_memory = true,
            // Hidden: views read through an in-process server.
            Some("--remote") => data::REMOTE.store(true, Ordering::Relaxed),
            Some("--theme") => {
                let id = it
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_default();
                match ui::style::Choice::parse(Some(&id)) {
                    Ok(c) => args.theme = Some(c),
                    Err(_) => return Err(format!("no theme is called {id:?}\n{USAGE}")),
                }
            }
            Some("--storage") => {
                let v = it
                    .next()
                    .and_then(|v| v.into_string().ok())
                    .unwrap_or_default();
                match v.parse() {
                    // A second `--storage` is ignored: the first is what the process was told.
                    Ok(mode) => {
                        let _ = open::STORAGE.set(mode);
                    }
                    Err(_) => {
                        return Err(format!(
                            "--storage takes auto, memory or file, not {v:?}\n{USAGE}"
                        ));
                    }
                }
            }
            Some("--selfcheck") => args.selfcheck = Some(selfcheck::Mode::Tables),
            Some("--selfcheck-views") => args.selfcheck = Some(selfcheck::Mode::Views),
            Some("--selfcheck-errors") => args.selfcheck = Some(selfcheck::Mode::Errors),
            Some("--shots") => args.selfcheck = Some(selfcheck::Mode::Shots),
            Some("-h" | "--help") => return Err(USAGE.into()),
            Some(s) if s.starts_with('-') => return Err(format!("unknown option {s}\n{USAGE}")),
            _ if args.dump.is_none() => args.dump = Some(PathBuf::from(a)),
            _ => return Err(USAGE.into()),
        }
    }
    if args.theme.is_some() && args.selfcheck != Some(selfcheck::Mode::Shots) {
        return Err(format!("--theme is an option of --shots\n{USAGE}"));
    }
    if args.selfcheck.is_some() && args.dump.is_none() {
        return Err(format!("--selfcheck needs a dump\n{USAGE}"));
    }
    Ok(args)
}

fn main() {
    #[cfg(target_family = "wasm")]
    let true = web_page() else { return };
    let started = Instant::now();
    metrics::set_start(started);
    // Before `main`: loading and linking the binary (10 ms resolution).
    let before_main = metrics::ms_since_process_start();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            out::err(&e);
            exit(2);
            return;
        }
    };
    #[cfg(not(target_family = "wasm"))]
    gpu::watch(started);
    let mode = args.selfcheck;
    let selfcheck = mode.is_some();
    let dump = args.dump;
    let in_memory = args.in_memory;
    let shots_theme = args.theme;
    // The theme the config file names; automated runs start in the system's (or the tour's).
    let (theme, theme_note) = if selfcheck {
        (shots_theme.unwrap_or_default(), None)
    } else {
        let config = verne_store::config::Config::load().unwrap_or_default();
        ui::style::configured_theme(config.theme.as_deref())
    };

    let app = gpui_kit::application();
    metrics::mark("platform_created");
    app.with_assets(ui::style::AppAssets).run(move |cx| {
        metrics::mark("event_loop_started");
        gpui_kit::init(cx);
        metrics::mark("kit_initialized");
        ui::style::register_fonts(cx);
        ui::style::install_themes(theme, theme_note, cx);
        metrics::mark("ui_font_picked");
        ui::style::warm_first_font(cx);
        ui::vtable::bind_keys(cx);
        ui::main_view::bind_keys(cx);
        ui::shell::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(1280.), px(820.)), cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions {
                title: Some("verne".into()),
                ..Default::default()
            }),
            app_id: Some(verne_store::config::APP_ID.into()),
            // GPUI halves the frame rate (to 30 Hz) while the system's power profile is
            // "power-saver". The app only draws on demand (input, data arriving), so the
            // saving is small and scrolling at half the display rate is not: draw at the
            // display's rate. Unfocused windows keep GPUI's 30 Hz limit.
            low_power_frame_interval: None,
            ..Default::default()
        };
        let check = mode.map(|m| SelfCheck::new(m, started, before_main));
        // The self-check opens the dump through the start screen's button and the file dialog
        // seam, and its copies never reach the user's clipboard: both go through `Scripted`.
        open::IN_MEMORY.store(in_memory, Ordering::Relaxed);
        let dump = if selfcheck {
            cx.set_global(platform::Scripted {
                shots_theme,
                ..selfcheck::scripted(dump, mode.unwrap_or(selfcheck::Mode::Tables))
            });
            None
        } else {
            dump
        };
        // A dump named on the command line starts opening now: an existing index is read
        // while the window is created and draws its first frame.
        let pending = dump.map(|path| Shell::begin(Shell::request(path, cx), cx));
        metrics::mark("window_requested");
        let task = gpui_kit::open_window(opts, cx, move |window, cx| {
            metrics::mark("window_created");
            // The window knows the system's appearance better than the app does on Linux.
            if theme == ui::style::Choice::System {
                ui::style::apply_theme(theme, window.appearance(), cx);
            }
            cx.new(|cx| {
                let mut shell = Shell::new(started, check);
                shell.first_open(pending, window, cx);
                shell
            })
        });
        cx.spawn(async move |cx| {
            let (window, shell) = task.await?;
            if selfcheck {
                // No automated run outlives the hard limit on someone's desktop.
                cx.background_executor()
                    .timer(
                        selfcheck::hard_limit()
                            .saturating_sub(gpu::time_before_retry())
                            .saturating_sub(started.elapsed()),
                    )
                    .await;
                let _ = cx.update_window(window, |_, _, cx| {
                    shell.update(cx, |s, cx| {
                        if let Some(mut sc) = s.selfcheck.take() {
                            sc.finish(s, "timeout", cx);
                        }
                    });
                });
                selfcheck::exit_soon();
            }
            anyhow::Ok(())
        })
        .detach();
    });
    exit(selfcheck::EXIT_CODE.load(Ordering::Acquire));
}

/// Prepares the browser's page; false when this run is not the interface: in a Web Worker the
/// same module only serves the protocol (GPUI never starts there), and `?selftest` checks the
/// plumbing instead.
#[cfg(target_family = "wasm")]
fn web_page() -> bool {
    if remote::web::in_worker() {
        remote::web::serve();
        return false;
    }
    // Panics and logs go to the browser's console.
    gpui_kit::platform::web_init();
    if remote::selftest::requested() {
        remote::selftest::start();
        return false;
    }
    true
}

/// Ends the process with status `code`. In the browser there is no process to end: `run`
/// returns at once and the page's event loop keeps the app going.
fn exit(code: i32) {
    #[cfg(not(target_family = "wasm"))]
    std::process::exit(code);
    #[cfg(target_family = "wasm")]
    let _ = code;
}
