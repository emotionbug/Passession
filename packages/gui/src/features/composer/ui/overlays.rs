//! Composer overlays drawn above the window in their own draw list: the slash/@ autocomplete
//! popover, tooltips, the desktop context-window hover card, and the modal surfaces (model
//! sheet, forge picker, image preview, fullscreen editor, compact context sheet).

use super::layout::{format_session_cost, format_token_count};
use super::look::Look;
use super::panel::{ComposerPanel, Item, OItem, Overlay};
use super::sheet::{Leading, ModelFacts, Page, RowAction};
use crate::common::overlay::{dropdown_frame, fit_in_viewport, take_dismissal};
use crate::common::paint::{Font, TextSpec, inset, rect};
use crate::common::{Route, UiContext, UiEffect};
use crate::features::composer::autocomplete::clean_label;
use crate::features::composer::controller::Outputs;
use crate::features::composer::controls_model::ControlsModel;
use crate::features::composer::i18n::{t, t_args};
use crate::features::composer::json::*;
use crate::features::composer::model_picks::ModelRef;
use crate::features::settings::SettingsPanelWidgetRefExt;
use crate::features::settings::usage_model;
use crate::theme::fade;
use makepad_widgets::*;
use serde_json::Value;

const SUGGEST_MAX: f64 = 220.0;
const MODEL_PICKER_WIDTH: f64 = 480.0;

/// Lucide `star` as one filled path (the icon font only has outlines), for pinned favorites.
const STAR_FILLED: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24"><path fill="black" d="M11.525 2.295a.53.53 0 0 1 .95 0l2.31 4.679a2.123 2.123 0 0 0 1.595 1.16l5.166.756a.53.53 0 0 1 .294.904l-3.736 3.638a2.123 2.123 0 0 0-.611 1.878l.882 5.14a.53.53 0 0 1-.771.56l-4.618-2.428a2.122 2.122 0 0 0-1.973 0L6.396 21.01a.53.53 0 0 1-.77-.56l.881-5.139a2.122 2.122 0 0 0-.611-1.879L2.16 9.795a.53.53 0 0 1 .294-.906l5.165-.755a2.122 2.122 0 0 0 1.597-1.16z"/></svg>"#;

/// The filled SVG of an active trailing glyph, `None` when the outline glyph is drawn.
fn filled_glyph(icon: &str) -> Option<&'static str> {
    (icon == "star").then_some(STAR_FILLED)
}

fn overlay_viewport(size: DVec2) -> Rect {
    let insets = crate::shell::platform::safe_insets();
    rect(
        insets.left,
        insets.top,
        (size.x - insets.left - insets.right).max(0.0),
        (size.y - insets.top - insets.bottom_occlusion()).max(0.0),
    )
}

fn model_picker_frame(bounds: Rect, anchor: Option<Rect>, width: f64, content_h: f64) -> Rect {
    let preferred_h = bounds.size.y * 0.8;
    if let Some(anchor) = anchor {
        return dropdown_frame(anchor, width, content_h.min(preferred_h), bounds).0;
    }
    let h = preferred_h.max(content_h.min(bounds.size.y * 0.9));
    rect(bounds.pos.x, bounds.pos.y + bounds.size.y - h, width, h)
}

/// Context window details presentation (`ContextWindowDetails` showTitle/gap/refreshable).
#[derive(Clone, Copy)]
struct Details {
    show_title: bool,
    gap: f64,
    refreshable: bool,
}

impl Details {
    /// Desktop hover card: titled, 12px gaps.
    const CARD: Details = Details {
        show_title: true,
        gap: 12.0,
        refreshable: true,
    };
    /// Compact sheet: the sheet title replaces the details title, 16px gaps.
    const SHEET: Details = Details {
        show_title: false,
        gap: 16.0,
        refreshable: true,
    };
}

/// A sheet header: title and optional back arrow.
struct Header<'a> {
    title: &'a str,
    back: bool,
}

impl<'a> Header<'a> {
    fn plain(title: &'a str) -> Self {
        Self { title, back: false }
    }
}

impl ComposerPanel {
    pub(super) fn suggestions_rect(&self) -> Option<Rect> {
        self.st.overlay_rect
    }

    fn suggestions_visible(&self) -> bool {
        let ctl = self.ctl_ref();
        ctl.autocomplete.visible()
            && !matches!(self.st.overlay(), Overlay::Fullscreen)
            && !ctl.is_subagent()
            && !ctl.is_sheet()
    }

    pub(super) fn draw_overlays(
        &mut self,
        cx: &mut Cx2d,
        ui: &mut UiContext,
        look: &Look,
        model_anchor: Option<Rect>,
    ) {
        self.st.ohits.clear();
        self.st.overlay_rect = None;
        self.st.sheet_viewport = Rect::default();
        self.overlay_list.begin_overlay_reuse(cx);
        let size = cx.current_pass_size();
        cx.begin_sized_turtle(size, Layout::flow_down());
        let size = dvec2(
            size.x,
            (size.y - crate::shell::platform::safe_insets().bottom_occlusion()).max(0.0),
        );
        match self.st.overlay() {
            Overlay::None => {
                if self.suggestions_visible() {
                    self.draw_suggestions(cx, look);
                } else {
                    self.st.suggest_revealed = None;
                }
                // One popover at a time owns the overlay hit area.
                if self.st.meter_hover
                    && !look.compact
                    && self.st.meter_rect.size.x > 0.0
                    && self.st.overlay_rect.is_none()
                {
                    self.draw_context_card(cx, look);
                }
                if let Some((text, anchor)) = self.st.tooltip.clone() {
                    self.layer(cx);
                    self.draw_tooltip(cx, look, &text, anchor);
                }
            }
            Overlay::Sheet(_) => {
                self.st.suggest_revealed = None;
                self.draw_sheet(cx, ui, look, model_anchor)
            }
            Overlay::Forge => self.draw_forge(cx, look, size),
            Overlay::Preview(_) => self.draw_preview(cx, look, overlay_viewport(look.window)),
            Overlay::Fullscreen => self.draw_fullscreen(cx, ui, look, size),
            Overlay::Context => self.draw_context_sheet(cx, look, size),
        }
        cx.end_pass_sized_turtle();
        self.overlay_list.end(cx);
    }

    fn card(&mut self, cx: &mut Cx2d, look: &Look, r: Rect, fill: Vec4) {
        let shadow = rect(r.pos.x, r.pos.y + 4.0, r.size.x, r.size.y);
        self.painter.fill(cx, shadow, look.shadow(), 8.0);
        self.painter
            .outline(cx, r, fill, look.p.border_accent, 1.0, 8.0);
    }

    /// Closes a non-modal popover drawn over `r`: its hit area, declared a floating surface so
    /// nothing it covers takes the pointer there (`overlay::float`).
    fn popover_hit(&mut self, cx: &mut Cx2d, r: Rect) {
        self.overlay_bg.draw_abs(cx, r);
        crate::common::overlay::float(self.overlay_bg.area());
        self.st.overlay_rect = Some(r);
    }

