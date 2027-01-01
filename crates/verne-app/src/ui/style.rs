#![allow(clippy::unreadable_literal)] // colours read as #RRGGBB, as in a theme file
//! The app's design system, in one place: the palette (dark and light, one accent, a few
//! semantic colours), the spacing scale, the type scale and fonts, the fixed sizes of the
//! window's parts, and the small drawing helpers every view shares (kind markers, share bars,
//! class names with their package dimmed, headings, centred states). Views take every colour,
//! size and gap from here; none of them has a value of its own.
//!
//! The palette also drives gpui-kit's theme ([`install_themes`]), so the kit's inputs, buttons,
//! menus and tooltips match the app's own parts.

use std::rc::Rc;
use std::sync::OnceLock;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Div, Font, FontWeight, HighlightStyle, Hsla, IntoElement, ParentElement as _,
    SharedString, Styled as _, StyledText, TextRun, Window, WindowAppearance, WindowTextSystem,
    div, font, px, rgb,
};

// ---- sizes ----

/// Height of a table row and of a table header, in pixels.
pub(crate) const ROW_H: f64 = 24.0;
/// Narrowest a column can be dragged to.
pub(crate) const MIN_COL_W: f32 = 48.0;
/// Width of a table's scrollbar track.
pub(crate) const SCROLLBAR_W: f32 = 10.0;
/// Indent per tree level.
pub(crate) const INDENT: f32 = 16.0;
/// Width of a tree row's disclosure triangle.
pub(crate) const DISCLOSURE_W: f32 = 16.0;
/// Side of a row's kind marker.
pub(crate) const MARKER: f32 = 16.0;
/// Height of a table's footer line.
pub(crate) const STATUS_H: f32 = 22.0;
/// Width of the label column of a key-value list (overview details).
pub(crate) const LABEL_W: f32 = 180.0;
/// The top bar, the tab strip, a view's toolbar and the status bar.
pub(crate) const TOPBAR_H: f32 = 40.0;
pub(crate) const TABBAR_H: f32 = 32.0;
pub(crate) const TOOLBAR_H: f32 = 40.0;
pub(crate) const STATUSBAR_H: f32 = 24.0;
/// The navigation sidebar, open and folded to its icons.
pub(crate) const SIDEBAR_W: f32 = 208.0;
pub(crate) const SIDEBAR_FOLDED_W: f32 = 44.0;
/// The object panel under the tables: its first height, the least it can be dragged to, and
/// the least the view above it keeps.
pub(crate) const PANEL_H: f32 = 320.0;
pub(crate) const PANEL_MIN_H: f32 = 140.0;
pub(crate) const VIEW_MIN_H: f32 = 160.0;
/// The drag handle between the view and the object panel.
pub(crate) const SPLITTER_H: f32 = 6.0;
/// Width of a share column's bar (the percentage's text sits right of it).
pub(crate) const SHARE_TEXT_W: f32 = 56.0;
/// Corner radius of small parts (markers, inputs, cards) and of large ones (popovers).
pub(crate) const RADIUS: f32 = 4.0;
pub(crate) const RADIUS_LG: f32 = 6.0;
/// Widest a block of reading text (a verdict, an error) is set.
pub(crate) const MEASURE: f32 = 760.0;

/// The spacing scale: every gap and padding is one of these.
pub(crate) mod sp {
    pub(crate) const XS: f32 = 2.0;
    pub(crate) const S: f32 = 4.0;
    pub(crate) const M: f32 = 8.0;
    pub(crate) const L: f32 = 12.0;
    pub(crate) const XL: f32 = 16.0;
    pub(crate) const XXL: f32 = 24.0;
    pub(crate) const XXXL: f32 = 32.0;
}

/// The type scale: small (captions, headers, the status bar), body (tables and labels) and
/// heading (view titles, the overview's figures).
pub(crate) const TEXT_SM: f32 = 12.0;
pub(crate) const TEXT_MD: f32 = 13.0;
pub(crate) const TEXT_LG: f32 = 17.0;

