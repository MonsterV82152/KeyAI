//! History picker: recent sessions with relative dates, per-row delete,
//! clear-all with confirmation, and click-to-resume.

use chrono::TimeZone;
use eframe::egui::{self, Color32, Frame, Margin, RichText};

use super::{KeyAiApp, View};

pub fn render(ui: &mut egui::Ui, app: &mut KeyAiApp) {
    let theme = app.theme;
    ui.horizontal(|ui| {
        if ui.small_button("← Back").clicked() {
            app.state.view = View::Chat;
            app.state.focus_input = true;
        }
        ui.label(RichText::new("History").size(15.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let has_rows = !app.state.history.is_empty();
            if ui
                .add_enabled(has_rows, egui::Button::new("Clear all").small())
                .clicked()
            {
                app.state.confirm_clear_all = true;
            }
        });
    });
    ui.add_space(6.0);
    if app.config.app.session_retention_days == 0 {
        ui.label(
            RichText::new("History is empty: retention is 0 days (in-memory sessions only).")
                .small()
                .color(theme.muted()),
        );
        ui.add_space(6.0);
    }
    if app.state.confirm_clear_all {
        theme.error_frame().show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "Delete all {} session(s)?",
                        app.state.history.len()
                    ))
                    .small(),
                );
                if ui.small_button("Confirm").clicked() {
                    app.clear_all_confirmed();
                }
                if ui.small_button("Cancel").clicked() {
                    app.state.confirm_clear_all = false;
                }
            });
        });
        ui.add_space(6.0);
    }

    // Clone so row rendering can call app actions without borrow conflicts.
    let rows = app.state.history.clone();
    let now = crate::storage::now_ts();
    egui::ScrollArea::vertical()
        .id_salt("keyai-history")
        .show(ui, |ui| {
            if rows.is_empty() && app.state.history_loaded {
                ui.label(RichText::new("No sessions yet.").color(theme.muted()));
            }
            for row in rows {
                let current = app.state.session_id == Some(row.id);
                let fill = if current {
                    theme.visuals().faint_bg_color
                } else {
                    Color32::TRANSPARENT
                };
                Frame::new()
                    .fill(fill)
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let text = ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(row.title.as_deref().unwrap_or("(untitled)"))
                                        .strong(),
                                );
                                ui.label(
                                    RichText::new(format!(
                                        "{} · {}",
                                        relative_time(now, row.last_active_at),
                                        row.model
                                    ))
                                    .small()
                                    .color(theme.muted()),
                                );
                            });
                            // Clickable title/meta area only, so the Delete
                            // button keeps its own clicks.
                            let click = ui.interact(
                                text.response.rect,
                                egui::Id::unique(("keyai-session", row.id)),
                                egui::Sense::click(),
                            );
                            if click.hovered() {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if click.clicked() {
                                app.load_session(row.id);
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("Delete").clicked() {
                                        app.delete_session(row.id);
                                    }
                                },
                            );
                        });
                    });
                ui.add_space(4.0);
            }
        });
}

/// Human-friendly relative timestamp for session rows. Pure for testability.
pub fn relative_time(now: i64, then: i64) -> String {
    let diff = now.saturating_sub(then);
    if diff < 60 {
        "just now".to_string()
    } else if diff < 3600 {
        format!("{}m ago", diff / 60)
    } else if diff < 86_400 {
        format!("{}h ago", diff / 3600)
    } else if diff < 7 * 86_400 {
        format!("{}d ago", diff / 86_400)
    } else {
        chrono::Utc
            .timestamp_opt(then, 0)
            .single()
            .map(|dt| dt.format("%Y-%m-%d").to_string())
            .unwrap_or_else(|| "unknown".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_time_buckets() {
        let now = 1_700_000_000i64;
        assert_eq!(relative_time(now, now), "just now");
        assert_eq!(relative_time(now, now - 30), "just now");
        assert_eq!(relative_time(now, now - 300), "5m ago");
        assert_eq!(relative_time(now, now - 7_200), "2h ago");
        assert_eq!(relative_time(now, now - 3 * 86_400), "3d ago");
        assert_eq!(relative_time(now, now - 30 * 86_400), "2023-10-15");
    }

    #[test]
    fn relative_time_future_is_just_now() {
        assert_eq!(relative_time(100, 200), "just now");
    }
}
