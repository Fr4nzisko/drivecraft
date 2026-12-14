//! Small widgets in the Studio style.

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Frame, Id, InnerResponse, Margin, Rect,
    Response, RichText, Sense, Stroke, Ui, pos2, vec2,
};

use eframe::egui::text::{LayoutJob, TextFormat};

use crate::theme::{RADIUS, RADIUS_LG, Tokens, icon_font, medium, regular, semibold};

/// Text that can contain Lucide icons. Icon characters (Unicode private use
/// area) use the icon font. All other characters use `font`.
pub fn mixed(text: &str, font: egui::FontId, color: Color32) -> LayoutJob {
    let is_icon = |c: char| ('\u{e000}'..='\u{f8ff}').contains(&c);
    let icon = icon_font(font.size + 1.0);
    let mut job = LayoutJob::default();
    let mut run = String::new();
    let mut run_is_icon = false;
    let flush = |job: &mut LayoutJob, run: &mut String, run_is_icon: bool| {
        if !run.is_empty() {
            let font_id = if run_is_icon {
                icon.clone()
            } else {
                font.clone()
            };
            job.append(
                run,
                0.0,
                TextFormat {
                    font_id,
                    color,
                    valign: egui::Align::Center,
                    ..Default::default()
                },
            );
            run.clear();
        }
    };
    for c in text.chars() {
        if is_icon(c) != run_is_icon {
            flush(&mut job, &mut run, run_is_icon);
            run_is_icon = is_icon(c);
        }
        run.push(c);
    }
    flush(&mut job, &mut run, run_is_icon);
    job
}

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    let t = Tokens::of(ui);
    Frame::new()
        .fill(t.card)
        .stroke(Stroke::new(1.0, t.card_border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
}

/// A card with only a thin padding, for lists with full-width rows.
pub fn list_card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    let t = Tokens::of(ui);
    Frame::new()
        .fill(t.card)
        .stroke(Stroke::new(1.0, t.card_border))
        .corner_radius(CornerRadius::same(RADIUS_LG))
        .inner_margin(Margin::same(6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;
            add(ui)
        })
}

/// The title row of a card: an icon, a title, and an optional subtitle.
pub fn card_title(ui: &mut Ui, icon: &str, title: &str, subtitle: Option<&str>) {
    let t = Tokens::of(ui);
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).font(icon_font(16.0)).color(t.icon));
        ui.label(RichText::new(title).font(semibold(14.0)).color(t.text));
    });
    if let Some(sub) = subtitle {
        ui.label(RichText::new(sub).font(regular(12.5)).color(t.text_dim));
    }
}

fn button(text: &str, fg: Color32, fill: Color32, stroke: Stroke) -> egui::Button<'static> {
    egui::Button::new(mixed(text, medium(13.0), fg))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(RADIUS))
        .min_size(vec2(0.0, 32.0))
}