    /// components/ui/autocomplete-popover.tsx: 12px above the input card, as wide as it,
    /// ≤220 tall, best match nearest the input; a detail card above for a described command.
    fn draw_suggestions(&mut self, cx: &mut Cx2d, look: &Look) {
        let p = look.p;
        let wrapper = self.st.wrapper;
        let room = wrapper.pos.y - 24.0;
        if room <= 0.0 || wrapper.size.x <= 0.0 {
            return;
        }
        let body = TextSpec::new(Font::Regular, look.body(), p.foreground);
        let muted = TextSpec::new(Font::Regular, look.body(), p.muted);
        let small = TextSpec::new(Font::Regular, look.small(), p.muted);
        let ctl = self.ctl_ref();
        let options = ctl.autocomplete.options.clone();
        let selected = ctl.autocomplete.selected_index;
        let message = if ctl.autocomplete.is_loading() {
            Some(t(ctl.autocomplete.loading_key()))
        } else if let Some(error) = ctl.autocomplete.error_message() {
            Some(format!("Error: {error}"))
        } else if ctl.autocomplete.options.is_empty() {
            Some(t(ctl.autocomplete.empty_key()))
        } else {
            None
        };
        let max_h = SUGGEST_MAX.min(room);
        if let Some(message) = message {
            self.st.suggest_scroll_max = 0.0;
            self.st.suggest_scroll = 0.0;
            self.st.suggest_revealed = None;
            let h = (self
                .painter
                .paragraph_height(cx, wrapper.size.x - 24.0, muted, &message)
                + 24.0)
                .min(max_h);
            let r = rect(wrapper.pos.x, wrapper.pos.y - 12.0 - h, wrapper.size.x, h);
            self.card(cx, look, r, p.surface1);
            self.painter.paragraph(
                cx,
                dvec2(r.pos.x + 12.0, r.pos.y + 12.0),
                r.size.x - 24.0,
                muted,
                &message,
            );
            self.popover_hit(cx, r);
            return;
        }
        let describe = |option: &crate::features::composer::autocomplete::AutocompleteOption| {
            let raw = option.description.clone().unwrap_or_default();
            clean_label(&if option.client_command { t(&raw) } else { raw })
        };
        let line = self.painter.line_height(cx, body);
        let row_h = (line + 16.0).max(36.0);
        let list_h = (options.len() as f64 * row_h + 8.0).min(max_h);
        let list = rect(
            wrapper.pos.x,
            wrapper.pos.y - 12.0 - list_h,
            wrapper.size.x,
            list_h,
        );
        // Pinned to the bottom; the selection is revealed when it moves or the list is rebuilt,
        // and a manual scroll otherwise stays.
        let content = options.len() as f64 * row_h + 8.0;
        let max_scroll = (content - list_h).max(0.0);
        self.st.suggest_scroll_max = max_scroll;
        let mut scroll = (max_scroll - self.st.suggest_scroll).clamp(0.0, max_scroll);
        let reveal = self
            .st
            .suggest_revealed
            .as_ref()
            .is_none_or(|(index, shown)| {
                *index != selected || !std::rc::Rc::ptr_eq(shown, &options)
            });
        if reveal {
            if let Some(index) = selected {
                let top = 4.0 + index as f64 * row_h;
                if top < scroll {
                    scroll = (top - 4.0).max(0.0);
                } else if top + row_h > scroll + list_h {
                    scroll = (top + row_h + 4.0 - list_h).min(max_scroll);
                }
            }
            self.st.suggest_revealed = Some((selected, options.clone()));
        }
        self.st.suggest_scroll = max_scroll - scroll;
        let mut whole = list;
        // Detail card for a selected command with a description.
        if let Some(active) = selected.and_then(|i| options.get(i)) {
            let description = describe(active);
            if active.kind == "command" && !description.is_empty() {
                let w = list.size.x - 24.0;
                let mut h =
                    24.0 + line + 4.0 + self.painter.paragraph_height(cx, w, small, &description);
                if let Some(detail) = &active.detail {
                    h += 4.0
                        + self
                            .painter
                            .paragraph_height(cx, w, small, &clean_label(detail));
                }
                let card = rect(list.pos.x, list.pos.y - 4.0 - h, list.size.x, h);
                if card.pos.y > 0.0 {
                    self.card(cx, look, card, p.surface1);
                    let mut y = card.pos.y + 12.0;
                    self.painter.text(
                        cx,
                        dvec2(card.pos.x + 12.0, y),
                        body,
                        &clean_label(&active.label),
                    );
                    y += line + 4.0;
                    y += self
                        .painter
                        .paragraph(cx, dvec2(card.pos.x + 12.0, y), w, small, &description)
                        .y;
                    if let Some(detail) = &active.detail {
                        self.painter.paragraph(
                            cx,
                            dvec2(card.pos.x + 12.0, y + 4.0),
                            w,
                            small,
                            &clean_label(detail),
                        );
                    }
                    whole = rect(
                        card.pos.x,
                        card.pos.y,
                        card.size.x,
                        list.pos.y + list.size.y - card.pos.y,
                    );
                }
            }
        }
        self.card(cx, look, list, p.surface1);
        cx.begin_turtle(
            Walk::abs_rect(list),
            Layout::flow_down().with_clip(true, true),
        );
        for (index, option) in options.iter().enumerate() {
            let y = list.pos.y + 4.0 + index as f64 * row_h - scroll;
            let row = rect(list.pos.x, y, list.size.x, row_h);
            if row.pos.y + row_h < list.pos.y || row.pos.y > list.pos.y + list.size.y {
                continue;
            }
            let item = Item::Suggest(index);
            if Some(index) == selected || self.st.hover.as_ref() == Some(&item) {
                self.painter.fill(cx, row, p.surface2, 0.0);
            }
            let label = clean_label(&option.label);
            let description = describe(option);
            let mut x = row.pos.x + 12.0;
            if option.kind == "file" || option.kind == "directory" {
                let icon = if option.kind == "directory" {
                    "folder"
                } else {
                    "file"
                };
                self.painter
                    .icon(cx, rect(x, row.pos.y, 18.0, row_h), icon, 14.0, p.muted);
                x += 22.0;
            }
            let right = row.pos.x + row.size.x - 12.0;
            let drawn =
                self.painter
                    .text_in(cx, rect(x, row.pos.y, right - x, row_h), body, &label, 0.0);
            let mut dx = drawn.pos.x + drawn.size.x + 8.0;
            if let Some(detail) = &option.detail {
                let d = self.painter.text_in(
                    cx,
                    rect(dx, row.pos.y, (right - dx).max(0.0), row_h),
                    small,
                    detail,
                    0.0,
                );
                dx = d.pos.x + d.size.x + 8.0;
            }
            if !description.is_empty() && dx < right {
                self.painter.text_in(
                    cx,
                    rect(dx, row.pos.y, right - dx, row_h),
                    small,
                    &description,
                    0.0,
                );
            }
            let visible = crate::common::paint::intersect(row, list);
            self.st.hits.push(visible, item);
        }
        cx.end_turtle();
        self.popover_hit(cx, whole);
    }

    fn draw_tooltip(&mut self, cx: &mut Cx2d, look: &Look, text: &str, anchor: Rect) {
        let spec = TextSpec::new(Font::Regular, look.small(), look.p.foreground);
        let size = self.painter.measure(cx, spec, text);
        let w = size.x + 16.0;
        let h = size.y + 8.0;
        let x = (anchor.pos.x + anchor.size.x * 0.5 - w * 0.5)
            .clamp(4.0, (self.st.window.x - w - 4.0).max(4.0));
        let mut y = anchor.pos.y - h - 6.0;
        if y < 4.0 {
            y = anchor.pos.y + anchor.size.y + 6.0;
        }
        let r = fit_in_viewport(
            rect(x, y, w, h),
            overlay_viewport(cx.current_pass_size()),
            4.0,
        );
        self.painter
            .outline(cx, r, look.p.surface2, look.p.border, 1.0, 6.0);
        self.painter.text_in(cx, r, spec, text, 0.5);
    }

