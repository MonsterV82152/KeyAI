//! Chat view: prompt box on top, streaming markdown transcript, tool traces,
//! per-answer Copy, and a status footer.

use eframe::egui::{self, RichText};

use super::state::{Role, ToolTrace};
use super::theme::Theme;
use super::KeyAiApp;

/// Stable id of the prompt box (focus requests, Ctrl+C selection check).
pub(crate) fn input_id() -> egui::Id {
    egui::Id::unique("keyai-prompt")
}

pub fn render(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    top_bar(ui, app);
    ui.add_space(8.0);
    input_row(ui, app);
    if let Some(error) = app.state.error.clone() {
        ui.add_space(6.0);
        error_banner(ui, app, &error);
    }
    ui.add_space(6.0);
    transcript(ui, app);
    ui.add_space(6.0);
    footer(ui, app, theme);
}

fn top_bar(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let bar = ui.horizontal(|ui| {
        ui.label(RichText::new("KeyAI").size(15.0).strong());
        let cluster = ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut rects = Vec::new();
            let r = ui.small_button("Settings");
            rects.push(r.rect);
            if r.clicked() {
                app.open_settings();
            }
            let r = ui.small_button("History");
            rects.push(r.rect);
            if r.clicked() {
                app.open_history();
            }
            let r = ui.small_button("New");
            rects.push(r.rect);
            if r.clicked() {
                app.new_session();
            }
            rects
        });
        cluster.inner
    });
    // Borderless popup: dragging the top bar moves the window. The drag layer
    // covers ONLY the empty/label region to the left of the button cluster, so
    // it never overlaps Settings/History/New. (egui lets the last-added
    // overlapping widget win interaction; a full-bar drag rect used to steal
    // hover + clicks from the buttons, causing flicker and missed presses.)
    if !app.config.app.native_decorations {
        let buttons = union_rects(&bar.inner);
        if let Some(rect) = drag_region(bar.response.rect, buttons) {
            let drag = ui.interact(
                rect,
                egui::Id::unique("keyai-titlebar"),
                egui::Sense::drag(),
            );
            if drag.dragged() {
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
            }
        }
    }
}

/// Smallest rect covering all button rects (their contiguous cluster).
fn union_rects(rects: &[egui::Rect]) -> Option<egui::Rect> {
    let mut iter = rects.iter();
    let first = *iter.next()?;
    Some(iter.fold(first, |acc, r| acc.union(*r)))
}

/// The window-drag region: the part of the title bar strictly to the left of
/// the button cluster. Pure so the drag-rect-vs-button-rect geometry is unit
/// testable. Returns `None` when no draggable area remains.
pub(crate) fn drag_region(bar: egui::Rect, buttons: Option<egui::Rect>) -> Option<egui::Rect> {
    let right = buttons
        .map(|b| b.left())
        .unwrap_or_else(|| bar.right())
        .min(bar.right());
    let rect = egui::Rect::from_min_max(bar.min, egui::pos2(right, bar.bottom()));
    (rect.width() > 0.0 && rect.height() > 0.0).then_some(rect)
}

fn input_row(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    if app.state.focus_input {
        ui.memory_mut(|m| m.request_focus(input_id()));
        app.state.focus_input = false;
    }
    let enabled = app.state.can_send() && app.worker_tx.is_some();
    ui.horizontal(|ui| {
        let edit = egui::TextEdit::multiline(&mut app.state.input)
            .id(input_id())
            .desired_rows(1)
            .desired_width(ui.available_width() - 64.0)
            .hint_text("Ask anything…")
            .margin(egui::Margin::symmetric(8, 6));
        let resp = ui.add_enabled(enabled, edit);
        // Enter sends; Shift+Enter inserts a newline (multiline default).
        let enter_send =
            resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter) && !i.modifiers.shift);
        if app.state.streaming {
            if ui.button("Stop").clicked() || enter_send {
                app.stop_stream();
            }
        } else {
            let send_enabled = enabled && !app.state.input.trim().is_empty();
            if ui
                .add_enabled(send_enabled, egui::Button::new("Send"))
                .clicked()
                || enter_send
            {
                app.send_prompt();
            }
        }
    });
}

fn error_banner(ui: &mut egui::Ui, app: &mut KeyAiApp, error: &str) {
    let theme = app.theme;
    theme.error_frame().show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(error).small().color(theme.danger()));
            if ui.small_button("Dismiss").clicked() {
                app.state.error = None;
            }
        });
    });
}