pub fn primary(ui: &mut Ui, enabled: bool, text: &str) -> Response {
    let t = Tokens::of(ui);
    ui.add_enabled(
        enabled,
        button(text, t.primary_text, t.primary_bg, Stroke::NONE),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

pub fn secondary(ui: &mut Ui, enabled: bool, text: &str) -> Response {
    let t = Tokens::of(ui);
    ui.add_enabled(
        enabled,
        button(text, t.text, t.field, Stroke::new(1.0, t.field_border)),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

/// A frameless icon button.
pub fn icon_button(ui: &mut Ui, icon: &str, tooltip: &str) -> Response {
    let t = Tokens::of(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tooltip));
    let bg = if resp.is_pointer_button_down_on() {
        t.pressed
    } else if resp.hovered() {
        t.hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(RADIUS), bg);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        icon_font(16.0),
        t.icon,
    );
    resp.on_hover_text(tooltip)
        .on_hover_cursor(CursorIcon::PointingHand)
}

/// A path in one line. When it is too long, the first folders go: the end of
/// a path tells more. The full path shows on hover.
pub fn path_label(ui: &mut Ui, path: &str, font: egui::FontId, color: Color32) -> Response {
    let width = ui.available_width();
    let fits = |text: &str| {
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_string(), font.clone(), color);
        galley.size().x <= width
    };
    let mut text = path.to_string();
    let mut rest = path;
    while !fits(&text) {
        let Some((_, end)) = rest.split_once('/') else {
            break;
        };
        rest = end;
        text = format!("…/{rest}");
    }
    ui.add(egui::Label::new(RichText::new(text).font(font).color(color)).truncate())
        .on_hover_text(path)
}

/// A link-style text button.
pub fn link(ui: &mut Ui, text: &str) -> Response {
    let t = Tokens::of(ui);
    ui.add(
        egui::Label::new(RichText::new(text).font(medium(12.5)).color(t.accent_text))
            .sense(Sense::click()),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

pub fn nav_item(ui: &mut Ui, icon: &str, label: &str, selected: bool) -> Response {
    let t = Tokens::of(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, label));
    let bg = if selected {
        t.accent_soft
    } else if resp.hovered() {
        t.hover
    } else {
        Color32::TRANSPARENT
    };
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(RADIUS), bg);
    let (icon_color, text_color) = if selected {
        (t.accent, t.accent_text)
    } else {
        (t.icon, t.text_dim)
    };
    p.text(
        rect.left_center() + vec2(14.0, 0.0),
        Align2::LEFT_CENTER,
        icon,
        icon_font(16.0),
        icon_color,
    );
    p.text(
        rect.left_center() + vec2(42.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        medium(13.5),
        text_color,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// Paints an on/off switch in `rect` (34 x 20 points) and returns its response.
pub fn toggle_at(
    ui: &mut Ui,
    rect: Rect,
    id: Id,
    on: bool,
    enabled: bool,
    label: &str,
) -> Response {
    let t = Tokens::of(ui);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(rect, id, sense);
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Switch, enabled, on, label));
    let how_on = ui.ctx().animate_bool_responsive(id, on);
    let off_bg = if t.dark {
        t.field_border
    } else {
        Color32::from_rgb(200, 200, 208)
    };
    let mut bg = lerp_color(off_bg, t.accent, how_on);
    if !enabled {
        bg = bg.gamma_multiply(0.45);
    }
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(10), bg);
    let x = egui::lerp((rect.left() + 10.0)..=(rect.right() - 10.0), how_on);
    p.circle_filled(pos2(x, rect.center().y), 8.0, Color32::WHITE);
    if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn lerp_color(a: Color32, b: Color32, f: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * f).round() as u8;
    Color32::from_rgba_premultiplied(
        l(a.r(), b.r()),
        l(a.g(), b.g()),
        l(a.b(), b.b()),
        l(a.a(), b.a()),
    )
}

/// Paints a pill that ends at `right` on the center line `y`. Returns its width.
pub fn paint_pill(ui: &Ui, right: f32, y: f32, text: &str, fg: Color32, bg: Color32) -> f32 {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_string(), medium(11.5), fg);
    let size = galley.size() + vec2(18.0, 6.0);
    let rect = Rect::from_min_size(pos2(right - size.x, y - size.y / 2.0), size);
    ui.painter().rect_filled(rect, CornerRadius::same(255), bg);
    ui.painter().galley(rect.min + vec2(9.0, 3.0), galley, fg);
    size.x
}

/// An icon in a filled circle.
pub fn icon_circle(ui: &mut Ui, icon: &str, diameter: f32, fg: Color32, bg: Color32) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(diameter, diameter), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), diameter / 2.0, bg);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        icon,
        icon_font(diameter * 0.46),
        fg,
    );
    resp
}

