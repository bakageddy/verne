//! The app's type: which installed font the interface uses, and warming the font variants
//! it draws.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Font, FontWeight, Hsla, SharedString, TextRun, WindowTextSystem, font, px};

/// Sans families tried, in order, for the interface text when the theme asks for GPUI's
/// virtual `.SystemUIFont` (which on Linux means a font GPUI expects the app to embed).
const UI_FONTS: &[&str] = &[
    "Inter",
    "Noto Sans",
    "Cantarell",
    "Adwaita Sans",
    "Ubuntu",
    "DejaVu Sans",
    "Liberation Sans",
];

/// Points the theme at an installed sans family. Without one, every line laid out in the
/// missing family goes through font fallback, which on a machine with thousands of fonts opens
/// and maps font files during the first frames (100 to 200 ms each).
pub(crate) fn pick_ui_font(cx: &mut App) {
    if cx.theme().font_family.as_ref() != ".SystemUIFont" {
        return;
    }
    let names = cx.text_system().all_font_names();
    if let Some(f) = UI_FONTS.iter().find(|f| names.iter().any(|n| n == *f)) {
        gpui_kit::component::theme::Theme::global_mut(cx).font_family = SharedString::from(*f);
    }
}

/// Every character outside ASCII the app draws. A character the interface font lacks (the
/// tree's triangles, in some fonts) sends cosmic-text to a generic fallback family, which it
/// matches against every installed face like any new variant.
const SAMPLE: &str =
    "Aa0 %,.()[]@x \u{2026}\u{2190}\u{2192}\u{201c}\u{201d}\u{25B2}\u{25BC}\u{25B8}\u{25BE}";

/// Lays out [`SAMPLE`] in the font variants the app draws besides the first frame's, on a
/// helper thread while the index is being built. cosmic-text matches each new variant (family,
/// weight) and each fallback against every installed face, opening the variable ones; with
/// thousands of fonts installed that is 50 to 110 ms each (more under load), which would
/// otherwise land on the frame that first shows it (the main window's first frame, a first
/// bold heading). Frames drawn meanwhile wait for the text system's lock; the indexing screen
/// is the only one they can be.
pub(crate) fn warm_fonts(cx: &App) {
    warm(cx, false);
}

/// Lays out [`SAMPLE`] in the interface font and the monospace one at normal weight (the
/// indexing screen's) on a helper thread while the window and the GPU are set up, so the first
/// frame finds them matched.
pub(crate) fn warm_first_font(cx: &App) {
    warm(cx, true);
}

fn warm(cx: &App, first: bool) {
    let theme = cx.theme();
    let (sans, mono) = (theme.font_family.clone(), theme.mono_font_family.clone());
    let text = cx.text_system().clone();
    let spawned = std::thread::Builder::new()
        .name("font-warmup".into())
        .spawn(move || {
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
                    variant(&sans, FontWeight::BOLD),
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
                let _ = layout.layout_line(SAMPLE, px(14.), &[run], None);
            }
            crate::metrics::mark(if first {
                "first_fonts_warmed"
            } else {
                "fonts_warmed"
            });
        });
    if let Err(e) = spawned {
        crate::out::err(&format!("verne-app: cannot warm the fonts: {e}"));
    }
}
