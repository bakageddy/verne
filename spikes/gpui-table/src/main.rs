//! verne GPUI table spike (throwaway evidence, not product code).
//!
//! ```text
//! cargo build --release
//! VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.json ./target/release/gpui-table-spike --demo
//! VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.json ./target/release/gpui-table-spike --bench
//! VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/radeon_icd.json ./target/release/gpui-table-spike --probe-stock
//! ```
//! The session's VK_ICD_FILENAMES points at Nix Mesa ICDs the system Vulkan
//! loader rejects; without the override GPUI finds no GPU and never opens a
//! window (it hangs silently). `VERNE_SPIKE_FETCH_MS` sets the simulated
//! engine delay (default 5). `--bench` also writes `bench-frames.csv`.

extern crate gpui_kit as gpui;

mod bench;
mod data;
mod stock;
mod tree;
mod vtable;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::component::{
    ActiveTheme as _, h_flex,
    tab::{Tab, TabBar},
    table::{DataTable, TableState},
    v_flex,
};
use gpui_kit::*;

use data::{ClassPool, FETCH_DELAY, PagedModel, SlowSource};
use stock::StockDelegate;
use tree::TreeModel;
use vtable::VTable;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Demo,
    Bench,
    ProbeStock,
}

pub struct SpikeApp {
    pub tab: usize,
    pub table: Entity<VTable<PagedModel>>,
    pub tree: Entity<VTable<TreeModel>>,
    pub stock: Entity<TableState<StockDelegate>>,
    pub bench: Option<bench::Bench>,
    pub frame: Rc<RefCell<bench::FrameClock>>,
}

impl SpikeApp {
    fn new(mode: Mode, started: Instant, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let classes = Arc::new(ClassPool::new());
        // VERNE_SPIKE_FETCH_MS overrides the simulated engine delay (default 5 ms).
        let delay = std::env::var("VERNE_SPIKE_FETCH_MS").ok().and_then(|v| v.parse().ok())
            .map(Duration::from_millis).unwrap_or(FETCH_DELAY);
        let src = Arc::new(SlowSource { classes: classes.clone(), delay });
        let table = cx.new(|cx| VTable::new(PagedModel::new(src), cx));
        let tree = cx.new(|cx| VTable::new(TreeModel::new(classes.clone()), cx));
        let stock = stock::new_stock_table(classes, window, cx);
        table.read(cx).focus.clone().focus(window, cx);
        let frame = Rc::new(RefCell::new(bench::FrameClock::new(started)));
        let tab = if mode == Mode::ProbeStock { 2 } else { 0 };
        let bench = (mode == Mode::Bench).then(|| bench::Bench::new(&table, &tree));
        Self { tab, table, tree, stock, bench, frame }
    }
}

impl Render for SpikeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame.borrow_mut().render_start();
        if self.frame.borrow().first_paint.is_none() {
            eprintln!("[spike] first render");
        }
        if let Some(mut b) = self.bench.take() {
            b.on_frame(self, window, cx);
            self.bench = Some(b);
            window.request_animation_frame();
        }
        let theme = cx.theme().clone();
        let content: AnyElement = match self.tab {
            0 => self.table.clone().into_any_element(),
            1 => self.tree.clone().into_any_element(),
            _ => DataTable::new(&self.stock).stripe(true).into_any_element(),
        };
        let clock = self.frame.clone();
        v_flex()
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(
                h_flex().child(
                    TabBar::new("tabs")
                        .selected_index(self.tab)
                        .child(Tab::new().label("Histogram: 46,235,721 rows (row-index scrolling, 5 ms async pages)"))
                        .child(Tab::new().label("Dominator tree (lazy tree-table)"))
                        .child(Tab::new().label("Stock gpui-kit DataTable (46M rows)"))
                        .on_click(cx.listener(|this, ix: &usize, window, cx| {
                            this.tab = *ix;
                            // The body height is only known after layout; hand the new tab the
                            // current one's so its first frame lays out the right number of rows.
                            let vh = this.table.read(cx).viewport_h.max(this.tree.read(cx).viewport_h);
                            this.table.update(cx, |t, _| t.viewport_h = vh);
                            this.tree.update(cx, |t, _| t.viewport_h = vh);
                            match ix {
                                0 => this.table.read(cx).focus.clone().focus(window, cx),
                                1 => this.tree.read(cx).focus.clone().focus(window, cx),
                                _ => {}
                            }
                            cx.notify();
                        })),
                ),
            )
            .child(div().flex_1().min_h_0().child(content))
            // Last child: its paint runs after everything above has painted.
            .child(canvas(|_, _, _| {}, move |_, _, _, _| clock.borrow_mut().paint_end()).size_0())
    }
}

fn main() {
    let started = Instant::now();
    let mode = match std::env::args().nth(1).as_deref() {
        None | Some("--demo") => Mode::Demo,
        Some("--bench") => Mode::Bench,
        Some("--probe-stock") => Mode::ProbeStock,
        Some(other) => {
            eprintln!("unknown argument {other}; use --demo, --bench or --probe-stock");
            std::process::exit(2);
        }
    };

    env_logger::init();
    eprintln!("[spike] mode start");
    gpui_kit::application().with_assets(gpui_kit::assets::Assets).run(move |cx| {
        eprintln!("[spike] app running");
        gpui_kit::init(cx);
        vtable::bind_keys(cx);
        let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
        let opts = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some("verne gpui-table spike".into()), ..Default::default() }),
            ..Default::default()
        };
        let task = gpui_kit::open_window(opts, cx, move |window, cx| {
            eprintln!("[spike] building root view");
            cx.new(|cx| SpikeApp::new(mode, started, window, cx))
        });
        cx.spawn(async move |cx| {
            let (window, app) = task.await?;
            eprintln!("[spike] window open at {:?}", started.elapsed());
            if mode == Mode::ProbeStock {
                let out = Rc::new(RefCell::new(Vec::new()));
                cx.update_window(window, |_, window, cx| {
                    let stock = app.read(cx).stock.clone();
                    let mut steps = stock::probe_steps(stock, out.clone());
                    let out2 = out.clone();
                    steps.push(Box::new(move |_, cx| {
                        println!("[\n{}\n]", out2.borrow().join(",\n"));
                        cx.quit();
                    }));
                    stock::run_steps(Rc::new(RefCell::new(VecDeque::from(steps))), window, cx);
                })?;
            }
            // Hard stop so no automated run outlives 15 s on the user's desktop.
            if mode != Mode::Demo {
                cx.background_executor().timer(Duration::from_secs(14)).await;
                eprintln!("timeout: quitting after 14 s");
                let _ = cx.update_window(window, |_, window, cx| {
                    app.update(cx, |app, _| {
                        if let Some(b) = app.bench.as_mut() {
                            b.finish(&app.frame.borrow(), "timeout");
                        }
                    });
                    let _ = window;
                });
                cx.update(|cx| cx.quit());
            }
            anyhow::Ok(())
        })
        .detach();
    });
}