/// A thin progress bar. `None` shows a moving bar for unknown progress.
/// One option of a choice, as a card: a radio dot, a title, and a
/// description that wraps. The selected card has the accent color.
pub fn choice(ui: &mut Ui, selected: bool, title: &str, description: &str) -> Response {
    let t = Tokens::of(ui);
    let width = ui.available_width();
    let text_width = width - 44.0 - 16.0;
    let p = ui.painter();
    let title_galley = p.layout(title.to_string(), medium(13.5), t.text, text_width);
    let desc_galley = p.layout(
        description.to_string(),
        regular(12.5),
        t.text_dim,
        text_width,
    );
    let height = 14.0 + title_galley.size().y + 3.0 + desc_galley.size().y + 14.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(width, height), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, title));
    let p = ui.painter();
    let (fill, border) = if selected {
        (t.accent_soft, t.accent)
    } else if resp.hovered() {
        (t.hover, t.card_border)
    } else {
        (t.card, t.card_border)
    };
    p.rect_filled(rect, CornerRadius::same(RADIUS), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(RADIUS),
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let dot = pos2(
        rect.left() + 22.0,
        rect.top() + 14.0 + title_galley.size().y / 2.0,
    );
    p.circle_stroke(
        dot,
        7.5,
        Stroke::new(1.5, if selected { t.accent } else { t.text_faint }),
    );
    if selected {
        p.circle_filled(dot, 4.0, t.accent);
    }
    let left = rect.left() + 44.0;
    let title_height = title_galley.size().y;
    p.galley(pos2(left, rect.top() + 14.0), title_galley, t.text);
    p.galley(
        pos2(left, rect.top() + 14.0 + title_height + 3.0),
        desc_galley,
        t.text_dim,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// A button for an action that removes something: white text on red.
pub fn danger(ui: &mut Ui, enabled: bool, text: &str) -> Response {
    let t = Tokens::of(ui);
    let button = egui::Button::new(mixed(text, medium(13.0), Color32::WHITE))
        .fill(t.danger)
        .corner_radius(CornerRadius::same(RADIUS))
        .min_size(vec2(0.0, 32.0));
    ui.add_enabled(enabled, button)
        .on_hover_cursor(CursorIcon::PointingHand)
}

/// A button that starts the sign-in to a provider: a cloud icon and the
/// name of the service.
pub fn provider_button(ui: &mut Ui, width: f32, label: &str) -> Response {
    let t = Tokens::of(ui);
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 48.0), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            true,
            drivecraft_core::i18n::tf("Sign in to {provider}", &[("provider", label)]),
        )
    });
    let p = ui.painter();
    let (fill, border) = if resp.hovered() {
        (t.hover, t.accent_border)
    } else {
        (t.card, t.card_border)
    };
    p.rect_filled(rect, CornerRadius::same(RADIUS), fill);
    p.rect_stroke(
        rect,
        CornerRadius::same(RADIUS),
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    let icon_center = pos2(rect.left() + 26.0, rect.center().y);
    p.circle_filled(icon_center, 14.0, t.accent_soft);
    p.text(
        icon_center,
        Align2::CENTER_CENTER,
        crate::icons::CLOUD,
        icon_font(15.0),
        t.accent,
    );
    p.with_clip_rect(rect.shrink(4.0)).text(
        pos2(rect.left() + 50.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        medium(14.0),
        t.text,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
}

/// A sidebar row for one account: a status dot, the name, and under them a
/// small storage bar with "used of total", and the space on this computer.
/// Returns the row and its small settings button, with the name `settings`.
pub fn account_item(
    ui: &mut Ui,
    name: &str,
    dot: Color32,
    storage: Option<(u64, u64)>,
    local: Option<String>,
    selected: bool,
    settings: &str,
) -> (Response, Response) {
    let t = Tokens::of(ui);
    let lines = [storage.is_some(), local.is_some()];
    let lines = lines.iter().filter(|l| **l).count() as f32;
    let height = if lines > 0.0 {
        37.0 + 17.0 * lines
    } else {
        36.0
    };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Button, true, selected, name));
    let bg = if selected {
        t.accent_soft
    } else if resp.hovered() {
        t.hover
    } else {
        Color32::TRANSPARENT
    };
    let gear = Rect::from_center_size(
        pos2(rect.right() - 20.0, rect.top() + 18.0),
        vec2(26.0, 26.0),
    );
    let button = ui.interact(gear, resp.id.with("settings"), Sense::click());
    let label = format!("{settings}: {name}");
    button.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &label));
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(RADIUS), bg);
    let line = if lines > 0.0 {
        rect.top() + 18.0
    } else {
        rect.center().y
    };
    p.circle_filled(pos2(rect.left() + 21.0, line), 4.0, dot);
    let text_color = if selected { t.accent_text } else { t.text };
    let left = rect.left() + 42.0;
    if button.hovered() {
        p.rect_filled(gear, CornerRadius::same(RADIUS), t.pressed);
    }
    p.text(
        gear.center(),
        Align2::CENTER_CENTER,
        crate::icons::SETTINGS,
        icon_font(14.0),
        t.icon,
    );
    let mut job = egui::text::LayoutJob::simple_singleline(name.into(), medium(13.5), text_color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(gear.left() - 4.0 - left);
    let shown = p.layout_job(job);
    p.galley(pos2(left, line - shown.size().y / 2.0), shown, text_color);
    if let Some((used, total)) = storage {
        let y = line + 19.0;
        let label = p.layout_no_wrap(
            drivecraft_core::i18n::tf(
                "{used} of {total}",
                &[
                    ("used", &drivecraft_core::i18n::bytes(used)),
                    ("total", &drivecraft_core::i18n::bytes(total)),
                ],
            ),
            regular(11.0),
            t.text_faint,
        );
        let label_x = rect.right() - 12.0 - label.size().x;
        p.galley(pos2(label_x, y - label.size().y / 2.0), label, t.text_faint);
        let bar = Rect::from_min_max(pos2(left, y - 2.0), pos2(label_x - 8.0, y + 2.0));
        if bar.width() > 8.0 {
            p.rect_filled(
                bar,
                CornerRadius::same(2),
                if t.dark { t.field_border } else { t.pressed },
            );
            let f = if total > 0 {
                (used as f32 / total as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let fill = Rect::from_min_size(bar.min, vec2(bar.width() * f, bar.height()));
            p.rect_filled(fill, CornerRadius::same(2), t.accent);
        }
    }
    if let Some(local) = local {
        p.text(
            pos2(left, line + 2.0 + 17.0 * lines),
            Align2::LEFT_CENTER,
            local,
            regular(11.0),
            t.text_faint,
        );
    }
    (
        resp.on_hover_cursor(CursorIcon::PointingHand),
        button
            .on_hover_text(settings)
            .on_hover_cursor(CursorIcon::PointingHand),
    )
}

pub fn progress(ui: &mut Ui, fraction: Option<f32>) {
    let t = Tokens::of(ui);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 6.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        rect,
        CornerRadius::same(3),
        if t.dark { t.field_border } else { t.pressed },
    );
    let fill = match fraction {
        Some(f) => Rect::from_min_size(
            rect.min,
            vec2(rect.width() * f.clamp(0.0, 1.0), rect.height()),
        ),
        None => {
            let time = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.3;
            let x = rect.left() - w + (time * 0.6).fract() * (rect.width() + w);
            ui.ctx().request_repaint();
            Rect::from_min_max(
                pos2(x.max(rect.left()), rect.top()),
                pos2((x + w).min(rect.right()), rect.bottom()),
            )
        }
    };
    if fill.width() > 0.0 {
        p.rect_filled(fill, CornerRadius::same(3), t.accent);
    }
}

/// A segmented control. Returns the index that the user clicked.
pub fn segmented(ui: &mut Ui, items: &[(&str, &str)], selected: usize) -> Option<usize> {
    let t = Tokens::of(ui);
    let mut clicked = None;
    let galleys: Vec<_> = items
        .iter()
        .enumerate()
        .map(|(i, (icon, label))| {
            let color = if i == selected { t.text } else { t.text_dim };
            ui.painter()
                .layout_job(mixed(&format!("{icon}  {label}"), medium(12.5), color))
        })
        .collect();
    let gap = 2.0;
    let inner: f32 =
        galleys.iter().map(|g| g.size().x + 24.0).sum::<f32>() + gap * (items.len() - 1) as f32;
    // A fixed-size, left-to-right area, also inside a right-to-left row.
    let size = vec2(inner + 8.0, 36.0);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            Frame::new()
                .fill(t.field)
                .stroke(Stroke::new(1.0, t.field_border))
                .corner_radius(CornerRadius::same(RADIUS))
                .inner_margin(Margin::same(3))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    {
                        for (i, ((_, label), galley)) in items.iter().zip(galleys).enumerate() {
                            let on = i == selected;
                            let color = if on { t.text } else { t.text_dim };
                            let size = vec2(galley.size().x + 24.0, 28.0);
                            let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                            resp.widget_info(|| {
                                egui::WidgetInfo::selected(egui::Role::Button, true, on, *label)
                            });
                            let bg = if on {
                                t.card
                            } else if resp.hovered() {
                                t.hover
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter()
                                .rect_filled(rect, CornerRadius::same(RADIUS - 2), bg);
                            if on {
                                ui.painter().rect_stroke(
                                    rect,
                                    CornerRadius::same(RADIUS - 2),
                                    Stroke::new(1.0, t.card_border),
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let pos = rect.center() - galley.size() / 2.0;
                            ui.painter().galley(pos, galley, color);
                            if resp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                clicked = Some(i);
                            }
                        }
                    }
                });
        },
    );
    clicked
}

