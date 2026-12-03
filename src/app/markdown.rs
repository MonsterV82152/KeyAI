//! Markdown rendering for assistant answers.
//!
//! Uses `egui_commonmark` (pulldown-cmark based) with a persistent
//! [`CommonMarkCache`]: layout is cached per text, so finalized answers cost
//! nothing on later frames; a streaming answer re-parses as it grows, which
//! is cheap at typical answer sizes. Links render as egui hyperlinks and are
//! opened by eframe's `links` feature.
//!
//! List alignment (FIX 2): `egui_commonmark` paints each bullet as a circle
//! centered in a body-height box and bottom-aligns it with the item text, and
//! it already gives wrapped item lines a hanging indent via `horizontal_wrapped`.
//! The transcript, however, sets a large `item_spacing.y` (10 px) for breathing
//! room between messages; inherited by the viewer it spreads list items apart
//! and makes bullets look detached from their text. We normalize spacing/indent
//! for the markdown region (and restore it afterwards so the transcript/footer
//! keep their own rhythm) and use a tight, consistent `indentation_spaces` so
//! nested lists indent uniformly. The symbol fonts from [`super::fonts`] ensure
//! any literal `•`/arrow glyphs in the text resolve from a proper face.

use eframe::egui;
use egui_commonmark::{CommonMarkCache, CommonMarkViewer};

/// Consistent left indent for nested list levels (in body-font spaces).
const LIST_INDENT_SPACES: usize = 2;

pub struct MarkdownRenderer {
    cache: CommonMarkCache,
}

impl MarkdownRenderer {
    pub fn new() -> Self {
        Self {
            cache: CommonMarkCache::default(),
        }
    }

    /// Render `text` as markdown inside the current layout.
    pub fn show(&mut self, ui: &mut egui::Ui, text: &str) {
        // Normalize spacing for the markdown region only; the surrounding
        // transcript uses a wider item_spacing that would otherwise detach
        // bullets from their text and over-space nested lists.
        let saved = ui.spacing().clone();
        ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
        ui.spacing_mut().indent = 12.0;
        CommonMarkViewer::new()
            .indentation_spaces(LIST_INDENT_SPACES)
            .show(ui, &mut self.cache, text);
        *ui.spacing_mut() = saved;
    }
}

impl Default for MarkdownRenderer {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A nested-list sample (unordered + ordered + deep nesting) must render
    /// without panicking and produce paint output, and must not leak its
    /// tightened spacing back into the surrounding ui.
    #[test]
    fn nested_list_renders_and_restores_spacing() {
        let ctx = egui::Context::default();
        super::super::fonts::install(&ctx);
        let mut md = MarkdownRenderer::new();
        let sample = "- top level item\n  - nested child\n    - deeper child\n- second top\n\n1. first\n2. second\n   1. nested ordered\n";
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
                let before = ui.spacing().item_spacing;
                md.show(ui, sample);
                // Spacing is restored to the caller's value after rendering.
                assert_eq!(ui.spacing().item_spacing, before);
            });
        });
        assert!(!output.shapes.is_empty(), "nested list rendered nothing");
        output.drop_without_applying_deltas();
    }
}