fn transcript(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    egui::ScrollArea::vertical()
        .id_salt("keyai-transcript")
        // Sticks while content grows; a manual scroll-up unsticks until the
        // user returns to the bottom (exactly the streaming auto-scroll rule).
        .stick_to_bottom(true)
        .max_height(ui.available_height().max(40.0))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            if app.state.transcript.is_empty() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| {
                    ui.label(RichText::new("Ask anything to get started.").color(theme.muted()));
                    ui.label(
                        RichText::new("Esc hides the popup · Ctrl+H opens history")
                            .small()
                            .color(theme.muted()),
                    );
                });
            }
            let last_idx = app.state.transcript.len().saturating_sub(1);
            for (idx, msg) in app.state.transcript.iter().enumerate() {
                match msg.role {
                    Role::User => {
                        theme.user_frame().show(ui, |ui| {
                            ui.label(RichText::new("You").small().strong().color(theme.muted()));
                            ui.label(&msg.text);
                        });
                    }
                    Role::System => {
                        if let Some(summary) = &msg.summary {
                            compaction_block(ui, &mut app.md, theme, &msg.text, summary, idx);
                        } else {
                            ui.label(RichText::new(&msg.text).small().color(theme.muted()));
                        }
                    }
                    Role::Assistant => {
                        if !msg.text.is_empty() {
                            app.md.show(ui, &msg.text);
                        }
                        for (t_idx, trace) in msg.tool_trace.iter().enumerate() {
                            trace_line(ui, theme, trace, (idx, t_idx));
                        }
                        if msg.streaming && idx == last_idx {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                // A retry note replaces "thinking…" while the
                                // next attempt is in flight.
                                let label =
                                    app.state.retry_status.as_deref().unwrap_or("thinking…");
                                ui.label(RichText::new(label).small().color(theme.muted()));
                            });
                        }
                        if !msg.streaming
                            && !msg.text.is_empty()
                            && ui.small_button("Copy").clicked()
                        {
                            ui.ctx().copy_text(msg.text.clone());
                        }
                    }
                }
            }
            if app.state.scroll_to_bottom {
                ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                app.state.scroll_to_bottom = false;
            }
        });
}

/// Compaction divider: the status note plus a collapsible briefing of the
/// folded-away conversation. Collapsed by default so long summaries never
/// dominate the transcript; `idx` keeps the collapsing state stable.
fn compaction_block(
    ui: &mut egui::Ui,
    md: &mut super::markdown::MarkdownRenderer,
    theme: Theme,
    note: &str,
    summary: &str,
    idx: usize,
) {
    ui.label(RichText::new(note).small().color(theme.muted()));
    egui::CollapsingHeader::new(
        RichText::new("— earlier conversation compacted (click to view summary) —")
            .small()
            .color(theme.muted()),
    )
    .id_salt(("keyai-compaction", idx))
    .default_open(false)
    .show(ui, |ui| {
        md.show(ui, summary);
    });
}

/// Expandable tool trace: collapsed it is the compact status line
/// "✓ web_search — 5 results"; expanded it shows the arguments the tool saw
/// and the result it returned, each in a small selectable monospace block.
/// `salt` (message index, trace index) keeps collapsing state stable across
/// frames and unique per trace.
fn trace_line(ui: &mut egui::Ui, theme: Theme, trace: &ToolTrace, salt: (usize, usize)) {
    let (glyph, color) = match trace.ok {
        None => ("…", theme.muted()),
        Some(true) => ("✓", theme.muted()),
        Some(false) => ("✗", theme.danger()),
    };
    let title = format!("{glyph} {} — {}", trace.name, trace.summary);
    egui::CollapsingHeader::new(RichText::new(title).small().monospace().color(color))
        .id_salt(("keyai-trace", salt.0, salt.1))
        .default_open(false)
        .show(ui, |ui| {
            trace_block(
                ui,
                theme,
                "Arguments",
                &trace.args,
                ("args", salt.0, salt.1),
            );
            ui.add_space(4.0);
            trace_block(
                ui,
                theme,
                "Result",
                &trace.result,
                ("result", salt.0, salt.1),
            );
        });
}