// ---- palette ----

/// One theme's colours as `0xRRGGBB` (what the kit's theme file takes, and what the contrast
/// test reads).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Spec {
    pub dark: bool,
    /// Tables and the main content.
    pub canvas: u32,
    /// Chrome: the sidebar, the top bar, the status bar.
    pub surface: u32,
    /// Headers, cards, popovers.
    pub raised: u32,
    pub border: u32,
    pub border_strong: u32,
    pub text: u32,
    pub text_muted: u32,
    /// The dimmed part of a name (a class's package, an address).
    pub text_faint: u32,
    pub hover: u32,
    pub selected: u32,
    pub accent: u32,
    /// Filled buttons and the active tab's marker (white text on it).
    pub accent_strong: u32,
    /// A share bar's track, and soft accent tints.
    pub track: u32,
    pub danger: u32,
    pub warning: u32,
    pub success: u32,
    pub kind_class: u32,
    pub kind_instance: u32,
    pub kind_array: u32,
    pub kind_thread: u32,
    pub kind_loader: u32,
    pub kind_root: u32,
    pub kind_package: u32,
}

pub(crate) const DARK: Spec = Spec {
    dark: true,
    canvas: 0x1a1c21,
    surface: 0x15171b,
    raised: 0x21242a,
    border: 0x2b2f37,
    border_strong: 0x3c424c,
    text: 0xdde1e7,
    text_muted: 0xa0a7b3,
    text_faint: 0x959daa,
    hover: 0x22252b,
    selected: 0x1f3354,
    accent: 0x5b9cff,
    accent_strong: 0x2a66c9,
    track: 0x2a2e36,
    danger: 0xff7b7b,
    warning: 0xe5b454,
    success: 0x7dcf8b,
    kind_class: 0x6ea8ff,
    kind_instance: 0x4fc1b5,
    kind_array: 0xe3b25a,
    kind_thread: 0xb48cf2,
    kind_loader: 0x8fcf6b,
    kind_root: 0xf0787a,
    kind_package: 0x9aa4b2,
};

pub(crate) const LIGHT: Spec = Spec {
    dark: false,
    canvas: 0xffffff,
    surface: 0xf4f5f7,
    raised: 0xf8f9fb,
    border: 0xe1e4e9,
    border_strong: 0xc6ccd5,
    text: 0x1c1f24,
    text_muted: 0x535a65,
    text_faint: 0x5c6571,
    hover: 0xf0f2f5,
    selected: 0xe0eafc,
    accent: 0x1f63d6,
    accent_strong: 0x1f63d6,
    track: 0xe6e9ee,
    danger: 0xc4302b,
    warning: 0x935d00,
    success: 0x1e7033,
    kind_class: 0x1f63d6,
    kind_instance: 0x0d7a70,
    kind_array: 0x935d00,
    kind_thread: 0x7a4fd1,
    kind_loader: 0x3d7a1e,
    kind_root: 0xc4302b,
    kind_package: 0x5d6673,
};

/// One theme's colours, ready to draw with.
#[derive(Debug, Clone, Copy)]
#[allow(
    dead_code,
    reason = "TEMP: the leak report and grouping views use the rest"
)]
pub(crate) struct Palette {
    pub dark: bool,
    pub canvas: Hsla,
    pub surface: Hsla,
    pub raised: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    pub text_faint: Hsla,
    pub hover: Hsla,
    pub selected: Hsla,
    pub accent: Hsla,
    pub accent_strong: Hsla,
    /// Text on [`Palette::accent_strong`].
    pub on_accent: Hsla,
    /// The accent, faint: a focused table's selected cell outline, the go-to box's matches.
    pub accent_soft: Hsla,
    pub track: Hsla,
    pub danger: Hsla,
    pub danger_soft: Hsla,
    pub warning: Hsla,
    pub warning_soft: Hsla,
    pub success: Hsla,
    pub kind_class: Hsla,
    pub kind_instance: Hsla,
    pub kind_array: Hsla,
    pub kind_thread: Hsla,
    pub kind_loader: Hsla,
    pub kind_root: Hsla,
    pub kind_package: Hsla,
}