/// The title and subtitle of a page, with optional actions on the right.
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str, actions: impl FnOnce(&mut Ui)) {
    let t = Tokens::of(ui);
    text_and_actions(
        ui,
        egui::Align::Min,
        |ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.label(RichText::new(title).font(semibold(22.0)).color(t.text));
            ui.label(
                RichText::new(subtitle)
                    .font(regular(13.0))
                    .color(t.text_dim),
            );
        },
        |ui, ()| actions(ui),
    );
    ui.add_space(14.0);
}

/// A row with text on the left and actions (buttons) on the right. The text
/// gets only the width that the actions leave, so it wraps or truncates and
/// never runs under them. The actions get a rectangle with the height of the
/// text; `align` places them in it (`Center`: centered on the text, `Min`: at
/// the top, for example next to a title).
///
/// The text comes first, so that an action can use what the text returns
/// (for example the id of a label). The width of the actions comes from the
/// previous frame; when it changes, egui draws one more frame.
pub fn text_and_actions<R>(
    ui: &mut Ui,
    align: egui::Align,
    text: impl FnOnce(&mut Ui) -> R,
    actions: impl FnOnce(&mut Ui, R),
) {
    const GAP: f32 = 16.0;
    let id = ui.auto_id_with("actions-width");
    let reserved: f32 = ui.ctx().data(|d| d.get_temp(id)).unwrap_or(0.0);
    let right = ui.available_rect_before_wrap().right();
    let width = (ui.available_width() - reserved - GAP).max(80.0);
    let text = ui.allocate_ui_with_layout(
        vec2(width, 0.0),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(width);
            text(ui)
        },
    );
    let text_rect = text.response.rect;
    let area = egui::Rect::from_min_max(
        pos2(text_rect.right() + GAP, text_rect.top()),
        pos2(right, text_rect.bottom()),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(area)
            .layout(egui::Layout::right_to_left(align)),
    );
    actions(&mut child, text.inner);
    let used = child.min_rect();
    // The actions can be taller than the text: keep the next widget below.
    ui.advance_cursor_after_rect(text_rect.union(used));
    if (used.width() - reserved).abs() > 0.5 {
        ui.ctx().data_mut(|d| d.insert_temp(id, used.width()));
        ui.ctx().request_repaint();
    }
}

/// A label for a setting, with a description under it.
/// Returns the id of the title label, so that controls can name themselves with it.
pub fn setting_label(ui: &mut Ui, title: &str, description: &str) -> Id {
    let t = Tokens::of(ui);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        let id = ui
            .label(RichText::new(title).font(medium(13.0)).color(t.text))
            .id;
        ui.label(
            RichText::new(description)
                .font(regular(12.0))
                .color(t.text_faint),
        );
        id
    })
    .inner
}

pub fn separator(ui: &mut Ui) {
    let t = Tokens::of(ui);
    ui.add_space(6.0);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::ZERO, t.separator);
    ui.add_space(6.0);
}