    /// context-window-details.tsx (+ AgentUsageSection); measures when `draw` is false.
    fn context_details(
        &mut self,
        cx: &mut Cx2d,
        look: &Look,
        area: Rect,
        details: Details,
        draw: bool,
    ) -> f64 {
        let (pos, width) = (area.pos, area.size.x);
        let Details {
            show_title,
            gap,
            refreshable,
        } = details;
        let p = look.p;
        let base = TextSpec::new(Font::Regular, look.body(), p.foreground);
        let detail = TextSpec::new(Font::Regular, look.small(), p.muted);
        let usage = get(&self.ctl_ref().agent.agent, "lastUsage").clone();
        let mut lines: Vec<(TextSpec, String)> = Vec::new();
        if show_title {
            lines.push((base, t("contextWindow.title")));
        }
        let used = get(&usage, "contextWindowUsedTokens").as_f64();
        let max = get(&usage, "contextWindowMaxTokens").as_f64();
        match (used, max) {
            (Some(used), Some(max)) if max > 0.0 && used >= 0.0 => {
                let percentage = format!("{}", (used / max * 100.0).round());
                lines.push((
                    base,
                    t_args("contextWindow.used", &[("percentage", percentage.as_str())]),
                ));
                let (u, m) = (format_token_count(used), format_token_count(max));
                lines.push((
                    detail,
                    t_args(
                        "contextWindow.tokens",
                        &[("used", u.as_str()), ("max", m.as_str())],
                    ),
                ));
            }
            _ => lines.push((detail, t("contextWindow.noData"))),
        }
        if let Some(cost) = format_session_cost(get(&usage, "totalCostUsd")) {
            lines.push((
                detail,
                t_args("contextWindow.sessionCost", &[("cost", cost.as_str())]),
            ));
        }
        let mut y = pos.y;
        for (index, (spec, text)) in lines.iter().enumerate() {
            if index > 0 {
                y += 6.0;
            }
            y += if draw {
                self.painter
                    .paragraph(cx, dvec2(pos.x, y), width, *spec, text)
                    .y
            } else {
                self.painter.paragraph_height(cx, width, *spec, text)
            };
        }
        // Agent usage reports of the account the agent runs under.
        if !(self.ctl_ref().connected() && self.ctl_ref().supports("usageSources")) {
            return y - pos.y;
        }
        let ctl = self.st.ctl.as_ref().expect("composer controller");
        let reports = &ctl.usage_reports;
        let error = &ctl.usage_error;
        let settled = ctl.usage_settled;
        let refreshing = &ctl.usage_refreshing;
        let failed = &ctl.usage_refresh_failed;
        let account_feature = list_ref(&ctl.agent.agent["features"])
            .iter()
            .find(|feature| feature["id"] == "oauth_account" && feature["type"] == "select");
        let idle = !ctl.running();
        let message = if let Some(error) = error {
            Some(t_args(
                "providerUsage.agentError",
                &[("reason", error.as_str())],
            ))
        } else if !settled && reports.is_empty() {
            Some(t("providerUsage.loading"))
        } else {
            None
        };
        if message.is_none() && reports.is_empty() {
            return y - pos.y;
        }
        y += gap;
        if draw {
            self.painter.hline(cx, pos.x, y, width, p.border_accent);
        }
        y += 1.0 + gap;
        if let Some(message) = message {
            y += if draw {
                self.painter
                    .paragraph(cx, dvec2(pos.x, y), width, detail, &message)
                    .y
            } else {
                self.painter.paragraph_height(cx, width, detail, &message)
            };
            if reports.is_empty() {
                return y - pos.y;
            }
            y += gap;
        }
        let now = chrono::Utc::now().timestamp_millis();
        if draw && settled && refreshing.is_empty() {
            let next = reports
                .iter()
                .filter_map(|entry| usage_model::next_reset(entry, now, self.st.last_usage_reset))
                .min();
            if next != self.st.usage_reset {
                cx.stop_timer(self.st.usage_timer);
                if let Some(reset) = next {
                    self.st.usage_timer =
                        cx.start_timeout((reset - now).max(0) as f64 / 1000.0 + 10.0);
                }
                self.st.usage_reset = next;
            }
        }
        let pinned = account_feature
            .and_then(|feature| feature["value"].as_str())
            .filter(|value| *value != "automatic");
        if pinned.is_some() && idle {
            let h = self.painter.line_height(cx, detail) + 8.0;
            if draw {
                let b = rect(pos.x, y, width, h);
                self.painter.text_in(
                    cx,
                    b,
                    TextSpec::new(Font::Medium, look.small(), p.accent),
                    &t("usageAnalytics.release"),
                    0.0,
                );
                self.st
                    .ohits
                    .push(b, OItem::UsageAccount("automatic".into()));
            }
            y += h + 4.0;
        }
        for (index, entry) in reports.iter().enumerate() {
            if index > 0 {
                y += gap;
            }
            let report = get(entry, "report");
            let last = get(entry, "lastSuccessful");
            let retained =
                s(get(report, "status")) != "available" && non_empty_obj(get(last, "report"));
            let shown = if retained {
                get(last, "report")
            } else {
                report
            };
            let targets = list_ref(&entry["analytics"]["switchTargets"]);
            let selected = pinned.is_some_and(|id| targets.iter().any(|target| target == id));
            let active = entry["analytics"]["active"] == true;
            let (source, label) = usage_model::report_labels(entry);
            let name = if label.is_empty() {
                source.into_owned()
            } else if label.starts_with(source.as_ref()) {
                label.to_owned()
            } else {
                format!("{source} · {label}")
            };
            let title = if active || selected {
                let key = if active {
                    "usageAnalytics.active"
                } else {
                    "usageAnalytics.pinned"
                };
                format!("{name} · {}", t(key))
            } else {
                name
            };
            let stale = usage_model::stale_snapshot(entry, now);
            let plan = s_or(get(shown, "planLabel"), s(get(report, "planLabel"))).to_owned();
            let medium = TextSpec::new(
                Font::Medium,
                look.body(),
                if active || selected {
                    p.accent
                } else {
                    p.foreground
                },
            );
            let line = self.painter.line_height(cx, medium);
            let title_width = if refreshable {
                (width - 70.0).max(40.0)
            } else {
                width
            };
            let title_height = if draw {
                self.painter
                    .paragraph(cx, dvec2(pos.x, y), title_width, medium, &title)
                    .y
            } else {
                self.painter
                    .paragraph_height(cx, title_width, medium, &title)
            };
            if draw && refreshable {
                let busy = !refreshing.is_empty() || !settled;
                let label = if busy {
                    t("providerUsage.refreshing")
                } else {
                    t("providerUsage.refresh")
                };
                let b = rect(pos.x + width - 64.0, y - 4.0, 64.0, line + 8.0);
                self.painter.text_in(
                    cx,
                    b,
                    TextSpec::new(
                        Font::Regular,
                        look.small(),
                        if busy { p.muted } else { p.foreground },
                    ),
                    &label,
                    1.0,
                );
                if !busy {
                    self.st.ohits.push(b, OItem::UsageRefresh(index));
                }
            }
            y += title_height.max(line);
            if !plan.is_empty() {
                let h = self.painter.line_height(cx, detail);
                if draw {
                    self.painter
                        .text_in(cx, rect(pos.x, y, width, h), detail, &plan, 0.0);
                }
                y += h;
            }
            if let Some(feature) = account_feature.filter(|_| {
                !targets.is_empty() && idle && settled && refreshing.is_empty() && error.is_none()
            }) {
                for option in list_ref(&feature["options"]).iter().filter(|option| {
                    targets.contains(&option["id"]) && option["id"] != feature["value"]
                }) {
                    let h = self.painter.line_height(cx, detail) + 12.0;
                    if draw {
                        let b = rect(pos.x, y, width, h);
                        let action = if targets.len() == 1 {
                            t("usageAnalytics.switch")
                        } else {
                            format!("{} · {}", t("usageAnalytics.switch"), s(&option["label"]))
                        };
                        self.painter.text_in(
                            cx,
                            b,
                            TextSpec::new(Font::Medium, look.small(), p.accent),
                            &action,
                            0.0,
                        );
                        self.st
                            .ohits
                            .push(b, OItem::UsageAccount(owned(&option["id"])));
                    }
                    y += h;
                }
            }
            let remaining_mode = look.usage_remaining;
            for window in usage_model::ordered_windows(entry, shown) {
                let wid = s(get(window, "id"));
                let label = usage_model::usage_label(wid, s_or(get(window, "label"), wid));
                let used = usage_model::display_percent(window, false);
                let shown_pct = usage_model::display_percent(window, remaining_mode);
                let h = self.painter.line_height(cx, detail);
                y += 4.0;
                if draw {
                    self.painter
                        .text_in(cx, rect(pos.x, y, width - 48.0, h), detail, &label, 0.0);
                    if let Some(pct) = shown_pct {
                        self.painter.text_in(
                            cx,
                            rect(pos.x + width - 48.0, y, 48.0, h),
                            detail,
                            &format!("{}%", pct.round()),
                            1.0,
                        );
                    }
                }
                y += h + 2.0;
                if draw {
                    self.painter
                        .fill(cx, rect(pos.x, y, width, 4.0), p.surface3, 2.0);
                    if let Some(pct) = used {
                        let fraction = (pct / 100.0).clamp(0.0, 1.0);
                        let color = if stale {
                            p.muted
                        } else if pct >= 100.0 {
                            p.destructive
                        } else if pct >= 80.0 {
                            look.amber500()
                        } else {
                            p.accent
                        };
                        self.painter
                            .fill(cx, rect(pos.x, y, width * fraction, 4.0), color, 2.0);
                    }
                }
                y += 4.0;
                let mut summary = Vec::new();
                if let Some(notice) = usage_model::window_notice(entry, window, stale) {
                    summary.push(notice);
                }
                if let Some(reset) = usage_model::reset_label(entry, window, stale) {
                    summary.push(reset);
                }
                if !stale {
                    let points = usage_model::measured_points(entry, window);
                    if let Some(projection) = usage_model::estimate(entry, window, &points, now) {
                        summary.push(projection);
                    }
                }
                if !summary.is_empty() {
                    let summary = summary.join(" · ");
                    y += if draw {
                        self.painter
                            .paragraph(cx, dvec2(pos.x, y), width, detail, &summary)
                            .y
                    } else {
                        self.painter.paragraph_height(cx, width, detail, &summary)
                    };
                }
            }
            let mut messages = Vec::new();
            if let Some(problem) = usage_model::problem_summary(entry) {
                messages.push(problem);
            }
            if stale {
                messages.push(t("usageAnalytics.stale"));
            }
            if failed.contains(get(entry, "id")) {
                messages.push(t("providerUsage.refreshFailed"));
            }
            for message in messages {
                y += 4.0;
                y += if draw {
                    self.painter
                        .paragraph(
                            cx,
                            dvec2(pos.x, y),
                            width,
                            TextSpec::new(Font::Regular, look.small(), p.danger),
                            &message,
                        )
                        .y
                } else {
                    self.painter.paragraph_height(cx, width, detail, &message)
                };
            }
        }
        y - pos.y
    }

    pub(super) fn preview_usage_account(&mut self, cx: &mut Cx, ui: &mut UiContext, value: String) {
        let ctl = self.ctl_ref();
        let Some(feature) = ctl
            .features()
            .into_iter()
            .find(|feature| feature["id"] == "oauth_account" && feature["type"] == "select")
        else {
            ui.toast(t("usageAnalytics.changed"), true);
            return;
        };
        let options = list_ref(&feature["options"]);
        let Some(option) = options.iter().find(|option| option["id"] == value) else {
            ui.toast(t("usageAnalytics.changed"), true);
            return;
        };
        let agent_id = ctl.target.id.clone();
        let agent_label = s_or(&ctl.agent.agent["title"], &agent_id).to_owned();
        let current = if feature["value"] == "automatic" {
            t("usageAnalytics.automatic")
        } else {
            options
                .iter()
                .find(|option| option["id"] == feature["value"])
                .map(|option| owned(&option["label"]))
                .unwrap_or_default()
        };
        let label = if value == "automatic" {
            t("usageAnalytics.automatic")
        } else {
            owned(&option["label"])
        };
        let key = if value == "automatic" {
            "usageAnalytics.releasePreview"
        } else {
            "usageAnalytics.switchPreview"
        };
        let prompt = t_args(
            key,
            &[
                ("session", &agent_label),
                ("from", &current),
                ("target", &label),
            ],
        );
        self.close_overlay(cx, ui);
        self.st.meter_hover = false;
        self.st.card_hover = false;
        let id = crate::common::overlay::confirm(
            ui,
            &t("usageAnalytics.switchTitle"),
            &prompt,
            &t("usageAnalytics.apply"),
            false,
        );
        self.st.usage_confirm = Some((id, agent_id, value, feature));
    }

    /// Desktop hover card above the meter (300 wide when the host reports usage).
    fn draw_context_card(&mut self, cx: &mut Cx2d, look: &Look) {
        let shows_usage = self.ctl_ref().supports("usageSources");
        let width = if shows_usage {
            300.0f64.min(self.st.window.x - 24.0)
        } else {
            220.0
        };
        let pad = if shows_usage { 12.0 } else { 8.0 };
        let inner = width - pad * 2.0;
        let h = self.context_details(cx, look, rect(0.0, 0.0, inner, 0.0), Details::CARD, false)
            + pad * 2.0;
        let anchor = self.st.meter_rect;
        let x = (anchor.pos.x + anchor.size.x - width)
            .clamp(8.0, (self.st.window.x - width - 8.0).max(8.0));
        let r = fit_in_viewport(
            rect(x, anchor.pos.y - 8.0 - h, width, h),
            overlay_viewport(cx.current_pass_size()),
            8.0,
        );
        self.card(cx, look, r, look.p.surface1);
        let body = rect(
            r.pos.x + pad,
            r.pos.y + pad,
            (r.size.x - pad * 2.0).max(0.0),
            (r.size.y - pad * 2.0).max(0.0),
        );
        self.draw_context_body(cx, look, body, Details::CARD, h - pad * 2.0);
        self.popover_hit(cx, r);
    }

    fn scrim(&mut self, cx: &mut Cx2d, look: &Look, size: DVec2) {
        let full = rect(0.0, 0.0, size.x, size.y);
        self.painter.fill(cx, full, look.p.scrim, 0.0);
        self.capture_backdrop(cx, full);
    }

    fn capture_backdrop(&mut self, cx: &mut Cx2d, full: Rect) {
        self.overlay_bg.draw_abs(cx, full);
        self.st.ohits.push(full, OItem::Scrim);
    }

    fn sheet_header_height(&mut self, cx: &mut Cx2d, look: &Look) -> f64 {
        let spec = TextSpec::new(Font::Medium, look.t.ui_size(16.0), look.p.foreground);
        20.0 + self.painter.line_height(cx, spec).max(28.0)
    }