pub(crate) fn hsla(hex: u32) -> Hsla {
    rgb(hex).into()
}

impl Palette {
    fn of(s: &Spec) -> Self {
        let soft = |hex: u32, a: f32| hsla(hex).opacity(a);
        Self {
            dark: s.dark,
            canvas: hsla(s.canvas),
            surface: hsla(s.surface),
            raised: hsla(s.raised),
            border: hsla(s.border),
            border_strong: hsla(s.border_strong),
            text: hsla(s.text),
            text_muted: hsla(s.text_muted),
            text_faint: hsla(s.text_faint),
            hover: hsla(s.hover),
            selected: hsla(s.selected),
            accent: hsla(s.accent),
            accent_strong: hsla(s.accent_strong),
            on_accent: hsla(0xffffff),
            accent_soft: soft(s.accent, if s.dark { 0.22 } else { 0.14 }),
            track: hsla(s.track),
            danger: hsla(s.danger),
            danger_soft: soft(s.danger, if s.dark { 0.14 } else { 0.09 }),
            warning: hsla(s.warning),
            warning_soft: soft(s.warning, if s.dark { 0.14 } else { 0.10 }),
            success: hsla(s.success),
            kind_class: hsla(s.kind_class),
            kind_instance: hsla(s.kind_instance),
            kind_array: hsla(s.kind_array),
            kind_thread: hsla(s.kind_thread),
            kind_loader: hsla(s.kind_loader),
            kind_root: hsla(s.kind_root),
            kind_package: hsla(s.kind_package),
        }
    }
}

static PALETTES: OnceLock<[Palette; 2]> = OnceLock::new();

/// The palette of the theme in force.
pub(crate) fn pal(cx: &App) -> &'static Palette {
    let p = PALETTES.get_or_init(|| [Palette::of(&DARK), Palette::of(&LIGHT)]);
    if cx.theme().mode.is_dark() {
        &p[0]
    } else {
        &p[1]
    }
}

// ---- fonts ----

/// Sans families tried, in order, for the interface text.
const UI_FONTS: &[&str] = &[
    "Inter",
    "Noto Sans",
    "Cantarell",
    "Adwaita Sans",
    "Ubuntu",
    "DejaVu Sans",
    "Liberation Sans",
];

/// Monospace families tried, in order, for numbers, ids and addresses (all have tabular
/// figures: every glyph is one width).
const MONO_FONTS: &[&str] = &[
    "JetBrains Mono",
    "Cascadia Mono",
    "Fira Mono",
    "Source Code Pro",
    "Hack",
    "DejaVu Sans Mono",
    "Noto Sans Mono",
    "Liberation Mono",
];

/// The installed families the app draws with: `(interface, monospace)`. `None` keeps the
/// kit's choice. Without an installed sans family every line would go through font fallback,
/// which on a machine with thousands of fonts opens and maps font files during the first
/// frames (100 to 200 ms each).
fn pick_fonts(cx: &App) -> (Option<&'static str>, Option<&'static str>) {
    let names = cx.text_system().all_font_names();
    let find = |list: &[&'static str]| {
        list.iter()
            .find(|f| names.iter().any(|n| n == **f))
            .copied()
    };
    (find(UI_FONTS), find(MONO_FONTS))
}

// ---- the kit's theme ----

