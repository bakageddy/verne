#![allow(clippy::unreadable_literal)] // colours read as #RRGGBB, as in a theme file
//! The app's design system, in one place: the themes (each a palette: one accent, a few
//! semantic colours), the spacing scale, the type scale and fonts, the fixed sizes of the
//! window's parts, and the small drawing helpers every view shares (kind markers, share bars,
//! class names with their package dimmed, headings, centred states). Views take every colour,
//! size and gap from here; none of them has a value of its own.
//!
//! The palette also drives gpui-kit's theme ([`install_themes`], [`apply_theme`]), so the kit's
//! inputs, buttons, menus and tooltips match the app's own parts.

use std::borrow::Cow;
use std::rc::Rc;
use std::sync::OnceLock;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::theme::{Theme, ThemeConfig, ThemeMode};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Div, Font, FontWeight, Global, HighlightStyle, Hsla, IntoElement, ParentElement as _,
    SharedString, Styled as _, StyledText, TextRun, WindowAppearance, WindowTextSystem, div, font,
    px, rgb,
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
    /// A filled button hovered and pressed (white text on them too).
    pub button_hover: u32,
    pub button_active: u32,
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
    button_hover: 0x3573d8,
    button_active: 0x245bb5,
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
    button_hover: 0x1a56bd,
    button_active: 0x174aa3,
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

/// A theme the user can pick: its colours, and the id the config file names it by
/// (`theme = "<id>"`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ThemeDef {
    /// Stable and kebab-case: it is written to the config file.
    pub id: &'static str,
    pub name: &'static str,
    /// The menu groups the themes by family.
    pub family: &'static str,
    pub spec: Spec,
}

