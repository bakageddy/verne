//! The stock gpui-kit `DataTable` over the same 46M rows, and `--probe-stock`,
//! which drives it programmatically and reports where rows actually land.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::{
    ElementExt as _,
    table::{Column, TableDelegate, TableState},
};
use gpui_kit::*;

use crate::data::{ClassPool, TABLE_ROWS, table_columns, table_row};

pub struct StockDelegate {
    pub classes: Arc<ClassPool>,
    /// (row, bounds of the first cell's content) for every row painted.
    pub log: Rc<RefCell<Vec<(usize, Bounds<Pixels>)>>>,
    pub last_sort: Option<String>,
}

impl TableDelegate for StockDelegate {
    fn columns_count(&self, _: &App) -> usize {
        5
    }
    fn rows_count(&self, _: &App) -> usize {
        TABLE_ROWS as usize
    }
    fn column(&self, col: usize, _: &App) -> Column {
        let spec = &table_columns()[col];
        let c = Column::new(format!("c{col}"), spec.name.clone()).width(spec.width).sortable();
        if spec.numeric { c.text_right() } else { c }
    }
    fn perform_sort(
        &mut self,
        col: usize,
        sort: gpui_kit::component::table::ColumnSort,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) {
        let msg = format!("stock sort request: column {col} {sort:?}");
        println!("{msg}");
        self.last_sort = Some(msg);
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = table_row(&self.classes, row as u64).swap_remove(col);
        let d = div().child(text);
        if col == 0 {
            let log = self.log.clone();
            d.on_prepaint(move |b, _, _| log.borrow_mut().push((row, b))).into_any_element()
        } else {
            d.into_any_element()
        }
    }
    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        table_row(&self.classes, row as u64).swap_remove(col).to_string()
    }
}

pub fn new_stock_table(classes: Arc<ClassPool>, window: &mut Window, cx: &mut App) -> Entity<TableState<StockDelegate>> {
    cx.new(|cx| {
        TableState::new(StockDelegate { classes, log: Rc::default(), last_sort: None }, window, cx)
            .col_resizable(true)
            .sortable(true)
            .cell_selectable(true)
    })
}

/// Snapshot of what the stock table actually laid out in the last frame.
pub fn observe(label: &str, expect_row: Option<usize>, table: &Entity<TableState<StockDelegate>>, cx: &App) -> String {
    let t = table.read(cx);
    let handle = t.vertical_scroll_handle.0.borrow().base_handle.clone();
    let body = handle.bounds();
    let offset = handle.offset().y;
    let max = handle.max_offset().y;
    let mut rows = t.delegate().log.borrow().clone();
    rows.sort_by_key(|r| r.0);
    rows.dedup_by_key(|r| r.0);
    let top = |b: &Bounds<Pixels>| f64::from(b.origin.y - body.origin.y);
    let spacing_ok = rows.windows(2).all(|w| w[1].0 == w[0].0 + 1 && (top(&w[1].1) - top(&w[0].1) - 32.0).abs() < 0.01);
    // The cell content sits 0..32px inside its row; rows whose top is within the body are "visible".
    let vis: Vec<_> = rows.iter().filter(|r| top(&r.1) + 32.0 > 0.0 && top(&r.1) < f64::from(body.size.height)).collect();
    let first = vis.first().map(|r| (r.0, top(&r.1)));
    let last = vis.last().map(|r| (r.0, top(&r.1)));
    let expected_offset = expect_row.map(|r| -(r as f64) * 32.0);
    format!(
        "{{\"step\":\"{label}\",\"requested_row\":{},\"offset_f32\":{:.1},\"exact_offset_for_request\":{},\"max_offset_f32\":{:.1},\
         \"body_height\":{:.1},\"rows_laid_out\":{},\"row_spacing_exact_32px\":{spacing_ok},\
         \"first_visible\":{},\"first_visible_top_px\":{},\"last_visible\":{},\"last_visible_top_px\":{},\"last_row_reached\":{}}}",
        expect_row.map(|r| r.to_string()).unwrap_or("null".into()),
        f64::from(offset),
        expected_offset.map(|o| format!("{o:.1}")).unwrap_or("null".into()),
        f64::from(max),
        f64::from(body.size.height),
        rows.len(),
        first.map(|f| f.0.to_string()).unwrap_or("null".into()),
        first.map(|f| format!("{:.1}", f.1)).unwrap_or("null".into()),
        last.map(|f| f.0.to_string()).unwrap_or("null".into()),
        last.map(|f| format!("{:.1}", f.1)).unwrap_or("null".into()),
        rows.iter().any(|r| r.0 == TABLE_ROWS as usize - 1),
    )
}

pub type Step = Box<dyn FnOnce(&mut Window, &mut App)>;

/// Run each step, then wait two frames so layout has settled before the next.
pub fn run_steps(steps: Rc<RefCell<std::collections::VecDeque<Step>>>, window: &mut Window, cx: &mut App) {
    let Some(step) = steps.borrow_mut().pop_front() else { return };
    step(window, cx);
    window.refresh();
    window.on_next_frame(move |window, _| {
        window.refresh();
        window.on_next_frame(move |window, cx| run_steps(steps, window, cx));
    });
}

