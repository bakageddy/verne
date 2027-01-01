//! The app's type: which installed font the interface uses, and warming the font variants
//! it draws.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::{App, Font, FontWeight, SharedString, font};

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

/// Matches the font variants the app draws besides the first frame's (sans at normal weight)
/// on a helper thread while the index is being built. cosmic-text matches each new variant
/// (family, weight) against every installed face, opening the variable ones; with thousands
/// of fonts installed that is 50 to 110 ms per variant, which would otherwise land on the
/// frame that first shows it (the main window's first frame, a first bold heading).
pub(crate) fn warm_fonts(cx: &App) {
    warm(cx, false);
}

/// Matches the interface font (sans, normal weight) on a helper thread while the window and
/// the GPU are set up, so the first frame finds it matched (about 70 ms here, in parallel with
/// the 70 to 170 ms the window takes).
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
                vec![variant(&sans, FontWeight::NORMAL)]
            } else {
                vec![
                    variant(&mono, FontWeight::NORMAL),
                    variant(&sans, FontWeight::MEDIUM),
                    variant(&sans, FontWeight::SEMIBOLD),
                    variant(&sans, FontWeight::BOLD),
                ]
            };
            // One at a time: each holds the text system's lock while it matches, and frames
            // that lay out new text wait for it.
            for f in &fonts {
                text.prewarm_fonts(std::slice::from_ref(f));
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            crate::metrics::mark(if first {
                "first_font_warmed"
            } else {
                "fonts_warmed"
            });
        });
    if let Err(e) = spawned {
        crate::out::err(&format!("verne-app: cannot warm the fonts: {e}"));
    }
}