/// Every theme, grouped by family in menu order; the first two are the app's own, which
/// "Follow system" picks between.
///
/// How a scheme maps onto the app: `canvas` is its main background, `surface` its dimmer
/// chrome background (else the next step), `raised` the next step up, `hover` its cursor line.
/// `selected` is the canvas tinted toward the accent (a scheme's grey or mid-tone selection
/// leaves too little contrast for the dimmed text drawn on it). `accent_strong` is the accent
/// darkened until white text on it reads, and `button_hover`/`button_active` are it 10% and
/// 20% darker. Colours the contrast test rejects are moved by lightness only, as little as
/// passes; each theme lists those fields with their source values.
pub(crate) const THEMES: [ThemeDef; 15] = [
    ThemeDef {
        id: "verne-dark",
        name: "Verne Dark",
        family: "Verne",
        spec: DARK,
    },
    ThemeDef {
        id: "verne-light",
        name: "Verne Light",
        family: "Verne",
        spec: LIGHT,
    },
    // Moved for contrast (lightness only): text_faint a89984, danger fb4934.
    ThemeDef {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        family: "Gruvbox",
        spec: Spec {
            dark: true,
            canvas: 0x282828,
            surface: 0x1d2021,
            raised: 0x32302f,
            border: 0x3c3836,
            border_strong: 0x504945,
            text: 0xebdbb2,
            text_muted: 0xbdae93,
            text_faint: 0xafa18e,
            hover: 0x32302f,
            selected: 0x4a3626,
            accent: 0xfe8019,
            accent_strong: 0xaf3a03,
            button_hover: 0x9e3403,
            button_active: 0x8c2e02,
            track: 0x3c3836,
            danger: 0xfc7e6f,
            warning: 0xfabd2f,
            success: 0xb8bb26,
            kind_class: 0x83a598,
            kind_instance: 0x8ec07c,
            kind_array: 0xfabd2f,
            kind_thread: 0xd3869b,
            kind_loader: 0xb8bb26,
            kind_root: 0xfb4934,
            kind_package: 0xa89984,
        },
    },
    // Moved for contrast (lightness only): warning b57614, success 79740e, kind_array b57614.
    ThemeDef {
        id: "gruvbox-light",
        name: "Gruvbox Light",
        family: "Gruvbox",
        spec: Spec {
            dark: false,
            canvas: 0xfbf1c7,
            surface: 0xf2e5bc,
            raised: 0xf9f5d7,
            border: 0xebdbb2,
            border_strong: 0xbdae93,
            text: 0x3c3836,
            text_muted: 0x504945,
            text_faint: 0x665c54,
            hover: 0xf2e5bc,
            selected: 0xf6dcad,
            accent: 0xaf3a03,
            accent_strong: 0xaf3a03,
            button_hover: 0x9e3403,
            button_active: 0x8c2e02,
            track: 0xebdbb2,
            danger: 0x9d0006,
            warning: 0x89590f,
            success: 0x69650c,
            kind_class: 0x076678,
            kind_instance: 0x427b58,
            kind_array: 0xaf7213,
            kind_thread: 0x8f3f71,
            kind_loader: 0x79740e,
            kind_root: 0x9d0006,
            kind_package: 0x7c6f64,
        },
    },
    // Moved for contrast (lightness only): text_faint 6e7681.
    ThemeDef {
        id: "github-dark",
        name: "GitHub Dark",
        family: "GitHub",
        spec: Spec {
            dark: true,
            canvas: 0x0d1117,
            surface: 0x010409,
            raised: 0x161b22,
            border: 0x21262d,
            border_strong: 0x30363d,
            text: 0xe6edf3,
            text_muted: 0x8b949e,
            text_faint: 0x828a95,
            hover: 0x161b22,
            selected: 0x13233a,
            accent: 0x58a6ff,
            accent_strong: 0x1f6feb,
            button_hover: 0x1c64d4,
            button_active: 0x1959bc,
            track: 0x21262d,
            danger: 0xf85149,
            warning: 0xd29922,
            success: 0x3fb950,
            kind_class: 0x79c0ff,
            kind_instance: 0xf778ba,
            kind_array: 0xffa657,
            kind_thread: 0xd2a8ff,
            kind_loader: 0x7ee787,
            kind_root: 0xff7b72,
            kind_package: 0x8b949e,
        },
    },
    // Moved for contrast (lightness only): text_muted 656d76, text_faint 6e7781, accent 0969da, warning 9a6700, success 1a7f37.
    ThemeDef {
        id: "github-light",
        name: "GitHub Light",
        family: "GitHub",
        spec: Spec {
            dark: false,
            canvas: 0xffffff,
            surface: 0xf6f8fa,
            raised: 0xf6f8fa,
            border: 0xd8dee4,
            border_strong: 0xd0d7de,
            text: 0x1f2328,
            text_muted: 0x646b74,
            text_faint: 0x636b74,
            hover: 0xf6f8fa,
            selected: 0xe1edfb,
            accent: 0x0967d6,
            accent_strong: 0x0969da,
            button_hover: 0x085ec4,
            button_active: 0x0754ae,
            track: 0xd8dee4,
            danger: 0xcf222e,
            warning: 0x916100,
            success: 0x197b35,
            kind_class: 0x0969da,
            kind_instance: 0xbf3989,
            kind_array: 0xbc4c00,
            kind_thread: 0x8250df,
            kind_loader: 0x1a7f37,
            kind_root: 0xcf222e,
            kind_package: 0x6e7781,
        },
    },
    // Moved for contrast (lightness only): text_muted 9da9a0, text_faint 859289, danger e67e80, kind_package 859289, accent_strong a7c080.
    ThemeDef {
        id: "everforest-dark",
        name: "Everforest Dark",
        family: "Everforest",
        spec: Spec {
            dark: true,
            canvas: 0x2d353b,
            surface: 0x232a2e,
            raised: 0x343f44,
            border: 0x3d484d,
            border_strong: 0x4f585e,
            text: 0xd3c6aa,
            text_muted: 0xb0bab2,
            text_faint: 0xb1b9b3,
            hover: 0x343f44,
            selected: 0x414b46,
            accent: 0xa7c080,
            accent_strong: 0x657e3e,
            button_hover: 0x5b7138,
            button_active: 0x516532,
            track: 0x3d484d,
            danger: 0xeda4a5,
            warning: 0xdbbc7f,
            success: 0xa7c080,
            kind_class: 0x7fbbb3,
            kind_instance: 0x83c092,
            kind_array: 0xdbbc7f,
            kind_thread: 0xd699b6,
            kind_loader: 0xa7c080,
            kind_root: 0xe67e80,
            kind_package: 0x8b988f,
        },
    },
    // Moved for contrast (lightness only): text_muted 829181, text_faint 939f91, accent 8da101, danger f85552, warning dfa000, success 8da101, kind_class 3a94c5, kind_instance 35a77c, kind_array dfa000, kind_thread df69ba, kind_loader 8da101, kind_root f85552, kind_package 939f91, accent_strong 8da101.
    ThemeDef {
        id: "everforest-light",
        name: "Everforest Light",
        family: "Everforest",
        spec: Spec {
            dark: false,
            canvas: 0xfdf6e3,
            surface: 0xefebd4,
            raised: 0xf4f0d9,
            border: 0xe6e2cc,
            border_strong: 0xbdc3af,
            text: 0x5c6a72,
            text_muted: 0x606d5f,
            text_faint: 0x626d60,
            hover: 0xf4f0d9,
            selected: 0xeaedc8,
            accent: 0x627001,
            accent_strong: 0x6e7e01,
            button_hover: 0x637101,
            button_active: 0x586501,
            track: 0xe6e2cc,
            danger: 0xd40c09,
            warning: 0x8a6300,
            success: 0x627001,
            kind_class: 0x388ebd,
            kind_instance: 0x309770,
            kind_array: 0xaf7e00,
            kind_thread: 0xda52b0,
            kind_loader: 0x7d8f01,
            kind_root: 0xf7423e,
            kind_package: 0x7b8a79,
        },
    },
    // Moved for contrast (lightness only): text_muted 5c6370, text_faint 5c6370, accent 61afef, danger e06c75, kind_package 5c6370, accent_strong 61afef.
    ThemeDef {
        id: "one-dark",
        name: "One Dark",
        family: "One",
        spec: Spec {
            dark: true,
            canvas: 0x282c34,
            surface: 0x21252b,
            raised: 0x2c323c,
            border: 0x181a1f,
            border_strong: 0x3e4451,
            text: 0xabb2bf,
            text_muted: 0xa5abb5,
            text_faint: 0xa5abb5,
            hover: 0x2c323c,
            selected: 0x314152,
            accent: 0x65b1ef,
            accent_strong: 0x1579cc,
            button_hover: 0x136db8,
            button_active: 0x1161a3,
            track: 0x3e4451,
            danger: 0xe89399,
            warning: 0xe5c07b,
            success: 0x98c379,
            kind_class: 0x61afef,
            kind_instance: 0x56b6c2,
            kind_array: 0xe5c07b,
            kind_thread: 0xc678dd,
            kind_loader: 0x98c379,
            kind_root: 0xe06c75,
            kind_package: 0x828a98,
        },
    },
    // Moved for contrast (lightness only): text_muted a0a1a7, text_faint a0a1a7, accent 4078f2, danger e45649, warning c18401, success 50a14f, kind_array c18401, kind_loader 50a14f, kind_root e45649, kind_package a0a1a7, accent_strong 4078f2.
    ThemeDef {
        id: "one-light",
        name: "One Light",
        family: "One",
        spec: Spec {
            dark: false,
            canvas: 0xfafafa,
            surface: 0xeaeaeb,
            raised: 0xf2f2f2,
            border: 0xdbdbdc,
            border_strong: 0xbebec2,
            text: 0x383a42,
            text_muted: 0x676870,
            text_faint: 0x676870,
            hover: 0xf2f2f2,
            selected: 0xe0e8f9,
            accent: 0x175bef,
            accent_strong: 0x326ef1,
            button_hover: 0x2d63d9,
            button_active: 0x2858c1,
            track: 0xdbdbdc,
            danger: 0xc62c1d,
            warning: 0x8c6001,
            success: 0x3a753a,
            kind_class: 0x4078f2,
            kind_instance: 0x0184bc,
            kind_array: 0xb27a01,
            kind_thread: 0xa626a4,
            kind_loader: 0x4a9549,
            kind_root: 0xe45548,
            kind_package: 0x83848c,
        },
    },
    // Moved for contrast (lightness only): text_muted 908caa, text_faint 6e6a86, danger eb6f92, kind_instance 31748f, accent_strong c4a7e7.
    ThemeDef {
        id: "rose-pine",
        name: "Ros\u{e9} Pine",
        family: "Ros\u{e9} Pine",
        spec: Spec {
            dark: true,
            canvas: 0x191724,
            surface: 0x1f1d2e,
            raised: 0x26233a,
            border: 0x403d52,
            border_strong: 0x524f67,
            text: 0xe0def4,
            text_muted: 0x9995b1,
            text_faint: 0x9996ac,
            hover: 0x21202e,
            selected: 0x342e43,
            accent: 0xc4a7e7,
            accent_strong: 0x915cd2,
            button_hover: 0x8253bd,
            button_active: 0x744aa8,
            track: 0x26233a,
            danger: 0xeb7193,
            warning: 0xf6c177,
            success: 0x9ccfd8,
            kind_class: 0x9ccfd8,
            kind_instance: 0x3782a0,
            kind_array: 0xf6c177,
            kind_thread: 0xc4a7e7,
            kind_loader: 0xebbcba,
            kind_root: 0xeb6f92,
            kind_package: 0x908caa,
        },
    },
    // Moved for contrast (lightness only): text_muted 908caa, text_faint 6e6a86, danger eb6f92, accent_strong c4a7e7.
    ThemeDef {
        id: "rose-pine-moon",
        name: "Ros\u{e9} Pine Moon",
        family: "Ros\u{e9} Pine",
        spec: Spec {
            dark: true,
            canvas: 0x232136,
            surface: 0x2a273f,
            raised: 0x393552,
            border: 0x44415a,
            border_strong: 0x56526e,
            text: 0xe0def4,
            text_muted: 0xa4a1b9,
            text_faint: 0xa4a1b5,
            hover: 0x2a283e,
            selected: 0x3d3652,
            accent: 0xc4a7e7,
            accent_strong: 0x915cd2,
            button_hover: 0x8253bd,
            button_active: 0x744aa8,
            track: 0x393552,
            danger: 0xee82a0,
            warning: 0xf6c177,
            success: 0x9ccfd8,
            kind_class: 0x9ccfd8,
            kind_instance: 0x3e8fb0,
            kind_array: 0xf6c177,
            kind_thread: 0xc4a7e7,
            kind_loader: 0xea9a97,
            kind_root: 0xeb6f92,
            kind_package: 0x908caa,
        },
    },
    // Moved for contrast (lightness only): text_muted 797593, text_faint 9893a5, accent 907aa9, danger b4637a, warning ea9d34, kind_class 56949f, kind_array ea9d34, kind_thread 907aa9, kind_loader d7827e, kind_package 9893a5, accent_strong 907aa9.
    ThemeDef {
        id: "rose-pine-dawn",
        name: "Ros\u{e9} Pine Dawn",
        family: "Ros\u{e9} Pine",
        spec: Spec {
            dark: false,
            canvas: 0xfaf4ed,
            surface: 0xf2e9e1,
            raised: 0xfffaf3,
            border: 0xdfdad9,
            border_strong: 0xcecacd,
            text: 0x575279,
            text_muted: 0x65627d,
            text_faint: 0x686276,
            hover: 0xf4ede8,
            selected: 0xe9e0e2,
            accent: 0x725b8d,
            accent_strong: 0x856ca0,
            button_hover: 0x786190,
            button_active: 0x6a5680,
            track: 0xf2e9e1,
            danger: 0x9c4b62,
            warning: 0x8f590f,
            success: 0x286983,
            kind_class: 0x508a94,
            kind_instance: 0x286983,
            kind_array: 0xb67113,
            kind_thread: 0x8e78a8,
            kind_loader: 0xcc605b,
            kind_root: 0xb4637a,
            kind_package: 0x847e94,
        },
    },
    // Moved for contrast (lightness only): text_muted 7f7f7f, text_faint 505050, danger d64949, accent_strong 90a959.
    ThemeDef {
        id: "classic",
        name: "Classic",
        family: "Classic",
        spec: Spec {
            dark: true,
            canvas: 0x151515,
            surface: 0x202020,
            raised: 0x202020,
            border: 0x303030,
            border_strong: 0x505050,
            text: 0xa5a5a5,
            text_muted: 0x929292,
            text_faint: 0x929292,
            hover: 0x202020,
            selected: 0x292d20,
            accent: 0x90a959,
            accent_strong: 0x6a7d41,
            button_hover: 0x5f703a,
            button_active: 0x556434,
            track: 0x303030,
            danger: 0xdf7171,
            warning: 0xa99872,
            success: 0x90a959,
            kind_class: 0x6a9fb5,
            kind_instance: 0x75b5aa,
            kind_array: 0xa99872,
            kind_thread: 0xaa759f,
            kind_loader: 0x90a959,
            kind_root: 0xd64949,
            kind_package: 0x7f7f7f,
        },
    },
    // Moved for contrast (lightness only): text_muted 767676, text_faint 969896, danger e06c6c, warning a39a7e, kind_package 767676, accent_strong b5bd68.
    ThemeDef {
        id: "classic-tomorrow",
        name: "Classic Tomorrow",
        family: "Classic",
        spec: Spec {
            dark: true,
            canvas: 0x1d1f21,
            surface: 0x282a2e,
            raised: 0x282a2e,
            border: 0x373b41,
            border_strong: 0x585c5f,
            text: 0xaaaaaa,
            text_muted: 0x9f9f9f,
            text_faint: 0x9ea09e,
            hover: 0x282a2e,
            selected: 0x35382c,
            accent: 0xb5bd68,
            accent_strong: 0x747b36,
            button_hover: 0x686f31,
            button_active: 0x5d622b,
            track: 0x373b41,
            danger: 0xe58383,
            warning: 0xa79f84,
            success: 0xb5bd68,
            kind_class: 0x81a2be,
            kind_instance: 0x8abeb7,
            kind_array: 0xa39a7e,
            kind_thread: 0xb294bb,
            kind_loader: 0xb5bd68,
            kind_root: 0xe06c6c,
            kind_package: 0x808080,
        },
    },
];