/// The kit's theme file for one palette: its components' colours come from ours.
#[allow(clippy::too_many_lines)] // one line per colour of the kit's theme file
fn theme_config(s: &Spec, fonts: (Option<&str>, Option<&str>)) -> Option<ThemeConfig> {
    let h = |x: u32| format!("#{x:06x}");
    let a = |x: u32, alpha: u8| format!("#{x:06x}{alpha:02x}");
    let (hover_btn, active_btn) = if s.dark {
        (0x3573d8, 0x245bb5)
    } else {
        (0x1a56bd, 0x174aa3)
    };
    let mut v = serde_json::json!({
        "name": if s.dark { "verne dark" } else { "verne light" },
        "mode": if s.dark { "dark" } else { "light" },
        "font.size": TEXT_MD,
        "mono_font.size": TEXT_MD,
        "radius": 4,
        "radius.lg": 6,
        "shadow": false,
    });
    let colors: Vec<(&str, String)> = vec![
        ("background", h(s.canvas)),
        ("foreground", h(s.text)),
        ("border", h(s.border)),
        ("input.border", h(s.border_strong)),
        ("ring", h(s.accent)),
        ("caret", h(s.text)),
        ("selection.background", a(s.accent, 0x55)),
        ("muted.background", h(s.surface)),
        ("muted.foreground", h(s.text_muted)),
        ("accent.background", h(s.hover)),
        ("accent.foreground", h(s.text)),
        ("popover.background", h(s.raised)),
        ("popover.foreground", h(s.text)),
        ("primary.background", h(s.accent_strong)),
        ("primary.hover.background", h(hover_btn)),
        ("primary.active.background", h(active_btn)),
        ("primary.foreground", "#ffffff".to_owned()),
        ("secondary.background", h(s.raised)),
        ("secondary.hover.background", h(s.hover)),
        ("secondary.active.background", h(s.track)),
        ("secondary.foreground", h(s.text)),
        ("link", h(s.accent)),
        ("link.hover", h(s.accent)),
        ("link.active", h(s.accent)),
        ("danger.background", h(s.danger)),
        ("danger.foreground", h(s.canvas)),
        ("warning.background", h(s.warning)),
        ("warning.foreground", h(s.canvas)),
        ("success.background", h(s.success)),
        ("success.foreground", h(s.canvas)),
        ("info.background", h(s.accent)),
        ("info.foreground", h(s.canvas)),
        ("list.background", h(s.canvas)),
        ("list.even.background", h(s.canvas)),
        ("list.head.background", h(s.raised)),
        ("list.hover.background", h(s.hover)),
        ("list.active.background", h(s.selected)),
        ("list.active.border", h(s.accent)),
        ("table.background", h(s.canvas)),
        ("table.even.background", h(s.canvas)),
        ("table.head.background", h(s.raised)),
        ("table.head.foreground", h(s.text_muted)),
        ("table.hover.background", h(s.hover)),
        ("table.active.background", h(s.selected)),
        ("table.active.border", h(s.accent)),
        ("table.row.border", h(s.border)),
        ("tab.background", h(s.surface)),
        ("tab.active.background", h(s.canvas)),
        ("tab.foreground", h(s.text_muted)),
        ("tab.active.foreground", h(s.text)),
        ("tab_bar.background", h(s.surface)),
        ("title_bar.background", h(s.surface)),
        ("title_bar.border", h(s.border)),
        ("status_bar.background", h(s.surface)),
        ("status_bar.border", h(s.border)),
        ("sidebar.background", h(s.surface)),
        ("sidebar.foreground", h(s.text)),
        ("sidebar.border", h(s.border)),
        ("sidebar.accent.background", h(s.hover)),
        ("sidebar.accent.foreground", h(s.text)),
        ("sidebar.primary.background", h(s.accent_strong)),
        ("sidebar.primary.foreground", "#ffffff".to_owned()),
        ("scrollbar.background", a(s.canvas, 0)),
        ("scrollbar.thumb.background", h(s.border_strong)),
        ("scrollbar.thumb.hover.background", h(s.text_faint)),
        ("skeleton.background", h(s.track)),
        ("switch.background", h(s.border_strong)),
        ("progress.bar.background", h(s.accent)),
        ("drag.border", h(s.accent)),
        ("drop_target.background", a(s.accent, 0x30)),
    ];
    let colors: serde_json::Map<String, serde_json::Value> = colors
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.into()))
        .collect();
    if let Some(obj) = v.as_object_mut() {
        obj.insert("colors".into(), colors.into());
    }
    if let (Some(ui), Some(obj)) = (fonts.0, v.as_object_mut()) {
        obj.insert("font.family".into(), ui.into());
    }
    if let (Some(mono), Some(obj)) = (fonts.1, v.as_object_mut()) {
        obj.insert("mono_font.family".into(), mono.into());
    }
    serde_json::from_value(v).ok()
}

