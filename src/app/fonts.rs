//! Embedded fallback fonts (FIX 5).
//!
//! egui's default fonts (Ubuntu-Light + monochrome NotoEmoji + Hack) lack the
//! dingbats/arrows the UI uses (✓ U+2713, ✗ U+2717, ✕ U+2715, ← U+2190,
//! → U+2192) and broader symbol/math coverage. We embed three Noto TTFs and
//! register them as FALLBACKS for both Proportional and Monospace, keeping
//! Ubuntu-Light/Hack primary so the look is unchanged. The fonts are compiled
//! into the binary (`include_bytes!`) so a public release never depends on
//! system fonts being present.
//!
//! Fallback order matters: the symbol fonts are inserted *after* the primary
//! text fonts but *before* egui's icon/emoji fallbacks, so a dingbat/arrow
//! resolves from Noto Sans Symbols rather than being claimed (or dropped) by
//! an emoji face. egui's built-in emoji fallback is preserved.

use std::sync::Arc;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};

/// Broad Latin/Greek/Cyrillic + general punctuation/symbol coverage.
const NOTO_SANS: &[u8] = include_bytes!("../../assets/fonts/NotoSans-Regular.ttf");
/// Arrows (U+2190–21FF), math operators, geometric/technical symbols.
const NOTO_SYMBOLS: &[u8] = include_bytes!("../../assets/fonts/NotoSansSymbols-Regular.ttf");
/// Dingbats (U+2700–27BF: ✓ ✗ ✕ …), emoticons, transport/map symbols.
const NOTO_SYMBOLS2: &[u8] = include_bytes!("../../assets/fonts/NotoSansSymbols2-Regular.ttf");

/// The embedded fallback families, in resolution order (broad text first,
/// then symbols, then dingbats). Exposed for the unit test.
pub const FALLBACK_FONTS: &[(&str, &[u8])] = &[
    ("NotoSans", NOTO_SANS),
    ("NotoSansSymbols", NOTO_SYMBOLS),
    ("NotoSansSymbols2", NOTO_SYMBOLS2),
];

/// Build font definitions: egui defaults plus our embedded fallbacks inserted
/// ahead of the icon/emoji fallbacks in both families.
pub fn definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    for (name, bytes) in FALLBACK_FONTS {
        fonts
            .font_data
            .insert((*name).to_owned(), Arc::new(FontData::from_static(bytes)));
    }
    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        if let Some(chain) = fonts.families.get_mut(&family) {
            // Insert before egui's icon/emoji fallbacks (which start at
            // "egui-icons"); if absent, append. Primary text fonts stay first.
            let at = chain
                .iter()
                .position(|n| n == "egui-icons")
                .unwrap_or(chain.len());
            for (offset, (name, _)) in FALLBACK_FONTS.iter().enumerate() {
                chain.insert(at + offset, (*name).to_owned());
            }
        }
    }
    fonts
}

/// Install the embedded fallback fonts on the context (called once at init).
pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(definitions());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TrueType outlines start with 0x00010000; OpenType/CFF with "OTTO";
    /// TrueType collections with "ttcf". Accept the common valid magics.
    fn is_valid_font_magic(bytes: &[u8]) -> bool {
        bytes.starts_with(&[0x00, 0x01, 0x00, 0x00])
            || bytes.starts_with(b"OTTO")
            || bytes.starts_with(b"true")
            || bytes.starts_with(b"ttcf")
    }

    #[test]
    fn embedded_bytes_are_non_empty_and_valid_ttf() {
        for (name, bytes) in FALLBACK_FONTS {
            assert!(!bytes.is_empty(), "{name} is empty");
            assert!(
                is_valid_font_magic(bytes),
                "{name} has invalid font magic: {:02x?}",
                &bytes[..4.min(bytes.len())]
            );
        }
    }

    #[test]
    fn definitions_register_fallbacks_in_both_families() {
        let fonts = definitions();
        for (name, _) in FALLBACK_FONTS {
            assert!(
                fonts.font_data.contains_key(*name),
                "font_data missing {name}"
            );
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                let chain = fonts.families.get(&family).expect("family present");
                assert!(
                    chain.iter().any(|n| n == name),
                    "{family:?} chain missing {name}: {chain:?}"
                );
            }
        }
        // Primary text fonts stay first; symbol fonts precede emoji fallbacks.
        let prop = &fonts.families[&FontFamily::Proportional];
        assert_eq!(prop.first().map(String::as_str), Some("Ubuntu-Light"));
        let mono = &fonts.families[&FontFamily::Monospace];
        assert_eq!(mono.first().map(String::as_str), Some("Hack"));
        for chain in [prop, mono] {
            let symbols2 = chain.iter().position(|n| n == "NotoSansSymbols2").unwrap();
            if let Some(emoji) = chain.iter().position(|n| n == "NotoEmoji-Regular") {
                assert!(
                    symbols2 < emoji,
                    "symbols must resolve before emoji: {chain:?}"
                );
            }
        }
        // egui's built-in icon/emoji fallback is preserved (egui-icons ships
        // with default_fonts; NotoEmoji only when monochrome_emoji_fonts is on).
        assert!(fonts.font_data.contains_key("egui-icons"));
        for chain in [prop, mono] {
            assert!(chain.iter().any(|n| n == "egui-icons"));
        }
    }

    #[test]
    fn install_sets_fonts_on_context() {
        let ctx = egui::Context::default();
        install(&ctx);
        ctx.fonts(|f| {
            let families = f.families();
            assert!(families.contains(&FontFamily::Proportional));
            assert!(families.contains(&FontFamily::Monospace));
        });
    }
}