/// The app's own themes in [`THEMES`].
pub(crate) const VERNE_DARK: usize = 0;
pub(crate) const VERNE_LIGHT: usize = 1;

/// The id that follows the system's appearance (also what an absent key means).
pub(crate) const SYSTEM_ID: &str = "system";

/// The theme asked for: the system's appearance (between the app's own dark and light), or one
/// of [`THEMES`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Choice {
    #[default]
    System,
    Named(usize),
}

impl Choice {
    /// The choice a config value names; `Err` with the value for an id no theme has.
    pub(crate) fn parse(id: Option<&str>) -> Result<Self, &str> {
        match id {
            None | Some(SYSTEM_ID) => Ok(Self::System),
            Some(id) => THEMES
                .iter()
                .position(|t| t.id == id)
                .map(Self::Named)
                .ok_or(id),
        }
    }

    /// What the config file stores for it.
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::System => SYSTEM_ID,
            Self::Named(i) => THEMES[i].id,
        }
    }

    /// The theme it shows under the system's appearance `a`.
    pub(crate) fn resolve(self, a: WindowAppearance) -> usize {
        match self {
            Self::Named(i) => i,
            Self::System => match a {
                WindowAppearance::Light | WindowAppearance::VibrantLight => VERNE_LIGHT,
                WindowAppearance::Dark | WindowAppearance::VibrantDark => VERNE_DARK,
            },
        }
    }
}