pub fn scroll_event(window: &mut Window, cx: &mut App, at: Point<Pixels>, delta: ScrollDelta) {
    window.dispatch_event(PlatformInput::MouseMove(MouseMoveEvent { position: at, ..Default::default() }), cx);
    window.dispatch_event(
        PlatformInput::Scroll(ScrollEvent { position: at, delta, touch_phase: TouchPhase::Moved, ..Default::default() }),
        cx,
    );
}

/// Steps for `--probe-stock`. Results are appended to `out`.
pub fn probe_steps(table: Entity<TableState<StockDelegate>>, out: Rc<RefCell<Vec<String>>>) -> Vec<Step> {
    let last = TABLE_ROWS as usize - 1;
    let mid = TABLE_ROWS as usize / 2;
    let mut steps: Vec<Step> = Vec::new();
    let clear = |t: &Entity<TableState<StockDelegate>>, cx: &mut App| t.read(cx).delegate().log.borrow_mut().clear();
    let obs = {
        let (table, out) = (table.clone(), out.clone());
        move |label: String, row: Option<usize>| -> Step {
            let (table, out) = (table.clone(), out.clone());
            Box::new(move |_, cx| out.borrow_mut().push(observe(&label, row, &table, cx)))
        }
    };
    let scroll_to = |row: usize| -> Step {
        let t = table.clone();
        Box::new(move |_, cx| {
            clear(&t, cx);
            t.update(cx, |t, cx| t.scroll_to_row(row, cx));
        })
    };
    let wheel = |dy: f32| -> Step {
        let t = table.clone();
        Box::new(move |window, cx| {
            clear(&t, cx);
            let b = t.read(cx).vertical_scroll_handle.0.borrow().base_handle.bounds();
            scroll_event(window, cx, b.center(), ScrollDelta::Pixels(point(px(0.), px(dy))));
        })
    };
    let reclear = |_: ()| -> Step {
        let t = table.clone();
        Box::new(move |window, cx| {
            clear(&t, cx);
            window.refresh();
        })
    };

    steps.push(reclear(()));
    steps.push(obs("initial".into(), Some(0)));
    {
        let out = out.clone();
        steps.push(Box::new(move |_, cx| out.borrow_mut().push(measure_stock_tree(cx))));
    }
    for (name, row) in [("row_1000", 1000), ("middle", mid), ("middle_plus_1", mid + 1), ("middle_plus_2", mid + 2),
        ("last_minus_20", last - 20), ("last_minus_19", last - 19), ("last", last)]
    {
        steps.push(scroll_to(row));
        steps.push(obs(format!("scroll_to_row {name}"), Some(row)));
    }
    // Wheel deltas near the top, then near the end (positive y = towards the top).
    steps.push(scroll_to(1000));
    steps.push(reclear(()));
    for dy in [-20.0, -20.0, -3.0 * 20.0] {
        steps.push(wheel(dy));
        steps.push(obs(format!("near row 1000: wheel {dy}px"), None));
    }
    steps.push(scroll_to(last - 200));
    steps.push(obs("scroll_to_row last-200".into(), Some(last - 200)));
    for dy in [-20.0, -20.0, -20.0, -60.0, 20.0, -100.0] {
        steps.push(wheel(dy));
        steps.push(obs(format!("near end: wheel {dy}px"), None));
    }
    // Drive to the very end with a large wheel delta.
    steps.push(wheel(-1.0e6));
    steps.push(obs("wheel -1e6 px (to end)".into(), None));
    steps.push(wheel(-1.0e6));
    steps.push(obs("wheel -1e6 px again".into(), None));
    steps
}

/// Cost of the stock gpui-kit tree with one node of 1,000,000 children: it
/// needs every child as a `TreeItem` up front and flattens all visible rows.
pub fn measure_stock_tree(cx: &mut App) -> String {
    use gpui_kit::component::tree::{TreeItem, TreeState};
    let rss0 = crate::bench::rss_kb();
    let t0 = std::time::Instant::now();
    let children: Vec<TreeItem> =
        (0..1_000_000).map(|i| TreeItem::new(format!("c{i}"), format!("child {i}"))).collect();
    let big = TreeItem::new("big", "BigNode").children(children).expanded(true);
    let built = t0.elapsed();
    let t1 = std::time::Instant::now();
    let state = cx.new(|cx| TreeState::new(cx).items(vec![big]));
    let flattened = t1.elapsed();
    let rss1 = crate::bench::rss_kb();
    let t2 = std::time::Instant::now();
    state.update(cx, |s, cx| {
        let items: Vec<TreeItem> = s.entry(0).map(|e| vec![e.item().clone()]).unwrap_or_default();
        s.set_items(items, cx) // what a toggle does internally: rebuild all entries
    });
    let rebuilt = t2.elapsed();
    format!(
        "{{\"step\":\"stock TreeState, 1 node with 1,000,000 children\",\"build_tree_items_ms\":{:.1},\"flatten_on_create_ms\":{:.1},\"rebuild_entries_ms\":{:.1},\"rss_delta_kb\":{}}}",
        built.as_secs_f64() * 1e3, flattened.as_secs_f64() * 1e3, rebuilt.as_secs_f64() * 1e3, rss1 as i64 - rss0 as i64
    )
}