/// Installs the app's two themes and picks its fonts; the theme follows the system's light or
/// dark appearance until the user picks one ([`set_mode`]).
pub(crate) fn install_themes(cx: &mut App) {
    let fonts = pick_fonts(cx);
    let (Some(dark), Some(light)) = (theme_config(&DARK, fonts), theme_config(&LIGHT, fonts))
    else {
        return;
    };
    let mode = system_mode(cx.window_appearance());
    {
        let t = Theme::global_mut(cx);
        t.dark_theme = Rc::new(dark);
        t.light_theme = Rc::new(light);
    }
    Theme::change(mode, None, cx);
    Theme::update(cx, |t| {
        if let Some(f) = fonts.0 {
            t.font_family = f.into();
        }
        if let Some(f) = fonts.1 {
            t.mono_font_family = f.into();
        }
        t.font_size = px(TEXT_MD);
        t.mono_font_size = px(TEXT_MD);
    });
}

pub(crate) fn system_mode(a: WindowAppearance) -> ThemeMode {
    match a {
        WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
        WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
    }
}

/// Switches the theme (the menu's choice, or the system's appearance while none was made).
pub(crate) fn set_mode(mode: ThemeMode, window: &mut Window, cx: &mut App) {
    let fonts = (
        cx.theme().font_family.clone(),
        cx.theme().mono_font_family.clone(),
    );
    Theme::change(mode, Some(window), cx);
    // The theme file sets the same families; keep them if the kit reset them.
    Theme::update(cx, |t| {
        t.font_family = fonts.0;
        t.mono_font_family = fonts.1;
    });
}

// ---- font warming ----

/// Every character outside ASCII the app draws. A character the interface font lacks (the
/// tree's triangles, in some fonts) sends cosmic-text to a generic fallback family, which it
/// matches against every installed face like any new variant.
const SAMPLE: &str = "Aa0 %,.()[]@x \u{2026}\u{2190}\u{2192}\u{201c}\u{201d}\u{25B2}\u{25BC}\u{25B8}\u{25BE}\u{00b7}\u{2014}";

/// Lays out [`SAMPLE`] in the font variants the app draws besides the first frame's, in the
/// background (through the platform seam). cosmic-text matches each new variant (family,
/// weight) and each fallback against every installed face, opening the variable ones; with
/// thousands of fonts installed that is 50 to 110 ms each (more under load), which would
/// otherwise land on the frame that first shows it. Frames drawn meanwhile wait for the text
/// system's lock, so this starts once the first useful frame is on screen.
pub(crate) fn warm_fonts(cx: &App) {
    warm(cx, false);
}

/// Lays out [`SAMPLE`] in the interface font and the monospace one at normal weight in the
/// background while the window and the GPU are set up, so the first frame finds them matched.
pub(crate) fn warm_first_font(cx: &App) {
    warm(cx, true);
}