/// The theme in force, and the fonts its kit theme names.
struct Current {
    choice: Choice,
    index: usize,
    fonts: (Option<&'static str>, Option<&'static str>),
}

impl Global for Current {}

/// One theme's colours, ready to draw with.
#[derive(Debug, Clone, Copy)]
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
    /// The accent, faint: a focused table's selected cell outline, the go-to box's matches.
    pub accent_soft: Hsla,
    pub track: Hsla,
    pub danger: Hsla,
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
            accent_soft: soft(s.accent, if s.dark { 0.22 } else { 0.14 }),
            track: hsla(s.track),
            danger: hsla(s.danger),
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

/// Every theme's palette, built once.
static PALETTES: OnceLock<[Palette; THEMES.len()]> = OnceLock::new();

/// The palette of the theme in force.
pub(crate) fn pal(cx: &App) -> &'static Palette {
    let p = PALETTES.get_or_init(|| std::array::from_fn(|i| Palette::of(&THEMES[i].spec)));
    let i = cx.try_global::<Current>().map_or_else(
        || {
            if cx.theme().mode.is_dark() {
                VERNE_DARK
            } else {
                VERNE_LIGHT
            }
        },
        |c| c.index,
    );
    &p[i]
}

/// The theme in force.
pub(crate) fn current_theme(cx: &App) -> &'static ThemeDef {
    &THEMES[cx.try_global::<Current>().map_or(VERNE_DARK, |c| c.index)]
}

