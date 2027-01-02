//! The one list of views. The sidebar, the tabs, the waiting states, the history, the shots
//! tour and the self-check all go through [`VIEWS`]; adding a view is a data source, its
//! [`crate::ui::body::Body`], and one entry here.
//!
//! A view is opened with an [`Arg`]: nothing (the sidebar's views, one tab each), or the
//! class or object a row action was for (one tab per argument, titled after it). A view that
//! needs the full stage opens at once and waits in its tab until the stage is there.

use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::{App, Entity, SharedString, Window};

use crate::ui::body::{AnyBody, DumpState};
use crate::ui::views::{collections, compare, strings, summaries};

/// Every view the app has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ViewKind {
    Overview,
    LeakReport,
    Histogram,
    Dominators,
    Unreachable,
    Threads,
    Instances,
    TopConsumers,
    BigDrops,
    GcRoots,
    ClassLoaders,
    DuplicateClasses,
    RetainedSet,
    ImmediateDominators,
    Collections,
    Arrays,
    DuplicateStrings,
    FindStrings,
    CharArrayWaste,
    SystemProperties,
    HistogramDiff,
    DominatorDiff,
    ThreadDiff,
    #[cfg(feature = "sql")]
    Sql,
}

/// The sidebar's groups, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Group {
    Summary,
    Memory,
    Collections,
    Threads,
    Classes,
    /// Listed only while a baseline is open.
    Comparison,
    /// SQL over the index (the `sql` feature).
    Query,
}

impl Group {
    pub(crate) const ALL: [Self; 7] = [
        Self::Summary,
        Self::Memory,
        Self::Threads,
        Self::Classes,
        Self::Collections,
        Self::Comparison,
        Self::Query,
    ];

    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Summary => "Summary",
            Self::Memory => "Memory",
            Self::Collections => "Collections and strings",
            Self::Threads => "Threads",
            Self::Classes => "Roots and classes",
            Self::Comparison => "Compared with the baseline",
            Self::Query => "Query",
        }
    }
}

/// Which index stage a view needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    /// Objects, references, classes and roots: there when the window opens.
    Graph,
    /// Dominators, retained sizes, inbound references: built after.
    Full,
}

/// What a view is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) enum Arg {
    None,
    /// A class (its index, which is the id of its class object).
    Class(u32),
    /// One object.
    Object(u32),
}

/// What a view takes as its argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Takes {
    Nothing,
    /// Nothing from the sidebar (the whole heap), or a class (its instances) from a row.
    OptionalClass,
    /// Nothing from the sidebar, or one object from a row.
    OptionalObject,
    Class,
    /// A class (its instances) or one object.
    ClassOrObject,
}

/// Opens a view for `arg`: creates its body (its work starts in the background).
pub(crate) type Open = fn(&Entity<DumpState>, Arg, &mut Window, &mut App) -> Rc<dyn AnyBody>;

pub(crate) struct ViewSpec {
    pub kind: ViewKind,
    /// The sidebar's label, and the tab's title (with " of <argument>" after it).
    pub title: &'static str,
    /// Where the sidebar lists it; `None` for views opened from a row's actions.
    pub group: Option<Group>,
    /// From the full icon catalog (the ones not in the kit's default bundle are listed in
    /// [`crate::ui::style::AppAssets`]).
    pub icon: IconName,
    pub needs: Stage,
    pub takes: Takes,
    /// Whether the object panel shows under it (views that list objects).
    pub panel: bool,
    /// Whether the view reads only through [`crate::data::Data`].
    pub through_data: bool,
    pub open: Open,
}