    fn sheet_header(&mut self, cx: &mut Cx2d, look: &Look, r: Rect, header: Header) {
        let Header { title, back } = header;
        let p = look.p;
        let mut x = r.pos.x + 12.0;
        let y = r.pos.y + 10.0;
        if back {
            let b = rect(x, y, 28.0, 28.0);
            self.painter.icon(cx, b, "chevron-left", 18.0, p.foreground);
            self.st.ohits.push(b, OItem::Back);
            x += 32.0;
        }
        let close = rect(r.pos.x + r.size.x - 40.0, y, 28.0, 28.0);
        self.painter.icon(cx, close, "x", 16.0, p.muted);
        self.st.ohits.push(close, OItem::Close);
        let end = close.pos.x - 4.0;
        let spec = TextSpec::new(Font::Medium, look.t.ui_size(16.0), p.foreground);
        let height = self.sheet_header_height(cx, look) - 20.0;
        self.painter
            .text_in(cx, rect(x, y, (end - x).max(0.0), height), spec, title, 0.0);
    }

    fn search_row(&mut self, cx: &mut Cx2d, look: &Look, r: Rect, placeholder: &str) {
        let p = look.p;
        self.painter.fill(cx, r, p.surface1, 0.0);
        // The whole row (icon and padding included) focuses the editor, which is one text line tall.
        self.st.ohits.push(r, OItem::Search);
        self.painter
            .hline(cx, r.pos.x, r.pos.y + r.size.y - 1.0, r.size.x, p.border);
        self.painter.icon(
            cx,
            rect(r.pos.x + 12.0, r.pos.y, 16.0, r.size.y),
            "search",
            16.0,
            p.muted,
        );
        if self.search.empty_text() != placeholder {
            self.search.set_empty_text(cx, placeholder.to_owned());
        }
        let line = self
            .painter
            .line_height(cx, TextSpec::new(Font::Regular, look.body(), p.foreground));
        let input = rect(
            r.pos.x + 36.0,
            r.pos.y + (r.size.y - line) * 0.5,
            r.size.x - 48.0,
            line,
        );
        let walk = Walk {
            abs_pos: Some(input.pos),
            margin: Margin::default(),
            width: Size::Fixed(input.size.x),
            height: Size::Fit,
        };
        let _ = self.search.draw_walk(cx, &mut Scope::empty(), walk);
        // A newly opened sheet has no valid input area until this first draw.
        if std::mem::take(&mut self.st.search_focus_pending) {
            self.search.set_key_focus(cx);
        }
    }