/// The theme asked for (the menu's check mark).
pub(crate) fn theme_choice(cx: &App) -> Choice {
    cx.try_global::<Current>()
        .map_or_else(Choice::default, |c| c.choice)
}

// ---- fonts ----

/// The bundled family for the interface text ([`BUNDLED_FONTS`]).
const BUNDLED_UI: &str = "IBM Plex Sans";

/// The bundled family for numbers, ids and addresses ([`BUNDLED_FONTS`]).
const BUNDLED_MONO: &str = "Geist Mono";

/// Sans families tried, in order, for the interface text.
#[cfg(not(target_family = "wasm"))]
const UI_FONTS: &[&str] = &[
    BUNDLED_UI,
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
#[cfg(not(target_family = "wasm"))]
const MONO_FONTS: &[&str] = &[
    BUNDLED_MONO,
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
#[cfg(not(target_family = "wasm"))]
fn pick_fonts(cx: &App) -> (Option<&'static str>, Option<&'static str>) {
    let names = cx.text_system().all_font_names();
    let find = |list: &[&'static str]| {
        list.iter()
            .find(|f| names.iter().any(|n| n == **f))
            .copied()
    };
    (find(UI_FONTS), find(MONO_FONTS))
}

/// The browser has no system fonts: both families are the bundled ones (a family the text
/// system does not have would panic when resolved).
#[cfg(target_family = "wasm")]
fn pick_fonts(_: &App) -> (Option<&'static str>, Option<&'static str>) {
    (Some(BUNDLED_UI), Some(BUNDLED_MONO))
}

/// The fonts built into the binary, in the weights the app draws: IBM Plex Sans for the
/// interface text and Geist Mono for monospace (both under the SIL Open Font License 1.1,
/// `assets/fonts/ibm-plex-sans/OFL.txt` and `assets/fonts/geist-mono/OFL.txt`).
const BUNDLED_FONTS: &[&[u8]] = &[
    include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-Regular.ttf"),
    include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-Medium.ttf"),
    include_bytes!("../../assets/fonts/ibm-plex-sans/IBMPlexSans-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/geist-mono/GeistMono-Regular.ttf"),
    include_bytes!("../../assets/fonts/geist-mono/GeistMono-Medium.ttf"),
    include_bytes!("../../assets/fonts/geist-mono/GeistMono-SemiBold.ttf"),
];

/// Hands [`BUNDLED_FONTS`] to the text system, once at startup and before [`pick_fonts`],
/// so they are found like installed ones (and on a platform with no system fonts at all).
pub(crate) fn register_fonts(cx: &App) {
    let fonts = BUNDLED_FONTS.iter().map(|f| Cow::Borrowed(*f)).collect();
    if let Err(e) = cx.text_system().add_fonts(fonts) {
        crate::out::err(&format!("verne-app: cannot load the bundled fonts: {e}"));
    }
}

// ---- the kit's theme ----

/// The kit's theme file for one palette: its components' colours come from ours.
#[allow(clippy::too_many_lines)] // one line per colour of the kit's theme file
fn theme_config(def: &ThemeDef, fonts: (Option<&str>, Option<&str>)) -> Option<ThemeConfig> {
    let s = &def.spec;
    let h = |x: u32| format!("#{x:06x}");
    let a = |x: u32, alpha: u8| format!("#{x:06x}{alpha:02x}");
    let mut v = serde_json::json!({
        "name": def.name,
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
        ("primary.hover.background", h(s.button_hover)),
        ("primary.active.background", h(s.button_active)),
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

/// What the status bar says once about the configured theme (an id no theme has).
struct ThemeNote(Option<SharedString>);

impl Global for ThemeNote {}

/// The theme the config file names (`theme = "<id>"`); an id no theme has follows the
/// system, with a note for the status bar ([`take_theme_note`]).
pub(crate) fn configured_theme(id: Option<&str>) -> (Choice, Option<SharedString>) {
    match Choice::parse(id) {
        Ok(c) => (c, None),
        Err(id) => (
            Choice::System,
            Some(
                format!(
                    "No theme is called \"{id}\" (the config file's theme): following the system"
                )
                .into(),
            ),
        ),
    }
}

/// The note about the configured theme, once.
pub(crate) fn take_theme_note(cx: &mut App) -> Option<SharedString> {
    cx.try_global::<ThemeNote>()?;
    cx.global_mut::<ThemeNote>().0.take()
}

/// Picks the app's fonts and puts `choice` in force (the config file's, or the system's
/// appearance); `note` is said once in the status bar.
pub(crate) fn install_themes(choice: Choice, note: Option<SharedString>, cx: &mut App) {
    let fonts = pick_fonts(cx);
    let appearance = cx.window_appearance();
    cx.set_global(Current {
        choice,
        index: choice.resolve(appearance),
        fonts,
    });
    cx.set_global(ThemeNote(note));
    apply_theme(choice, appearance, cx);
}

/// Puts `choice` in force for every window: the app's palette ([`pal`]) and the kit's theme,
/// rebuilt from the same colours. `appearance` is the system's, for [`Choice::System`].
pub(crate) fn apply_theme(choice: Choice, appearance: WindowAppearance, cx: &mut App) {
    let index = choice.resolve(appearance);
    let fonts = cx.try_global::<Current>().map_or((None, None), |c| c.fonts);
    cx.set_global(Current {
        choice,
        index,
        fonts,
    });
    let def = &THEMES[index];
    let Some(config) = theme_config(def, fonts) else {
        return;
    };
    let mode = if def.spec.dark {
        ThemeMode::Dark
    } else {
        ThemeMode::Light
    };
    let kept = (
        cx.theme().font_family.clone(),
        cx.theme().mono_font_family.clone(),
    );
    {
        let t = Theme::global_mut(cx);
        if def.spec.dark {
            t.dark_theme = Rc::new(config);
        } else {
            t.light_theme = Rc::new(config);
        }
    }
    Theme::change(mode, None, cx);
    Theme::update(cx, |t| {
        t.font_family = fonts.0.map_or(kept.0, Into::into);
        t.mono_font_family = fonts.1.map_or(kept.1, Into::into);
        t.font_size = px(TEXT_MD);
        t.mono_font_size = px(TEXT_MD);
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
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

    /// Every text colour on every background it is drawn on reaches WCAG AA (4.5:1), in every
    /// theme; the markers' colours reach the 3:1 of graphics.
    #[test]
    fn text_contrast_is_aa_in_every_theme() {
        for ThemeDef { id, spec: s, .. } in THEMES {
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
                    assert!(c >= 4.5, "{id}: {name} {t:06x} on {g:06x}: {c:.2}");
                }
            }
            for b in [s.accent_strong, s.button_hover, s.button_active] {
                assert!(contrast(0xffffff, b) >= 4.5, "{id}: button text on {b:06x}");
            }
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
                    assert!(contrast(k, g) >= 3.0, "{id}: marker {k:06x} on {g:06x}");
                }
            }
        }
    }

    #[test]
    fn theme_ids_are_unique_kebab_case_and_parse() {
        for (i, t) in THEMES.iter().enumerate() {
            assert!(
                t.id.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "{}",
                t.id
            );
            assert_ne!(t.id, SYSTEM_ID);
            assert_eq!(Choice::parse(Some(t.id)), Ok(Choice::Named(i)));
            assert_eq!(Choice::Named(i).id(), t.id);
        }
        assert_eq!(Choice::parse(None), Ok(Choice::System));
        assert_eq!(Choice::parse(Some("system")), Ok(Choice::System));
        assert_eq!(Choice::parse(Some("solarized")), Err("solarized"));
        assert_eq!(Choice::System.resolve(WindowAppearance::Dark), VERNE_DARK);
        assert_eq!(Choice::System.resolve(WindowAppearance::Light), VERNE_LIGHT);
        // The families stay together, in menu order.
        let mut seen: Vec<&str> = Vec::new();
        for t in &THEMES {
            if seen.last() != Some(&t.family) {
                assert!(!seen.contains(&t.family), "{} split", t.family);
                seen.push(t.family);
            }
        }
        // Every theme's kit theme file is valid.
        for t in &THEMES {
            assert!(theme_config(t, (None, None)).is_some(), "{}", t.id);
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
        Package,
        Ghost,
        Braces,
        Brackets,
        CopyPlus,
        TextSearch,
        Scissors,
        SlidersHorizontal,
        Diff,
        GitCompare,
        ArrowLeftRight,
        Files
    ]
);

/// The kit's icons and the few more the sidebar uses. Natively all are compiled in (nothing
/// is fetched); in the browser the kit's come from the site's `assets/` folder.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct AppAssets;

/// The kit's own asset source.
#[cfg(not(target_family = "wasm"))]
fn kit_assets() -> gpui_kit::assets::Assets {
    gpui_kit::assets::Assets
}

/// The kit's own asset source, one for the whole run (it caches what it fetched). It fetches
/// from the page's directory, so the site works under any path.
#[cfg(target_family = "wasm")]
fn kit_assets() -> &'static gpui_kit::assets::Assets {
    static KIT: std::sync::LazyLock<gpui_kit::assets::Assets> =
        std::sync::LazyLock::new(|| gpui_kit::assets::Assets::new(crate::remote::web::site_dir()));
    &KIT
}

impl gpui_kit::AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui_kit::Result<Option<std::borrow::Cow<'static, [u8]>>> {
        match kit_assets().load(path) {
            Ok(Some(b)) => Ok(Some(b)),
            _ => ExtraIcons.load(path),
        }
    }

    fn list(&self, path: &str) -> gpui_kit::Result<Vec<SharedString>> {
        let mut l = kit_assets().list(path).unwrap_or_default();
        l.extend(ExtraIcons.list(path)?);
        Ok(l)
    }
}