fn warm(cx: &App, first: bool) {
    let theme = cx.theme();
    let (sans, mono) = (theme.font_family.clone(), theme.mono_font_family.clone());
    let text = cx.text_system().clone();
    crate::platform::background(cx, move || {
        let variant = |family: &SharedString, weight| Font {
            weight,
            ..font(family.clone())
        };
        let fonts: Vec<Font> = if first {
            vec![
                variant(&sans, FontWeight::NORMAL),
                variant(&mono, FontWeight::NORMAL),
            ]
        } else {
            vec![
                variant(&sans, FontWeight::MEDIUM),
                variant(&sans, FontWeight::SEMIBOLD),
                variant(&mono, FontWeight::MEDIUM),
            ]
        };
        // A window's text system of its own: it shares the fonts and their caches.
        let layout = WindowTextSystem::new(text);
        for f in fonts {
            let run = TextRun {
                len: SAMPLE.len(),
                font: f,
                color: Hsla::default(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let _ = layout.layout_line(SAMPLE, px(TEXT_MD), &[run], None);
        }
        crate::metrics::mark(if first {
            "first_fonts_warmed"
        } else {
            "fonts_warmed"
        });
    })
    .detach();
}

// ---- drawing helpers ----

/// What a row stands for, shown as a small marker before its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[allow(dead_code, reason = "TEMP: the grouped histogram uses packages")]
pub(crate) enum Kind {
    Class,
    Instance,
    Array,
    Thread,
    ClassLoader,
    GcRoot,
    Package,
    /// A stack frame, a section or another row that is not an object.
    Group,
}

impl Kind {
    pub(crate) fn of(k: verne_engine::ObjectKind) -> Self {
        match k {
            verne_engine::ObjectKind::Instance => Self::Instance,
            verne_engine::ObjectKind::Array => Self::Array,
            verne_engine::ObjectKind::Class => Self::Class,
            verne_engine::ObjectKind::ClassLoader => Self::ClassLoader,
            verne_engine::ObjectKind::Thread => Self::Thread,
        }
    }

    fn glyph(self) -> &'static str {
        match self {
            Self::Class => "C",
            Self::Instance => "o",
            Self::Array => "[]",
            Self::Thread => "T",
            Self::ClassLoader => "L",
            Self::GcRoot => "R",
            Self::Package => "P",
            Self::Group => "\u{00b7}",
        }
    }

    #[allow(dead_code, reason = "TEMP: the grouped histogram names its markers")]
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Class => "class",
            Self::Instance => "instance",
            Self::Array => "array",
            Self::Thread => "thread",
            Self::ClassLoader => "class loader",
            Self::GcRoot => "GC root",
            Self::Package => "package",
            Self::Group => "group",
        }
    }

    fn color(self, p: &Palette) -> Hsla {
        match self {
            Self::Class => p.kind_class,
            Self::Instance => p.kind_instance,
            Self::Array => p.kind_array,
            Self::Thread => p.kind_thread,
            Self::ClassLoader => p.kind_loader,
            Self::GcRoot => p.kind_root,
            Self::Package => p.kind_package,
            Self::Group => p.text_faint,
        }
    }
}

/// The marker of a row's kind: its letter on a tint of its colour.
pub(crate) fn marker(kind: Kind, p: &Palette, mono: &SharedString) -> Div {
    let c = kind.color(p);
    div()
        .flex_shrink_0()
        .w(px(MARKER))
        .h(px(MARKER))
        .rounded(px(RADIUS))
        .flex()
        .items_center()
        .justify_center()
        .when(kind != Kind::Group, |d| {
            d.bg(c.opacity(if p.dark { 0.16 } else { 0.11 }))
        })
        .text_color(c)
        .font_family(mono.clone())
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(kind.glyph())
}

/// Where a class name's package ends: `java.util.HashMap$Node` splits after `java.util.`.
/// Array brackets and generics do not count; a name without a package has none.
pub(crate) fn package_len(name: &str) -> usize {
    let head = name.split(['[', '<', ' ']).next().unwrap_or(name);
    head.rfind('.').map_or(0, |i| i + 1)
}