pub(crate) static VIEWS: &[ViewSpec] = &[
    ViewSpec {
        kind: ViewKind::Overview,
        title: "Overview",
        group: Some(Group::Summary),
        icon: IconName::LayoutDashboard,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        // A click on a slice of its pie shows that object.
        panel: true,
        through_data: true,
        open: crate::ui::views::overview::open,
    },
    ViewSpec {
        kind: ViewKind::LeakReport,
        title: "Leak report",
        group: Some(Group::Summary),
        icon: IconName::TriangleAlert,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: false,
        through_data: false,
        open: crate::ui::views::leaks::open,
    },
    ViewSpec {
        kind: ViewKind::Histogram,
        title: "Histogram",
        group: Some(Group::Memory),
        icon: IconName::ChartPie,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: true,
        open: crate::ui::views::histogram::open,
    },
    ViewSpec {
        kind: ViewKind::Dominators,
        title: "Dominator tree",
        group: Some(Group::Memory),
        icon: IconName::Network,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: true,
        open: crate::ui::views::dominators::open,
    },
    ViewSpec {
        kind: ViewKind::Threads,
        title: "Threads",
        group: Some(Group::Threads),
        icon: IconName::Cpu,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: crate::ui::views::threads::open,
    },
    ViewSpec {
        kind: ViewKind::Instances,
        title: "Instances",
        group: None,
        icon: IconName::GalleryVerticalEnd,
        needs: Stage::Graph,
        takes: Takes::Class,
        panel: true,
        through_data: false,
        open: crate::ui::views::instances::open,
    },
    ViewSpec {
        kind: ViewKind::TopConsumers,
        title: "Top consumers",
        group: Some(Group::Memory),
        icon: IconName::ChartColumn,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: summaries::open_top_consumers,
    },
    ViewSpec {
        kind: ViewKind::BigDrops,
        title: "Big drops",
        group: Some(Group::Memory),
        icon: IconName::TrendingDown,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: summaries::open_big_drops,
    },
    ViewSpec {
        kind: ViewKind::Unreachable,
        title: "Unreachable objects",
        group: Some(Group::Memory),
        icon: IconName::Ghost,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: crate::ui::views::histogram::open_unreachable,
    },
    ViewSpec {
        kind: ViewKind::GcRoots,
        title: "GC roots",
        group: Some(Group::Classes),
        icon: IconName::Anchor,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: summaries::open_gc_roots,
    },
    ViewSpec {
        kind: ViewKind::ClassLoaders,
        title: "Class loaders",
        group: Some(Group::Classes),
        icon: IconName::Boxes,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: summaries::open_class_loaders,
    },
    ViewSpec {
        kind: ViewKind::DuplicateClasses,
        title: "Duplicate classes",
        group: Some(Group::Classes),
        icon: IconName::Layers,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: summaries::open_duplicate_classes,
    },
    ViewSpec {
        kind: ViewKind::RetainedSet,
        title: "Retained set",
        group: None,
        icon: IconName::Package,
        needs: Stage::Full,
        takes: Takes::ClassOrObject,
        panel: true,
        through_data: false,
        open: summaries::open_retained_set,
    },
    ViewSpec {
        kind: ViewKind::ImmediateDominators,
        title: "Immediate dominators",
        group: None,
        icon: IconName::ListTree,
        needs: Stage::Full,
        takes: Takes::ClassOrObject,
        panel: true,
        through_data: false,
        open: summaries::open_immediate_dominators,
    },
    ViewSpec {
        kind: ViewKind::Collections,
        title: "Collections",
        group: Some(Group::Collections),
        icon: IconName::Braces,
        needs: Stage::Graph,
        takes: Takes::OptionalClass,
        panel: false,
        through_data: false,
        open: collections::open_collections,
    },
    ViewSpec {
        kind: ViewKind::Arrays,
        title: "Arrays",
        group: Some(Group::Collections),
        icon: IconName::Brackets,
        needs: Stage::Graph,
        takes: Takes::OptionalClass,
        panel: false,
        through_data: false,
        open: collections::open_arrays,
    },
    ViewSpec {
        kind: ViewKind::DuplicateStrings,
        title: "Duplicate strings",
        group: Some(Group::Collections),
        icon: IconName::CopyPlus,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: strings::open_duplicates,
    },
    ViewSpec {
        kind: ViewKind::FindStrings,
        title: "Find strings",
        group: Some(Group::Collections),
        icon: IconName::TextSearch,
        needs: Stage::Graph,
        takes: Takes::OptionalObject,
        panel: true,
        through_data: false,
        open: strings::open_find,
    },
    ViewSpec {
        kind: ViewKind::CharArrayWaste,
        title: "Waste in char arrays",
        group: Some(Group::Collections),
        icon: IconName::Scissors,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: strings::open_char_waste,
    },
    ViewSpec {
        kind: ViewKind::SystemProperties,
        title: "System properties",
        group: Some(Group::Summary),
        icon: IconName::SlidersHorizontal,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: strings::open_props,
    },
    ViewSpec {
        kind: ViewKind::HistogramDiff,
        title: "Histogram difference",
        group: Some(Group::Comparison),
        icon: IconName::Diff,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: compare::open_histogram_diff,
    },
    ViewSpec {
        kind: ViewKind::DominatorDiff,
        title: "Dominator tree difference",
        group: Some(Group::Comparison),
        icon: IconName::GitCompare,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: compare::open_dominator_diff,
    },
    ViewSpec {
        kind: ViewKind::ThreadDiff,
        title: "Thread difference",
        group: Some(Group::Comparison),
        icon: IconName::ArrowLeftRight,
        needs: Stage::Full,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: compare::open_thread_diff,
    },
    #[cfg(feature = "sql")]
    ViewSpec {
        kind: ViewKind::Sql,
        title: "SQL",
        group: Some(Group::Query),
        icon: IconName::SquareTerminal,
        needs: Stage::Graph,
        takes: Takes::Nothing,
        panel: true,
        through_data: false,
        open: crate::ui::views::sql::open,
    },
];

/// The spec of `kind`.
pub(crate) fn spec(kind: ViewKind) -> &'static ViewSpec {
    VIEWS.iter().find(|s| s.kind == kind).unwrap_or(&VIEWS[0])
}

/// Whether this build offers the view: every view natively, in the browser only those that
/// read through [`crate::data::Data`].
pub(crate) fn offered(s: &ViewSpec) -> bool {
    !cfg!(target_family = "wasm") || s.through_data
}

/// Why `what` cannot be used in this build.
pub(crate) fn not_offered(what: &str) -> SharedString {
    format!("{what} is not in the browser build yet").into()
}

/// The sidebar's offered views in order; the comparison views only while `comparing`.
pub(crate) fn sidebar(comparing: bool) -> impl Iterator<Item = &'static ViewSpec> {
    Group::ALL
        .into_iter()
        .filter(move |g| comparing || *g != Group::Comparison)
        .flat_map(|g| {
            VIEWS
                .iter()
                .filter(move |s| s.group == Some(g) && offered(s))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_has_one_spec() {
        for (i, s) in VIEWS.iter().enumerate() {
            assert!(
                VIEWS[i + 1..].iter().all(|o| o.kind != s.kind),
                "{:?} twice",
                s.kind
            );
            assert_eq!(spec(s.kind).kind, s.kind);
        }
    }

    #[test]
    fn views_opened_for_an_argument_are_not_in_the_sidebar() {
        for s in VIEWS {
            let sidebar = matches!(
                s.takes,
                Takes::Nothing | Takes::OptionalClass | Takes::OptionalObject
            );
            assert_eq!(s.group.is_some(), sidebar, "{:?}", s.kind);
        }
    }
}