/// One labeled, selectable monospace block inside a trace, height-capped so
/// long tool output cannot blow up the transcript.
fn trace_block(
    ui: &mut egui::Ui,
    theme: Theme,
    label: &str,
    text: &str,
    salt: (&'static str, usize, usize),
) {
    ui.label(RichText::new(label).small().strong().color(theme.muted()));
    let body = if text.is_empty() { "(empty)" } else { text };
    egui::ScrollArea::vertical()
        .id_salt(salt)
        .max_height(200.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(body).monospace().small()).selectable(true));
        });
}

fn footer(ui: &mut egui::Ui, app: &KeyAiApp, theme: Theme) {
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!("{} · {}", app.provider_id, app.model))
                .small()
                .color(theme.muted()),
        );
        if app.state.streaming {
            ui.spinner();
            // The transcript shows the retry note on the streaming segment;
            // when there is none (a later round failed before any delta),
            // surface it here so it is never invisible.
            if let Some(note) = &app.state.retry_status {
                let transcript_shows = matches!(
                    app.state.transcript.last(),
                    Some(m) if m.role == Role::Assistant && m.streaming
                );
                if !transcript_shows {
                    ui.label(RichText::new(note).small().color(theme.muted()));
                }
            }
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new("Esc hide · Ctrl+N new · Ctrl+H history · Ctrl+Q quit")
                    .small()
                    .color(theme.muted()),
            );
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{pos2, Rect};

    fn bar() -> Rect {
        Rect::from_min_max(pos2(0.0, 0.0), pos2(300.0, 30.0))
    }

    #[test]
    fn drag_region_excludes_button_cluster() {
        let buttons = Rect::from_min_max(pos2(200.0, 0.0), pos2(300.0, 30.0));
        let drag = drag_region(bar(), Some(buttons)).unwrap();
        assert_eq!(drag, Rect::from_min_max(pos2(0.0, 0.0), pos2(200.0, 30.0)));
        // The drag layer must not overlap the buttons (no stolen clicks).
        // (Rect::intersects counts touching edges, so assert zero-area overlap.)
        assert!(drag.right() <= buttons.left());
        assert_eq!(drag.intersect(buttons).area(), 0.0);
    }

    #[test]
    fn drag_region_without_buttons_uses_whole_bar() {
        assert_eq!(drag_region(bar(), None), Some(bar()));
    }

    #[test]
    fn drag_region_clamps_buttons_inside_bar() {
        // A cluster extending past the bar still leaves the bar's left part.
        let buttons = Rect::from_min_max(pos2(250.0, 0.0), pos2(400.0, 30.0));
        let drag = drag_region(bar(), Some(buttons)).unwrap();
        assert_eq!(drag.right(), 250.0);
    }

    #[test]
    fn drag_region_degenerate_is_none() {
        // Buttons fill the whole bar: nothing left to drag.
        assert!(drag_region(bar(), Some(bar())).is_none());
        // Zero-height bar.
        let flat = Rect::from_min_max(pos2(0.0, 0.0), pos2(300.0, 0.0));
        assert!(drag_region(flat, None).is_none());
    }

    #[test]
    fn union_rects_covers_cluster() {
        let a = Rect::from_min_max(pos2(200.0, 0.0), pos2(240.0, 30.0));
        let b = Rect::from_min_max(pos2(250.0, 0.0), pos2(300.0, 30.0));
        assert_eq!(
            union_rects(&[a, b]),
            Some(Rect::from_min_max(pos2(200.0, 0.0), pos2(300.0, 30.0)))
        );
        assert_eq!(union_rects(&[]), None);
    }

    /// Collect all rendered text from a headless frame.
    fn frame_text(out: &egui::FullOutput) -> String {
        let mut text = String::new();
        for clipped in &out.shapes {
            if let egui::epaint::Shape::Text(t) = &clipped.shape {
                text.push_str(t.galley.text());
                text.push('\n');
            }
        }
        text
    }

    #[test]
    fn trace_line_is_compact_collapsed_and_shows_blocks_expanded() {
        let ctx = egui::Context::default();
        let theme = Theme::from_config("dark");
        let trace = ToolTrace {
            name: "web_search".into(),
            summary: "5 results".into(),
            ok: Some(true),
            args: "{\n  \"query\": \"rust\"\n}".into(),
            result: "[{\"title\":\"a\"}]".into(),
        };
        let render = |frame: u64, open: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                // Advance time so the expand animation can progress.
                time: Some(frame as f64 * 0.05),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                if open {
                    // Open the header exactly like a click would.
                    // CollapsingHeader derives its id inside a `ui.vertical`
                    // child scope; replicate that scope to seed the state.
                    ui.vertical(|child| {
                        let id = child.make_persistent_id(egui::IdSalt::new((
                            "keyai-trace",
                            0usize,
                            0usize,
                        )));
                        let mut state =
                            egui::collapsing_header::CollapsingState::load_with_default_open(
                                child.ctx(),
                                id,
                                false,
                            );
                        state.set_open(true);
                        state.store(child.ctx());
                    });
                }
                trace_line(ui, theme, &trace, (0, 0));
            })
        };

        // Default collapsed: the compact glyph/title line, no body blocks.
        let out = render(0, false);
        let collapsed = frame_text(&out);
        assert!(
            collapsed.contains("✓ web_search — 5 results"),
            "{collapsed}"
        );
        assert!(!collapsed.contains("Arguments"));
        assert!(!collapsed.contains("Result"));
        assert!(!collapsed.contains("query"));
        out.drop_without_applying_deltas();

        // Expanded: both labeled blocks render the stored args and result.
        // Run several frames so the expand animation reaches full height.
        let mut out = render(1, true);
        for frame in 2..12 {
            out.drop_without_applying_deltas();
            out = render(frame, true);
        }
        let expanded = frame_text(&out);
        assert!(expanded.contains("Arguments"), "{expanded}");
        assert!(expanded.contains("Result"), "{expanded}");
        assert!(expanded.contains("\"query\": \"rust\""));
        assert!(expanded.contains("[{\"title\":\"a\"}]"));
        out.drop_without_applying_deltas();
    }

    #[test]
    fn compaction_divider_collapsed_and_expanded() {
        let ctx = egui::Context::default();
        let theme = Theme::from_config("dark");
        let mut md = crate::app::markdown::MarkdownRenderer::new();
        let render = |frame: u64, open: bool, md: &mut crate::app::markdown::MarkdownRenderer| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                time: Some(frame as f64 * 0.05),
                ..Default::default()
            };
            ctx.run_ui(input, |ui| {
                if open {
                    ui.vertical(|child| {
                        let id = child
                            .make_persistent_id(egui::IdSalt::new(("keyai-compaction", 0usize)));
                        let mut state =
                            egui::collapsing_header::CollapsingState::load_with_default_open(
                                child.ctx(),
                                id,
                                false,
                            );
                        state.set_open(true);
                        state.store(child.ctx());
                    });
                }
                compaction_block(
                    ui,
                    md,
                    theme,
                    "Compacted conversation — summarized 8 earlier messages.",
                    "- key briefing point",
                    0,
                );
            })
        };
        let out = render(0, false, &mut md);
        let collapsed = frame_text(&out);
        assert!(
            collapsed.contains("summarized 8 earlier messages"),
            "{collapsed}"
        );
        assert!(
            collapsed.contains("earlier conversation compacted"),
            "{collapsed}"
        );
        assert!(!collapsed.contains("key briefing point"));
        out.drop_without_applying_deltas();

        let mut out = render(1, true, &mut md);
        for frame in 2..12 {
            out.drop_without_applying_deltas();
            out = render(frame, true, &mut md);
        }
        let expanded = frame_text(&out);
        assert!(expanded.contains("key briefing point"), "{expanded}");
        out.drop_without_applying_deltas();
    }

    #[test]
    fn trace_line_failed_and_running_glyphs() {
        let ctx = egui::Context::default();
        let theme = Theme::from_config("dark");
        let mut trace = ToolTrace {
            name: "read_file".into(),
            summary: "path not allowed".into(),
            ok: Some(false),
            args: "{}".into(),
            result: "{\"error\":\"path not allowed\"}".into(),
        };
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(600.0, 400.0),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            trace_line(ui, theme, &trace, (0, 0));
            trace.ok = None;
            trace.summary = "path: a.txt".into();
            trace_line(ui, theme, &trace, (0, 1));
        });
        let text = frame_text(&out);
        assert!(text.contains("✗ read_file — path not allowed"), "{text}");
        assert!(text.contains("… read_file — path: a.txt"), "{text}");
        out.drop_without_applying_deltas();
    }
}