/// `text` with the package of the class name at `name_at` dimmed, and everything from `" @ "`
/// on (an object's address and string) dimmed too: how names and object labels are drawn.
pub(crate) fn name_runs(text: SharedString, p: &Palette) -> StyledText {
    let s: &str = text.as_ref();
    let faint = HighlightStyle {
        color: Some(p.text_faint),
        ..HighlightStyle::default()
    };
    let (start, body) = match s.strip_prefix("class ") {
        Some(rest) => (6, rest),
        None => (0, s),
    };
    let mut runs = Vec::with_capacity(3);
    if start > 0 {
        runs.push((0..start, faint));
    }
    let pkg = package_len(body);
    if pkg > 0 {
        runs.push((start..start + pkg, faint));
    }
    if let Some(at) = s.find(" @ ") {
        // The address, up to a string's text (which stays in the text colour).
        let end = s[at..].find(" \"").map_or(s.len(), |q| at + q);
        runs.push((at..end, faint));
    }
    StyledText::new(text).with_highlights(runs)
}

/// A share of the whole as a thin bar (the column's text sits beside it).
pub(crate) fn share_bar(fraction: f32, p: &Palette) -> Div {
    let f = fraction.clamp(0.0, 1.0);
    div()
        .flex_1()
        .min_w(px(sp::XL))
        .h(px(4.))
        .rounded(px(2.))
        .bg(p.track)
        .child(
            div()
                .h_full()
                .rounded(px(2.))
                .bg(p.accent)
                .w(gpui_kit::relative(f)),
        )
}

/// The fraction in a share cell (`"39.36%"`): the cells are formatted text, the bar is drawn
/// from it. `None` for an empty cell.
pub(crate) fn share_of(cell: &str) -> Option<f32> {
    cell.trim_end_matches('%')
        .trim()
        .parse::<f32>()
        .ok()
        .map(|v| v / 100.0)
}

/// A section's heading: small capitals in the muted colour, as a code editor's panel titles.
pub(crate) fn heading(text: impl Into<SharedString>, p: &Palette) -> Div {
    div()
        .text_size(px(TEXT_SM))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(p.text_muted)
        .child(text.into().to_uppercase())
}

/// What a view shows while it waits, when it is empty, or when it failed: centred, with what
/// it is doing and its current step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StateTone {
    Waiting,
    Empty,
    Failed,
}

pub(crate) fn centred_state(
    tone: StateTone,
    title: impl Into<SharedString>,
    detail: Option<SharedString>,
    step: Option<SharedString>,
    p: &Palette,
) -> Div {
    let (icon, color) = match tone {
        StateTone::Waiting => (gpui_kit::component::IconName::LoaderCircle, p.accent),
        StateTone::Empty => (gpui_kit::component::IconName::Inbox, p.text_faint),
        StateTone::Failed => (gpui_kit::component::IconName::TriangleAlert, p.danger),
    };
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(sp::M))
        .p(px(sp::XXL))
        .child(
            gpui_kit::component::Icon::new(icon)
                .size(px(22.))
                .text_color(color),
        )
        .child(
            div()
                .text_size(px(TEXT_LG))
                .text_color(if tone == StateTone::Failed {
                    p.danger
                } else {
                    p.text
                })
                .child(title.into()),
        )
        .when_some(detail, |d, t| {
            d.child(
                div()
                    .max_w(px(MEASURE))
                    .text_center()
                    .text_size(px(TEXT_MD))
                    .text_color(p.text_muted)
                    .child(t),
            )
        })
        .when_some(step, |d, s| {
            d.child(
                div()
                    .mt(px(sp::S))
                    .px(px(sp::M))
                    .py(px(sp::XS))
                    .rounded(px(RADIUS))
                    .bg(p.accent_soft)
                    .text_size(px(TEXT_SM))
                    .text_color(p.text)
                    .child(s),
            )
        })
}

/// A path shortened in the middle to about `max` characters (`/home/…/dumps/app.hprof`):
/// the start says where it is, the end which file it is.
pub(crate) fn middle_ellipsis(s: &str, max: usize) -> String {
    let n = s.chars().count();
    if n <= max || max < 8 {
        return s.to_owned();
    }
    let keep = max - 1;
    let head = keep * 2 / 5;
    let tail = keep - head;
    let h: String = s.chars().take(head).collect();
    let t: String = s.chars().skip(n - tail).collect();
    format!("{h}\u{2026}{t}")
}