    fn draw_sheet(&mut self, cx: &mut Cx2d, ui: &mut UiContext, look: &Look, anchor: Option<Rect>) {
        let Some(Overlay::Sheet(mut state)) = self.st.overlay.take() else {
            return;
        };
        let profiles_supported = self.profiles_supported(ui);
        let picks = if matches!(state.page(), Page::Root | Page::Models) {
            self.ctl_ref().model_picks(ui)
        } else {
            Default::default()
        };
        let view = state.build(
            self.ctl_ref(),
            &self.st.search_text,
            profiles_supported,
            picks,
        );
        let rows = std::mem::take(&mut state.rows);
        self.st.overlay = Some(Overlay::Sheet(state));
        let error = self.sheet_feature_error();
        self.paint_sheet(cx, look, &view, &rows, error, anchor);
        // The click handler reads the rows this frame painted.
        if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
            state.rows = rows;
        }
    }

    /// A wide dropdown with a transparent dismiss backdrop, or the compact bottom sheet.
    fn paint_sheet(
        &mut self,
        cx: &mut Cx2d,
        look: &Look,
        view: &super::sheet::SheetView,
        rows: &[super::sheet::Row],
        error: Option<String>,
        anchor: Option<Rect>,
    ) {
        let p = look.p;
        let size = cx.current_pass_size();
        if anchor.is_some() {
            self.capture_backdrop(cx, rect(0.0, 0.0, size.x, size.y));
        } else {
            self.scrim(cx, look, size);
        }
        let body = TextSpec::new(Font::Regular, look.body(), p.foreground);
        let small = TextSpec::new(Font::Regular, look.small(), p.muted);
        let body_h = self.painter.line_height(cx, body);
        let small_h = self.painter.line_height(cx, small);
        let row_base = (if look.compact { 44.0_f64 } else { 36.0 }).max(body_h + 12.0);
        // The trigger names the dropdown's root; child pages keep their Back control and title.
        let header_h = if anchor.is_none() || view.back {
            self.sheet_header_height(cx, look)
        } else {
            0.0
        };
        let search_h = if view.searchable {
            44.0_f64.max(body_h + 16.0)
        } else {
            0.0
        };
        let empty_h = if view.empty.is_some() || view.loading {
            64.0_f64.max(44.0 + body_h)
        } else {
            0.0
        };
        let viewport = overlay_viewport(size);
        let (bounds, sheet_width) = if anchor.is_some() {
            let bounds = inset(
                viewport,
                8.0_f64.min(viewport.size.x * 0.5),
                8.0_f64.min(viewport.size.y * 0.5),
            );
            (bounds, MODEL_PICKER_WIDTH.min(bounds.size.x))
        } else {
            (viewport, viewport.size.x)
        };
        // Feature explanations can include cost or scope warnings. They get the
        // full width below the setting, not the space left beside its value.
        let inset = if look.compact { 16.0 } else { 12.0 };
        let feature_help = |row: &super::sheet::Row| {
            !row.description.is_empty()
                && (matches!(row.action, Some(RowAction::OpenFeature(_)))
                    || (row.action.is_none() && row.leading == Leading::Icon("bot")))
        };
        let help_width = (sheet_width - 2.0 * inset - 24.0).max(1.0);
        let feature_head = (body_h + 4.0).max(small_h + 8.0);
        let model_detail_h = |facts: &ModelFacts| {
            (usize::from(facts.context_line(look.compact))
                + usize::from(facts.list_price.is_some())) as f64
                * small_h
        };
        let heights: Vec<f64> = rows
            .iter()
            .map(|row| {
                if row.divider {
                    9.0
                } else if row.heading {
                    28.0_f64.max(small_h + 12.0)
                } else if feature_help(row) {
                    feature_head
                        + self
                            .painter
                            .paragraph_height(cx, help_width, small, &row.description)
                        + 14.0
                } else if !row.description.is_empty() {
                    (row_base + 16.0).max(body_h + small_h + 12.0) + model_detail_h(&row.facts)
                } else {
                    row_base
                }
            })
            .collect();
        let error_h = error
            .as_ref()
            .map(|text| {
                self.painter
                    .paragraph_height(cx, (sheet_width - 32.0).max(1.0), small, text)
                    + 16.0
            })
            .unwrap_or(0.0);
        let content_h = heights.iter().sum::<f64>() + 32.0 + error_h + empty_h;
        let frame =
            model_picker_frame(bounds, anchor, sheet_width, header_h + search_h + content_h);
        self.painter
            .outline(cx, frame, p.surface0, p.border, 1.0, 16.0);
        self.st.ohits.push(frame, OItem::Panel);
        self.st.overlay_rect = Some(frame);
        self.st.ohits.set_clip(Some(frame));
        cx.begin_turtle(
            Walk::abs_rect(frame),
            Layout::flow_down().with_clip(true, true),
        );
        if header_h > 0.0 {
            self.sheet_header(
                cx,
                look,
                frame,
                Header {
                    title: &view.title,
                    back: view.back,
                },
            );
        }
        let mut y = frame.pos.y + header_h;
        if view.searchable {
            let row = rect(frame.pos.x, y, frame.size.x, search_h);
            self.search_row(cx, look, row, &view.placeholder);
            y += search_h;
        }
        let list = rect(
            frame.pos.x,
            y,
            frame.size.x,
            (frame.pos.y + frame.size.y - y).max(0.0),
        );
        let max_scroll = (content_h - list.size.y).max(0.0);
        // Row offsets in the list content, below the loading/empty block.
        let mut offset = [view.loading, view.empty.is_some()]
            .iter()
            .filter(|shown| **shown)
            .count() as f64
            * empty_h;
        self.st.sheet_row_tops.clear();
        for h in &heights {
            self.st.sheet_row_tops.push(offset);
            offset += h;
        }
        if let Some((key, screen_y)) = self.st.sheet_keep.take()
            && let Some(index) = rows.iter().position(|row| row.key == key)
        {
            self.st.sheet_scroll = list.pos.y + self.st.sheet_row_tops[index] - screen_y;
        }
        let scroll = self.st.sheet_scroll.clamp(0.0, max_scroll);
        self.st.sheet_viewport = list;
        self.st.sheet_scroll = scroll;
        self.st.sheet_scroll_max = max_scroll;
        cx.begin_turtle(
            Walk::abs_rect(list),
            Layout::flow_down().with_clip(true, true),
        );
        self.st.ohits.set_clip(Some(list));
        let mut ry = list.pos.y - scroll;
        if view.loading {
            self.spinner(
                cx,
                rect(list.pos.x + list.size.x * 0.5 - 8.0, ry + 24.0, 16.0, 16.0),
                p.muted,
            );
            ry += empty_h;
        }
        if let Some((icon, text)) = &view.empty {
            self.painter.icon(
                cx,
                rect(list.pos.x, ry + 16.0, list.size.x, 16.0),
                icon,
                16.0,
                p.muted,
            );
            self.painter.text_in(
                cx,
                rect(
                    list.pos.x + 24.0,
                    ry + 36.0,
                    list.size.x - 48.0,
                    body_h.max(20.0),
                ),
                TextSpec::new(Font::Regular, look.body(), p.muted),
                text,
                0.5,
            );
            ry += empty_h;
        }
        // Trailing icon buttons are touch-sized on phones.
        let button_w = if look.compact { 40.0 } else { 28.0 };
        let button_height = if look.compact { 44.0 } else { 28.0 };
        // The hovered row action's label, drawn over the list once it is painted.
        let mut action_tip: Option<(String, Rect)> = None;
        let mut included_label = None;
        let mut model_text = String::new();
        for (index, (row, h)) in rows.iter().zip(heights.iter()).enumerate() {
            let r = rect(list.pos.x, ry, list.size.x, *h);
            ry += h;
            if r.pos.y + r.size.y < list.pos.y || r.pos.y > list.pos.y + list.size.y {
                continue;
            }
            if row.divider {
                self.painter
                    .hline(cx, r.pos.x, r.pos.y + 4.0, r.size.x, p.border);
                continue;
            }
            if row.heading {
                let mut right = r.pos.x + r.size.x - inset;
                for (slot, button) in row.trailing.iter().enumerate() {
                    let b = rect(right - button_w, r.pos.y, button_w, r.size.y);
                    self.sheet_row_button(cx, look, b, button, (index, slot), &mut action_tip);
                    right -= button_w + 4.0;
                }
                self.painter.text_in(
                    cx,
                    rect(
                        r.pos.x + inset,
                        r.pos.y + 8.0,
                        (right - r.pos.x - inset).max(0.0),
                        small_h.max(16.0),
                    ),
                    small,
                    &row.label,
                    0.0,
                );
                continue;
            }
            let item = OItem::Row(index);
            let interactive = row.action.is_some() && !row.disabled;
            // Before the trailing buttons so theirs win (HitMap takes the last match).
            if interactive {
                self.st.ohits.push(r, item.clone());
            }
            if row.selected || (interactive && self.st.ohover.as_ref() == Some(&item)) {
                self.painter.fill(
                    cx,
                    rect(r.pos.x + 4.0, r.pos.y + 1.0, r.size.x - 8.0, r.size.y - 2.0),
                    p.surface2,
                    6.0,
                );
            }
            let wrapped = feature_help(row);
            let details = model_detail_h(&row.facts);
            let r = if details > 0.0 {
                let head = rect(r.pos.x, r.pos.y, r.size.x, r.size.y - details);
                let x = head.pos.x + inset + 24.0;
                let mut y =
                    head.pos.y + (head.size.y + (body_h + small_h).max(button_height)) * 0.5;
                if row.facts.context_line(look.compact) {
                    row.facts.write_context(&mut model_text);
                    self.painter.text_in(
                        cx,
                        rect(x, y, help_width, small_h),
                        small,
                        &model_text,
                        0.0,
                    );
                    y += small_h;
                }
                if let Some(price) = row.facts.list_price {
                    ModelFacts::write_list_price(&mut model_text, price);
                    self.painter.text_in(
                        cx,
                        rect(x, y, help_width, small_h),
                        small,
                        &model_text,
                        0.0,
                    );
                }
                head
            } else if wrapped {
                let head = rect(r.pos.x, r.pos.y + 6.0, r.size.x, feature_head);
                self.painter.paragraph(
                    cx,
                    dvec2(head.pos.x + inset + 24.0, head.pos.y + feature_head),
                    help_width,
                    small,
                    &row.description,
                );
                head
            } else {
                r
            };
            let glyph = if row.disabled { p.extra_muted } else { p.muted };
            let mut x = r.pos.x + inset;
            let mid = r.pos.y + r.size.y * 0.5;
            let active = !row.disabled && matches!(row.leading, Leading::ActiveIcon(_));
            match &row.leading {
                Leading::None => {}
                Leading::Icon(icon) | Leading::ActiveIcon(icon) => {
                    let color = if active { p.accent } else { glyph };
                    self.painter
                        .icon(cx, rect(x, mid - 8.0, 16.0, 16.0), icon, 16.0, color);
                    x += 24.0;
                }
                Leading::Provider(provider, svg) => {
                    crate::common::provider_icon::ProviderIcon::paint(
                        &mut self.painter,
                        &mut self.draw_icon,
                        cx,
                        rect(x, mid - 8.0, 16.0, 16.0),
                        provider,
                        (!svg.is_empty()).then_some(svg.as_str()),
                        glyph,
                    );
                    x += 24.0;
                }
            }
            let mut right = r.pos.x + r.size.x - inset;
            if row.chevron {
                self.painter.icon(
                    cx,
                    rect(right - 14.0, mid - 7.0, 14.0, 14.0),
                    "chevron-right",
                    14.0,
                    p.muted,
                );
                right -= 18.0;
            }
            if let Some(expanded) = row.expanded {
                self.painter.icon(
                    cx,
                    rect(right - 14.0, mid - 7.0, 14.0, 14.0),
                    if expanded {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    14.0,
                    p.muted,
                );
                right -= 18.0;
            }
            if row.selected || row.check_slot {
                if row.selected {
                    self.painter.icon(
                        cx,
                        rect(right - 16.0, mid - 8.0, 16.0, 16.0),
                        "check",
                        16.0,
                        p.accent,
                    );
                }
                right -= 20.0;
            }
            let button_h = r.size.y.min(button_height);
            for (slot, button) in row.trailing.iter().enumerate() {
                let b = rect(right - button_w, mid - button_h * 0.5, button_w, button_h);
                self.sheet_row_button(cx, look, b, button, (index, slot), &mut action_tip);
                right -= button_w + 4.0;
            }
            let value = if row.facts.included {
                included_label
                    .get_or_insert_with(|| t("modelSelector.includedInPlan"))
                    .as_str()
            } else if row.facts.trailing_context(look.compact) {
                row.facts.write_context(&mut model_text);
                model_text.as_str()
            } else {
                row.value.as_str()
            };
            if !value.is_empty() {
                let highlighted = active || row.facts.included;
                let spec = if highlighted {
                    TextSpec::new(Font::Medium, look.small(), p.accent)
                } else {
                    small
                };
                let measured = self.painter.measure(cx, spec, value);
                let available = ((right - x) * 0.5).max(0.0);
                let pad = if highlighted && measured.x + 14.0 <= available {
                    7.0
                } else {
                    0.0
                };
                let w = (measured.x + pad * 2.0).min(available);
                if pad > 0.0 {
                    let h = (measured.y + 6.0).min(r.size.y);
                    self.painter.fill(
                        cx,
                        rect(right - w, mid - h * 0.5, w, h),
                        crate::theme::fade(p.accent, 0.1),
                        h * 0.5,
                    );
                }
                self.painter.text_in(
                    cx,
                    rect(right - w + pad, r.pos.y, w - pad * 2.0, r.size.y),
                    spec,
                    value,
                    1.0,
                );
                right -= w + 4.0;
                if row.loading {
                    self.spinner(cx, rect(right - 12.0, mid - 6.0, 12.0, 12.0), p.muted);
                    right -= 16.0;
                }
                if row.warning {
                    self.painter.icon(
                        cx,
                        rect(right - 14.0, mid - 7.0, 14.0, 14.0),
                        "triangle-alert",
                        14.0,
                        p.warning,
                    );
                    right -= 18.0;
                }
            }
            let label_spec = TextSpec::new(
                if row.strong || row.selected {
                    Font::Medium
                } else {
                    Font::Regular
                },
                look.body(),
                if row.label_muted || row.disabled {
                    p.muted
                } else {
                    p.foreground
                },
            );
            if row.description.is_empty() || wrapped {
                self.painter.text_in(
                    cx,
                    rect(x, r.pos.y, (right - x).max(0.0), r.size.y),
                    label_spec,
                    &row.label,
                    0.0,
                );
            } else {
                let (lh, sh) = (body_h, small_h);
                let top = r.pos.y + (r.size.y - lh - sh) * 0.5;
                self.painter.text_in(
                    cx,
                    rect(x, top, (right - x).max(0.0), lh),
                    label_spec,
                    &row.label,
                    0.0,
                );
                let detail = if row.disabled {
                    TextSpec::new(Font::Regular, look.small(), p.extra_muted)
                } else {
                    small
                };
                self.painter.text_in(
                    cx,
                    rect(x, top + lh, (right - x).max(0.0), sh),
                    detail,
                    &row.description,
                    0.0,
                );
            }
        }
        if let Some(error) = error {
            let spec = TextSpec::new(Font::Regular, look.small(), p.danger);
            self.painter.paragraph(
                cx,
                dvec2(list.pos.x + 16.0, ry + 8.0),
                list.size.x - 32.0,
                spec,
                &error,
            );
        }
        self.st.ohits.set_clip(None);
        cx.end_turtle();
        cx.end_turtle();
        if let Some((label, anchor)) = action_tip.filter(|(label, anchor)| {
            !label.is_empty()
                && anchor.pos.y >= list.pos.y
                && anchor.pos.y + anchor.size.y <= list.pos.y + list.size.y
        }) {
            self.layer(cx);
            self.draw_tooltip(cx, look, &label, anchor);
        }
    }

    /// One trailing icon button of a sheet row (favorite star, profile, provider settings):
    /// its hover plate, glyph and hit; a hovered button leaves its label in `tip`.
    fn sheet_row_button(
        &mut self,
        cx: &mut Cx2d,
        look: &Look,
        b: Rect,
        button: &super::sheet::Trailing,
        (index, slot): (usize, usize),
        tip: &mut Option<(String, Rect)>,
    ) {
        let p = look.p;
        let item = OItem::RowAction(index, slot);
        let hovered = self.st.ohover.as_ref() == Some(&item);
        // A pinned favorite gets a tinted plate and a filled star, not just a tint.
        if hovered || button.active {
            let plate = 28.0_f64.min(b.size.y);
            self.painter.fill(
                cx,
                rect(
                    b.pos.x + (b.size.x - plate) * 0.5,
                    b.pos.y + (b.size.y - plate) * 0.5,
                    plate,
                    plate,
                ),
                if hovered {
                    p.surface3
                } else {
                    fade(p.warning, 0.16)
                },
                6.0,
            );
        }
        let color = if button.active {
            p.warning
        } else if hovered {
            p.foreground
        } else {
            p.muted
        };
        match button
            .active
            .then(|| filled_glyph(button.icon))
            .flatten()
            .and_then(crate::common::provider_icon::icon_path)
        {
            Some(path) => {
                self.draw_icon.svg_path = ArcStringMut::Arc(path);
                self.draw_icon.color = color;
                self.draw_icon.draw_walk(
                    cx,
                    Walk::abs_rect(rect(
                        b.pos.x + (b.size.x - 14.0) * 0.5,
                        b.pos.y + (b.size.y - 14.0) * 0.5,
                        14.0,
                        14.0,
                    )),
                );
            }
            None => self.painter.icon(cx, b, button.icon, 14.0, color),
        }
        self.st.ohits.push(b, item);
        if hovered {
            *tip = Some((button.label.clone(), b));
        }
    }

    fn sheet_feature_error(&self) -> Option<String> {
        match self.st.overlay() {
            Overlay::Sheet(state) if state.page() == Page::Root => self
                .ctl_ref()
                .error
                .clone()
                .filter(|_| self.ctl_ref().is_draft()),
            _ => None,
        }
    }

    pub(super) fn profiles_supported(&self, ui: &UiContext) -> bool {
        let info = self.ctl_ref().server_info();
        let info = if info.is_null() {
            ui.server_infos
                .get(self.ctl_ref().host())
                .cloned()
                .unwrap_or_default()
        } else {
            info
        };
        get(get(&info, "features"), "agentProfiles") == &Value::Bool(true)
    }

    /// composer/index.tsx forge picker: popover above the attach button (desktop), sheet on
    /// compact layouts.
    fn draw_forge(&mut self, cx: &mut Cx2d, look: &Look, size: DVec2) {
        let p = look.p;
        self.scrim_transparent(cx, size);
        let ctl = self.ctl_ref();
        let suffix = if ctl.forge == "gitlab" { "_mr" } else { "" };
        let items = ctl.forge_picker_items.clone();
        let error = ctl.forge_picker_error.clone();
        let fetching = ctl.forge_picker_fetching;
        let attached = ctl.attached_forge_keys();
        let query = self.st.search_text.trim().to_owned();
        let body = TextSpec::new(Font::Regular, look.body(), p.foreground);
        let small = TextSpec::new(Font::Regular, look.small(), p.muted);
        let body_h = self.painter.line_height(cx, body);
        let small_h = self.painter.line_height(cx, small);
        let row_h = if query.is_empty() {
            36.0_f64.max(body_h + 12.0)
        } else {
            44.0_f64.max(body_h + small_h + 12.0)
        };
        let header_h = self.sheet_header_height(cx, look);
        let search_h = 44.0_f64.max(body_h + 16.0);
        let list_h = if items.is_empty() || error.is_some() {
            40.0_f64.max(body_h + 16.0)
        } else {
            items.len() as f64 * row_h + 8.0
        };
        let anchor = self.st.attach_rect;
        // `frame` is the body under the header; the whole sheet or card blocks the scrim
        // before the header's controls register above it.
        let frame = if look.compact {
            let h = (header_h + search_h + list_h).min(size.y * 0.8);
            // Inside the safe area like the model sheet: clear of notches and the status bar.
            let r = fit_in_viewport(
                rect(0.0, size.y - h, size.x, h),
                overlay_viewport(cx.current_pass_size()),
                0.0,
            );
            let h = r.size.y;
            self.painter
                .fill(cx, rect(0.0, 0.0, size.x, size.y), p.scrim, 0.0);
            self.painter.outline(cx, r, p.surface0, p.border, 1.0, 16.0);
            self.st.ohits.push(r, OItem::Panel);
            self.sheet_header(
                cx,
                look,
                r,
                Header::plain(&t(&format!("composer.github.title{suffix}"))),
            );
            rect(r.pos.x, r.pos.y + header_h, r.size.x, h - header_h)
        } else {
            let w = 400.0f64.min((size.x - 16.0).max(0.0));
            let max_h = (anchor.pos.y - 16.0).clamp(120.0, 400.0);
            let h = (search_h + list_h).min(max_h);
            let x = anchor.pos.x.clamp(8.0, (size.x - w - 8.0).max(8.0));
            let r = fit_in_viewport(
                rect(x, anchor.pos.y - 8.0 - h, w, h),
                overlay_viewport(cx.current_pass_size()),
                8.0,
            );
            self.card(cx, look, r, p.surface0);
            self.st.ohits.push(r, OItem::Panel);
            r
        };
        self.search_row(
            cx,
            look,
            rect(frame.pos.x, frame.pos.y, frame.size.x, search_h),
            &t(&format!("composer.github.searchPlaceholder{suffix}")),
        );
        let list = rect(
            frame.pos.x,
            frame.pos.y + search_h,
            frame.size.x,
            (frame.size.y - search_h).max(0.0),
        );
        self.st.sheet_viewport = list;
        let message = if let Some(error) = error {
            Some(error)
        } else if items.is_empty() {
            Some(t(if fetching {
                "composer.github.searching"
            } else {
                "composer.github.noResults"
            }))
        } else {
            None
        };
        if let Some(message) = message {
            self.st.sheet_scroll_max = 0.0;
            self.st.sheet_scroll = 0.0;
            self.painter.text_in(
                cx,
                rect(
                    list.pos.x + 12.0,
                    list.pos.y + 8.0,
                    list.size.x - 24.0,
                    body_h.max(24.0),
                ),
                TextSpec::new(Font::Regular, look.body(), p.muted),
                &message,
                0.0,
            );
            return;
        }
        let content = items.len() as f64 * row_h + 8.0;
        self.st.sheet_scroll_max = (content - list.size.y).max(0.0);
        self.st.sheet_scroll = self
            .st
            .sheet_scroll
            .clamp(0.0, (content - list.size.y).max(0.0));
        cx.begin_turtle(
            Walk::abs_rect(list),
            Layout::flow_down().with_clip(true, true),
        );
        self.st.ohits.set_clip(Some(list));
        for (index, item) in items.iter().enumerate() {
            let r = rect(
                list.pos.x,
                list.pos.y + 4.0 + index as f64 * row_h - self.st.sheet_scroll,
                list.size.x,
                row_h,
            );
            if r.pos.y + r.size.y <= list.pos.y || r.pos.y >= list.pos.y + list.size.y {
                continue;
            }
            let key = crate::features::composer::attachments::forge_item_key(item);
            let change = key.starts_with("change_request");
            let prefix = if change && s(get(item, "forge")) == "gitlab" {
                "!"
            } else {
                "#"
            };
            let o = OItem::Forge(index);
            if self.st.ohover.as_ref() == Some(&o) {
                self.painter.fill(cx, r, p.surface1, 0.0);
            }
            let mid = r.pos.y + r.size.y * 0.5;
            self.painter.icon(
                cx,
                rect(r.pos.x + 12.0, mid - 8.0, 16.0, 16.0),
                if change {
                    "git-pull-request"
                } else {
                    "circle-dot"
                },
                14.0,
                p.muted,
            );
            let label = format!(
                "{prefix}{} {}",
                display(get(item, "number")),
                s(get(item, "title"))
            );
            let right = r.pos.x + r.size.x - 12.0 - 24.0;
            if query.is_empty() {
                self.painter.text_in(
                    cx,
                    rect(r.pos.x + 36.0, r.pos.y, right - r.pos.x - 36.0, r.size.y),
                    body,
                    &label,
                    0.0,
                );
            } else {
                let (lh, sh) = (body_h, small_h);
                let top = r.pos.y + (r.size.y - lh - sh) * 0.5;
                self.painter.text_in(
                    cx,
                    rect(r.pos.x + 36.0, top, right - r.pos.x - 36.0, lh),
                    body,
                    &label,
                    0.0,
                );
                self.painter.text_in(
                    cx,
                    rect(r.pos.x + 36.0, top + lh, right - r.pos.x - 36.0, sh),
                    small,
                    &query,
                    0.0,
                );
            }
            if attached.contains(&key) {
                self.painter.icon(
                    cx,
                    rect(right + 4.0, mid - 8.0, 16.0, 16.0),
                    "check",
                    16.0,
                    p.muted,
                );
            }
            self.st.ohits.push(r, o);
        }
        self.st.ohits.set_clip(None);
        cx.end_turtle();
    }

    /// A transparent full-window catcher: outside taps close the popover.
    fn scrim_transparent(&mut self, cx: &mut Cx2d, size: DVec2) {
        let full = rect(0.0, 0.0, size.x, size.y);
        self.overlay_bg.draw_abs(cx, full);
        self.st.ohits.push(full, OItem::Scrim);
    }

    /// input/presentation.tsx fullscreen editor: surface1, 16px insets, 12px gaps.
    fn draw_fullscreen(&mut self, cx: &mut Cx2d, ui: &UiContext, look: &Look, size: DVec2) {
        let p = look.p;
        let full = rect(0.0, 0.0, size.x, size.y);
        self.painter.fill(cx, full, p.surface1, 0.0);
        self.overlay_bg.draw_abs(cx, full);
        self.st.ohits.push(full, OItem::Panel);
        let glyph = look.glyph();
        // Controls, editor and errors sit in the safe viewport; the fill covers the window.
        let vp = overlay_viewport(cx.current_pass_size());
        let (left, top, width) = (
            vp.pos.x + 16.0,
            vp.pos.y + 16.0,
            (vp.size.x - 32.0).max(0.0),
        );
        let rail =
            (28.0 - glyph) / 2.0 + 5.0 * glyph / 24.0 - ((28.0 - 16.0) / 2.0 + 3.0 * 16.0 / 24.0);
        let minimize = rect(left + width - 28.0 - rail, top, 28.0, 28.0);
        if self.st.ohover == Some(OItem::Close) {
            self.painter.fill(cx, minimize, p.surface2, 14.0);
        }
        self.painter.icon(cx, minimize, "minimize-2", 16.0, p.muted);
        self.st.ohits.push(minimize, OItem::Close);
        let ctl = self.ctl_ref();
        let draft = ctl.draft_fields();
        let notice = match get(&draft, "sendError").as_str().filter(|s| !s.is_empty()) {
            Some(error) => Some((error.to_owned(), look.red500())),
            None if ctl.execution_blocked() && ctl.has_message(&draft) => {
                Some((t("composer.delivery.agentNotReady"), p.muted))
            }
            None => None,
        };
        let notice =
            notice.map(|(text, color)| (text, TextSpec::new(Font::Regular, look.body(), color)));
        let notice_h = notice.as_ref().map_or(0.0, |(text, spec)| {
            self.painter.paragraph_height(cx, width, *spec, text) + 12.0
        });
        let bottom = 16.0 + 28.0 + 12.0 + notice_h;
        let editor_top = top + 28.0 + 12.0;
        let editor = rect(
            left,
            editor_top,
            width,
            (vp.pos.y + vp.size.y - bottom - editor_top).max(0.0),
        );
        self.draw_input(cx, look, editor, 0.0, 0.0, editor.size.y);
        if let Some((text, spec)) = notice {
            self.painter.paragraph(
                cx,
                dvec2(left, editor.pos.y + editor.size.y + 12.0),
                width,
                spec,
                &text,
            );
        }
        self.draw_send_control(
            cx,
            ui,
            look,
            left + width,
            vp.pos.y + vp.size.y - 44.0,
            true,
        );
    }

    fn draw_context_sheet(&mut self, cx: &mut Cx2d, look: &Look, size: DVec2) {
        self.scrim(cx, look, size);
        let width = size.x - 32.0;
        let content =
            self.context_details(cx, look, rect(0.0, 0.0, width, 0.0), Details::SHEET, false);
        let header_h = self.sheet_header_height(cx, look);
        let h = (header_h + content + 32.0).min(size.y * 0.9);
        let r = fit_in_viewport(
            rect(0.0, size.y - h, size.x, h),
            overlay_viewport(cx.current_pass_size()),
            0.0,
        );
        self.painter
            .outline(cx, r, look.p.surface0, look.p.border, 1.0, 16.0);
        self.st.ohits.push(r, OItem::Panel);
        self.sheet_header(cx, look, r, Header::plain(&t("contextWindow.title")));
        let body = rect(
            r.pos.x + 16.0,
            r.pos.y + header_h,
            (r.size.x - 32.0).max(0.0),
            (r.size.y - header_h - 16.0).max(0.0),
        );
        self.draw_context_body(cx, look, body, Details::SHEET, content);
    }

    fn draw_context_body(
        &mut self,
        cx: &mut Cx2d,
        look: &Look,
        viewport: Rect,
        details: Details,
        content: f64,
    ) {
        self.st.sheet_viewport = viewport;
        self.st.sheet_scroll_max = (content - viewport.size.y).max(0.0);
        self.st.sheet_scroll = self.st.sheet_scroll.clamp(0.0, self.st.sheet_scroll_max);
        cx.begin_turtle(
            Walk::abs_rect(viewport),
            Layout::flow_down().with_clip(true, true),
        );
        self.st.ohits.set_clip(Some(viewport));
        self.context_details(
            cx,
            look,
            rect(
                viewport.pos.x,
                viewport.pos.y - self.st.sheet_scroll,
                viewport.size.x,
                0.0,
            ),
            details,
            true,
        );
        self.st.ohits.set_clip(None);
        cx.end_turtle();
    }

    /// Consume dismissal before dispatching to the editor/search.
    pub(super) fn dismiss_overlay_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &mut UiContext,
        path: &HeapLiveIdPath,
        uid: WidgetUid,
    ) -> bool {
        if matches!(
            event,
            Event::BackPressed { .. }
                | Event::KeyDown(KeyEvent {
                    key_code: KeyCode::Escape,
                    ..
                })
        ) {
            if take_dismissal(event) {
                self.overlay_click(cx, ui, path, uid, OItem::Close);
            }
            return true;
        }
        false
    }

    pub(super) fn overlay_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &mut UiContext,
        path: &HeapLiveIdPath,
        uid: WidgetUid,
    ) {
        if let Event::AccessibilityAction(action) = event
            && action.action == AccessibilityAction::Activate
            && matches!(self.st.overlay(), Overlay::Fullscreen)
        {
            for (item, overlay) in [
                (Item::Send, OItem::FullscreenSend),
                (Item::Stop, OItem::FullscreenStop),
                (Item::OmpPause(true), OItem::FullscreenOmpPause(true)),
                (Item::OmpPause(false), OItem::FullscreenOmpPause(false)),
            ] {
                if self.accessibility_id(&item) == action.id
                    && self.st.ohits.rect_of(&overlay).is_some()
                {
                    self.overlay_click(cx, ui, path, uid, overlay);
                    return;
                }
            }
        }
        if matches!(event, Event::Scroll(_)) {
            self.st.cancel_gestures();
        }
        if let Event::Scroll(scroll) = event
            && matches!(
                self.st.overlay(),
                Overlay::Sheet(_) | Overlay::Forge | Overlay::Context
            )
            && self.st.sheet_viewport.contains(scroll.abs)
        {
            self.st.sheet_scroll =
                (self.st.sheet_scroll + scroll.scroll.y).clamp(0.0, self.st.sheet_scroll_max);
            self.draw_bg.redraw(cx);
        }
        if let Event::Scroll(scroll) = event
            && matches!(self.st.overlay(), Overlay::Fullscreen)
            && self.st.input_clip.contains(scroll.abs)
        {
            self.st.input_manual_scroll = true;
            self.st.input_scroll = (self.st.input_scroll + scroll.scroll.y).clamp(
                0.0,
                (self.st.input_natural - self.st.input_clip.size.y).max(0.0),
            );
            self.draw_bg.redraw(cx);
        }
        // Fullscreen editor and sheet search inputs take their own pointer hits first.
        let hit = event.hits_with_capture_overload(cx, self.overlay_bg.area(), true);
        if matches!(self.st.overlay(), Overlay::Preview(_))
            && self.preview_event(cx, event, ui, &hit)
        {
            return;
        }
        if let Some(dy) = self.st.touch_scroll.handle_event(cx, event, &hit) {
            self.st.overlay_tap.cancel();
            let origin = self.st.touch_scroll.origin();
            if matches!(
                self.st.overlay(),
                Overlay::Sheet(_) | Overlay::Forge | Overlay::Context
            ) && self.st.sheet_viewport.contains(origin)
            {
                self.st.touch_scroll.apply_delta(
                    &mut self.st.sheet_scroll,
                    dy,
                    self.st.sheet_scroll_max,
                );
                self.draw_bg.redraw(cx);
            } else if matches!(self.st.overlay(), Overlay::Fullscreen)
                && self.st.input_clip.contains(origin)
            {
                self.st.input_manual_scroll = true;
                let max = (self.st.input_natural - self.st.input_clip.size.y).max(0.0);
                self.st
                    .touch_scroll
                    .apply_delta(&mut self.st.input_scroll, dy, max);
                self.draw_bg.redraw(cx);
            } else {
                self.st.touch_scroll.reset();
            }
        }
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let item = self.st.ohits.at(e.abs);
                if item != self.st.ohover {
                    self.st.ohover = item;
                    self.draw_bg.redraw(cx);
                }
            }
            Hit::FingerHoverOut(_) => {
                self.st.ohover = None;
                self.draw_bg.redraw(cx);
            }
            Hit::FingerDown(e) => self.st.overlay_tap.press(self.st.ohits.at(e.abs)),
            Hit::FingerLongPress(_) => self.st.overlay_tap.cancel(),
            Hit::FingerUp(e) => {
                if let Some(item) = self.st.overlay_tap.release(
                    self.st.ohits.at(e.abs),
                    e.is_over && e.was_tap() && !e.has_long_press_occurred,
                ) {
                    self.overlay_click(cx, ui, path, uid, item);
                }
            }
            _ => {}
        }
    }

    fn overlay_click(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        path: &HeapLiveIdPath,
        uid: WidgetUid,
        item: OItem,
    ) {
        self.st.cancel_gestures();
        match item {
            OItem::Scrim | OItem::Close => self.close_overlay(cx, ui),
            OItem::Markup(action) => self.markup_action(cx, ui, action),
            OItem::Panel => {}
            OItem::Search => {
                if !self.st.hidden {
                    self.search.set_key_focus(cx);
                }
            }
            OItem::Back => {
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.pop();
                }
                self.clear_search(cx);
            }
            OItem::Row(index) | OItem::RowAction(index, _) => {
                let action = match self.st.overlay() {
                    Overlay::Sheet(state) => state.rows.get(index).and_then(|row| match item {
                        OItem::RowAction(_, slot) => {
                            row.trailing.get(slot).map(|button| button.action.clone())
                        }
                        _ => row.action.clone(),
                    }),
                    _ => None,
                };
                if let Some(action) = action {
                    if matches!(action, RowAction::ToggleFavorite { .. })
                        && let Overlay::Sheet(state) = self.st.overlay()
                        && let Some(row) = state.rows.get(index)
                        && let Some(top) = self.st.sheet_row_tops.get(index)
                    {
                        // Pinning adds or removes rows above; keep this one under the pointer.
                        let screen_y = self.st.sheet_viewport.pos.y - self.st.sheet_scroll + top;
                        self.st.sheet_keep = Some((row.key.clone(), screen_y));
                    }
                    self.sheet_action(cx, ui, path, uid, action);
                }
            }
            OItem::Forge(index) => {
                if let Some(item) = self.ctl_ref().forge_picker_items.get(index).cloned() {
                    let out = self.ctl().toggle_forge_item(&item);
                    self.close_overlay(cx, ui);
                    self.apply(cx, ui, path, uid, out);
                }
            }
            OItem::FullscreenOmpPause(pause) => {
                let out = self.ctl().set_omp_paused(ui, pause);
                self.apply(cx, ui, path, uid, out);
            }
            OItem::FullscreenStop => {
                let out = self.ctl().cancel_agent(ui);
                self.apply(cx, ui, path, uid, out);
            }
            OItem::FullscreenSend => {
                self.close_overlay(cx, ui);
                let out = self.ctl().submit(ui, None, None);
                self.apply(cx, ui, path, uid, out);
            }
            OItem::UsageAccount(value) => self.preview_usage_account(cx, ui, value),
            OItem::UsageRefresh(index) => {
                if let Some(id) = self
                    .ctl_ref()
                    .usage_reports
                    .get(index)
                    .map(|r| get(r, "id").clone())
                {
                    self.ctl().refresh_usage(ui, &id);
                }
            }
        }
        self.draw_bg.redraw(cx);
    }

    fn clear_search(&mut self, cx: &mut Cx) {
        self.st.cancel_gestures();
        self.st.search_text.clear();
        self.st.sheet_scroll = 0.0;
        self.search.set_text(cx, "");
    }

    fn sheet_action(
        &mut self,
        cx: &mut Cx,
        ui: &mut UiContext,
        path: &HeapLiveIdPath,
        uid: WidgetUid,
        action: RowAction,
    ) {
        let compact = ui.compact;
        let host = self.ctl_ref().host().to_owned();
        let (page, config, feature) = match self.st.overlay() {
            Overlay::Sheet(state) => (
                state.page(),
                state.config(self.ctl_ref()),
                state.feature.clone(),
            ),
            _ => return,
        };
        let (providers, features) = (self.ctl_ref().providers.clone(), self.ctl_ref().features());
        let modes = self.ctl_ref().modes();
        let model = ControlsModel {
            providers: &providers,
            config: &config,
            modes: &modes,
            features: &features,
        };
        let mut out = Outputs::default();
        match action {
            RowAction::ApplyProfile(profile) => {
                out = self.ctl().apply_profile(ui, &profile);
                self.close_overlay(cx, ui);
            }
            RowAction::OpenProfiles => {
                // index.tsx useEditAgentProfilesNavigation: settings › host › agents.
                self.close_overlay(cx, ui);
                ui.push(UiEffect::Navigate(Route::Settings {
                    host_id: Some(host),
                    page: "host/agents".into(),
                }));
            }
            RowAction::CreateProfileFromModel(seed) => {
                // agent-profile-editor.tsx openCreateFromModel: the editor sheet, seeded with
                // the row, over the composer.
                self.close_overlay(cx, ui);
                self.profile_editor.as_settings_panel().open_profile_editor(
                    cx,
                    ui,
                    &host,
                    Some(seed),
                    None,
                );
            }
            RowAction::EditProfile(profile) => {
                self.close_overlay(cx, ui);
                self.profile_editor.as_settings_panel().open_profile_editor(
                    cx,
                    ui,
                    &host,
                    None,
                    Some(profile),
                );
            }
            RowAction::OpenModels => {
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.push(Page::Models);
                }
                self.clear_search(cx);
            }
            RowAction::ToggleGroup { provider, expand } => {
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.expanded.insert(provider, expand);
                }
            }
            RowAction::ToggleFavorite { provider, model } => {
                self.ctl_ref()
                    .toggle_favorite_model(ui, &ModelRef::new(provider, model));
            }
            RowAction::ProviderSettings(provider) => {
                // model-browser.tsx ProviderSettingsAction → the provider's settings sheet.
                self.close_overlay(cx, ui);
                crate::features::settings::open_provider_settings(ui, &host, &provider);
            }
            RowAction::SelectModel {
                provider,
                model: model_id,
            } => {
                let recovery = self.ctl_ref().model_recovery();
                out = self.choose_model(ui, &model, ModelRef::new(provider, model_id));
                if compact && !recovery {
                    if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                        state.pages = vec![Page::Root];
                    }
                    self.clear_search(cx);
                } else {
                    self.close_overlay(cx, ui);
                }
            }
            RowAction::Push(next_page) => {
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.push(next_page);
                }
                self.clear_search(cx);
            }
            RowAction::OpenFeature(next_feature) => {
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.feature = Some(next_feature);
                    state.push(Page::Feature);
                }
                self.clear_search(cx);
            }
            RowAction::Choose(id)
                if matches!(page, Page::Feature)
                    && !self.ctl_ref().is_draft()
                    && feature
                        .as_ref()
                        .is_some_and(|feature| feature["id"] == "oauth_account") =>
            {
                if feature
                    .as_ref()
                    .is_some_and(|feature| feature["value"] == id)
                {
                    self.close_overlay(cx, ui);
                } else {
                    self.preview_usage_account(cx, ui, id);
                }
            }
            RowAction::Choose(id) => {
                let next = match page {
                    Page::Thinking => Some(model.with_thinking(&id)),
                    Page::Mode => Some(model.with_mode(&id)),
                    Page::Feature => feature.map(|f| {
                        let value = if s(get(&f, "type")) == "toggle" {
                            Value::Bool(id == "true")
                        } else {
                            Value::String(id.clone())
                        };
                        model.with_feature(s(get(&f, "id")), value)
                    }),
                    _ => None,
                };
                if let Some(next) = next {
                    out = self.sheet_apply(ui, next);
                }
                if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
                    state.pop();
                }
            }
        }
        self.apply(cx, ui, path, uid, out);
    }

    pub(super) fn choose_model(
        &mut self,
        ui: &mut UiContext,
        controls: &ControlsModel<'_>,
        choice: ModelRef,
    ) -> Outputs {
        let previous = if self.ctl_ref().model_recovery() {
            None
        } else {
            controls
                .selected_model()
                .map(|model| ModelRef::new(s(&controls.config["provider"]), s(&model["id"])))
        };
        self.ctl_ref()
            .record_recent_model(ui, previous.as_ref(), &choice);
        self.sheet_apply(ui, controls.with_model(&choice.provider, &choice.model))
    }

    /// `_apply`: show the selection at once and persist/apply it.
    fn sheet_apply(&mut self, ui: &mut UiContext, next: Value) -> Outputs {
        if let Some(Overlay::Sheet(state)) = self.st.overlay.as_mut() {
            state.config = Some(next.clone());
        }
        self.ctl().save_config(ui, next)
    }

    /// Hover/click events of the non-modal popovers (autocomplete, context card).
    pub(super) fn popup_event(
        &mut self,
        cx: &mut Cx,
        event: &Event,
        ui: &mut UiContext,
        path: &HeapLiveIdPath,
        uid: WidgetUid,
    ) -> bool {
        if self.st.overlay_rect.is_none() {
            return false;
        }
        if let Event::Scroll(scroll) = event
            && !self.suggestions_visible()
            && self.st.sheet_viewport.contains(scroll.abs)
        {
            self.st.cancel_gestures();
            self.st.sheet_scroll =
                (self.st.sheet_scroll + scroll.scroll.y).clamp(0.0, self.st.sheet_scroll_max);
            self.draw_bg.redraw(cx);
            return true;
        }
        let hit = event.hits_with_capture_overload(cx, self.overlay_bg.area(), true);
        let owns_pan = self
            .st
            .overlay_rect
            .is_some_and(|r| r.contains(self.st.touch_scroll.origin()));
        if (owns_pan || matches!(hit, Hit::FingerDown(_)))
            && let Some(dy) = self.st.touch_scroll.handle_event(cx, event, &hit)
        {
            self.st.tap.cancel();
            self.st.overlay_tap.cancel();
            if self.suggestions_visible() {
                self.st.touch_scroll.apply_delta(
                    &mut self.st.suggest_scroll,
                    -dy,
                    self.st.suggest_scroll_max,
                );
            } else {
                self.st.touch_scroll.apply_delta(
                    &mut self.st.sheet_scroll,
                    dy,
                    self.st.sheet_scroll_max,
                );
            }
            self.draw_bg.redraw(cx);
            return true;
        }
        match hit {
            Hit::FingerHoverIn(e) | Hit::FingerHoverOver(e) => {
                let item = self
                    .st
                    .hits
                    .at(e.abs)
                    .filter(|i| matches!(i, Item::Suggest(_)));
                if item != self.st.hover {
                    self.st.hover = item;
                    self.draw_bg.redraw(cx);
                }
                if self.st.meter_hover && !self.suggestions_visible() {
                    self.st.card_hover = true;
                }
                true
            }
            Hit::FingerHoverOut(_) => {
                if self.st.card_hover {
                    self.st.card_hover = false;
                    cx.stop_timer(self.st.meter_timer);
                    self.st.meter_timer = cx.start_timeout(0.25);
                }
                self.draw_bg.redraw(cx);
                true
            }
            Hit::FingerUp(e) => {
                let valid = e.is_over && e.was_tap() && !e.has_long_press_occurred;
                let overlay = self.st.overlay_tap.release(self.st.ohits.at(e.abs), valid);
                let item = self.st.tap.release(self.st.hits.at(e.abs), valid);
                if let Some(OItem::UsageAccount(value)) = overlay {
                    self.preview_usage_account(cx, ui, value);
                } else if let Some(OItem::UsageRefresh(index)) = overlay {
                    if let Some(id) = self
                        .ctl_ref()
                        .usage_reports
                        .get(index)
                        .map(|r| get(r, "id").clone())
                    {
                        self.ctl().refresh_usage(ui, &id);
                    }
                } else if let Some(Item::Suggest(index)) = item
                    && let Some(option) = self.ctl_ref().autocomplete.options.get(index).cloned()
                {
                    let out = self.ctl().apply_autocomplete(ui, &option);
                    self.apply(cx, ui, path, uid, out);
                }
                true
            }
            Hit::FingerDown(e) => {
                self.st.tap.press(self.st.hits.at(e.abs));
                self.st.overlay_tap.press(self.st.ohits.at(e.abs));
                true
            }
            Hit::FingerLongPress(_) => {
                self.st.tap.cancel();
                self.st.overlay_tap.cancel();
                true
            }
            _ => {
                owns_pan
                    && (self.st.touch_scroll.is_dragging() || self.st.touch_scroll.is_flinging())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_star_has_a_filled_path() {
        let path = filled_glyph("star").and_then(crate::common::provider_icon::icon_path);
        assert!(path.is_some_and(|p| p.starts_with('M') && p.contains('C')));
        assert_eq!(filled_glyph("pencil"), None);
    }

    #[test]
    fn model_picker_follows_each_trigger_and_keeps_the_compact_sheet() {
        let bounds = rect(12.0, 24.0, 656.0, 400.0);
        let near_top = rect(80.0, 56.0, 120.0, 28.0);
        let frame = model_picker_frame(bounds, Some(near_top), 480.0, 140.0);
        assert_eq!(frame, rect(80.0, 88.0, 480.0, 140.0));

        let near_bottom = rect(520.0, 360.0, 116.0, 28.0);
        let frame = model_picker_frame(bounds, Some(near_bottom), 480.0, 700.0);
        assert_eq!(frame, rect(156.0, 36.0, 480.0, 320.0));

        let shallow = rect(12.0, 24.0, 300.0, 100.0);
        let frame = model_picker_frame(shallow, Some(rect(220.0, 88.0, 64.0, 28.0)), 300.0, 140.0);
        assert_eq!(frame, rect(12.0, 24.0, 300.0, 60.0));

        let frame = model_picker_frame(bounds, None, bounds.size.x, 100.0);
        assert_eq!(frame, rect(12.0, 104.0, 656.0, 320.0));
    }
}