/// A keyboard shortcut as a small key cap (menus, tooltips, the go-to box).
pub(crate) fn key_cap(keys: &'static str, p: &Palette) -> impl IntoElement {
    div()
        .px(px(sp::S))
        .rounded(px(RADIUS))
        .border_1()
        .border_color(p.border_strong)
        .text_size(px(11.))
        .text_color(p.text_muted)
        .child(keys)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lum(hex: u32) -> f64 {
        let c = |v: u32| {
            let s = f64::from(v & 0xff) / 255.0;
            if s <= 0.039_28 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * c(hex >> 16) + 0.7152 * c(hex >> 8) + 0.0722 * c(hex)
    }

    fn contrast(a: u32, b: u32) -> f64 {
        let (x, y) = (lum(a), lum(b));
        (x.max(y) + 0.05) / (x.min(y) + 0.05)
    }

    /// Every text colour on every background it is drawn on reaches WCAG AA (4.5:1), in both
    /// themes; the markers' colours reach the 3:1 of graphics.
    #[test]
    fn text_contrast_is_aa_in_both_themes() {
        for s in [DARK, LIGHT] {
            let grounds = [s.canvas, s.surface, s.raised, s.hover, s.selected];
            let texts = [
                ("text", s.text),
                ("muted", s.text_muted),
                ("faint", s.text_faint),
                ("accent", s.accent),
                ("danger", s.danger),
                ("warning", s.warning),
                ("success", s.success),
            ];
            for (name, t) in texts {
                for g in grounds {
                    let c = contrast(t, g);
                    assert!(
                        c >= 4.5,
                        "{name} {t:06x} on {g:06x}: {c:.2} (dark {})",
                        s.dark
                    );
                }
            }
            assert!(contrast(0xffffff, s.accent_strong) >= 4.5, "button text");
            let kinds = [
                s.kind_class,
                s.kind_instance,
                s.kind_array,
                s.kind_thread,
                s.kind_loader,
                s.kind_root,
                s.kind_package,
            ];
            for k in kinds {
                for g in grounds {
                    assert!(contrast(k, g) >= 3.0, "marker {k:06x} on {g:06x}");
                }
            }
        }
    }

    #[test]
    fn packages_split_at_the_last_dot_of_the_name() {
        assert_eq!(package_len("java.util.HashMap$Node"), 10);
        assert_eq!(package_len("java.lang.Object[]"), 10);
        assert_eq!(package_len("long[]"), 0);
        assert_eq!(package_len("java.util.HashMap @ 0x10"), 10);
    }

    #[test]
    fn shares_parse_from_their_cells() {
        assert!(share_of("39.36%").is_some_and(|f| (f - 0.3936).abs() < 1e-6));
        assert_eq!(share_of(""), None);
    }

    #[test]
    fn long_paths_are_shortened_in_the_middle() {
        let p = "/home/someone/projects/dumps/2026/app-server-heap.hprof";
        let s = middle_ellipsis(p, 30);
        assert_eq!(s.chars().count(), 30);
        assert!(s.starts_with("/home/"));
        assert!(s.ends_with("heap.hprof"));
        assert_eq!(middle_ellipsis("short", 30), "short");
    }
}

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        ChartColumn,
        TrendingDown,
        Anchor,
        Boxes,
        Layers,
        ListTree,
        Package
    ]
);

/// The kit's icons and the few more the sidebar uses, all compiled in (nothing is fetched).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AppAssets;

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match gpui_kit::assets::Assets.load(path) {
            Ok(Some(b)) => Ok(Some(b)),
            _ => ExtraIcons.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut l = gpui_kit::assets::Assets.list(path).unwrap_or_default();
        l.extend(ExtraIcons.list(path)?);
        Ok(l)
    }
}
