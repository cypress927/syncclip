use super::super::model::FileView;
use super::*;
use chrono::{DateTime, Local};
use syncclip_core::transfers::Control;

fn stamp(ms: i64) -> String {
    DateTime::from_timestamp_millis(ms)
        .map(|t| {
            let local = t.with_timezone(&Local);
            local
                .format(if local.date_naive() == Local::now().date_naive() {
                    "今天  %H:%M"
                } else {
                    "%Y-%m-%d  %H:%M"
                })
                .to_string()
        })
        .unwrap_or_default()
}

fn matches(r: &RecordView, needle: &str) -> bool {
    needle.is_empty()
        || r.source.to_lowercase().contains(needle)
        || r.text
            .as_ref()
            .is_some_and(|s| s.to_lowercase().contains(needle))
        || r.files
            .iter()
            .any(|f| f.name.to_lowercase().contains(needle))
}

fn preview_text(text: &str, full: bool) -> &str {
    let mut lines = 1;
    let max_chars = if full { 32_768 } else { 180 };
    for (i, (offset, c)) in text.char_indices().enumerate() {
        if i == max_chars || (!full && c == '\n' && lines >= 3) {
            return &text[..offset];
        }
        if c == '\n' {
            lines += 1;
        }
    }
    text
}

fn empty(ui: &mut Ui, blank: bool, auto_apply: bool) {
    let height = ui.available_height();
    ui.add_space(((height - 178.) * 0.42).max(2.));
    ui.vertical_centered(|ui| {
        let (r, _) = ui.allocate_exact_size(vec2(174., 101.), Sense::hover());
        let c = r.center();
        let p = ui.painter();
        p.circle_filled(c, 48., Color32::from_rgb(241, 249, 247));
        for (dx, dy, radius) in [
            (-74., 9., 2.),
            (55., -29., 3.),
            (70., -8., 1.8),
            (-49., -33., 2.5),
            (49., 33., 2.),
        ] {
            p.circle_filled(c + vec2(dx, dy), radius, Color32::from_rgb(171, 213, 202));
        }
        let left = Rect::from_center_size(c + vec2(-20., -7.), vec2(65., 49.));
        p.rect_filled(left, 9., WHITE);
        p.rect_stroke(
            left,
            9.,
            Stroke::new(1.7_f32, Color32::from_rgb(132, 174, 167)),
        );
        for (dy, w) in [(13., 34.), (22., 25.), (31., 32.)] {
            let a = left.min + vec2(11., dy);
            p.line_segment(
                [a, a + vec2(w, 0.)],
                Stroke::new(2_f32, Color32::from_rgb(169, 197, 192)),
            );
        }
        let right = Rect::from_center_size(c + vec2(19., 7.), vec2(57., 55.));
        p.rect_filled(right, 10., MINT);
        p.rect_stroke(right, 10., Stroke::new(1.7_f32, GREEN));
        symbol(
            p,
            right.center(),
            28.,
            GREEN,
            if blank {
                Symbol::Transfer
            } else {
                Symbol::Search
            },
        );
        ui.add_space(5.);
        ui.label(
            RichText::new(if blank {
                "还没有剪贴板记录"
            } else {
                "没有匹配的记录"
            })
            .strong()
            .size(17.),
        );
        ui.add_space(1.);
        ui.label(
            RichText::new(if blank {
                "在任一群组设备上复制，或将文件拖到这里。"
            } else {
                "试试其他分类或搜索词"
            })
            .color(MUTED)
            .size(14.),
        );
        if blank {
            ui.label(small(if auto_apply {
                "其他设备复制后，在本机按 Ctrl+V 即可粘贴。"
            } else {
                "要粘贴其他设备的内容，请先在记录中点击「复制」或「复制引用」。"
            }));
        }
    });
}

use egui::Rect;

impl App {
    pub(super) fn records(&mut self, ui: &mut Ui) {
        let model = self.model.clone();
        let needle = self.search.trim().to_lowercase();
        let filter = self.filter;
        let mut results = model
            .records
            .iter()
            .filter(|r| filter.matches(r) && matches(r, &needle))
            .peekable();
        if results.peek().is_none() {
            empty(
                ui,
                model.records.is_empty() && needle.is_empty() && self.filter == Filter::All,
                model.auto_apply,
            );
            return;
        }
        let mut scroll = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .id_salt("history");
        if std::mem::take(&mut self.seek_top) {
            scroll = scroll.vertical_scroll_offset(0.);
        }
        scroll.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.;
            ui.set_width((ui.available_width() - 6.).max(250.));
            let mut selected_click = false;
            for row in results.by_ref().take(self.limit) {
                ui.push_id(&row.id, |ui| {
                    let r = Frame::none()
                        .fill(WHITE)
                        .stroke(Stroke::new(1_f32, LINE))
                        .rounding(11.)
                        .inner_margin(Margin::symmetric(14., 12.))
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 8.;
                            self.record(ui, row);
                        })
                        .response;
                    if r.contains_pointer()
                        && self.selected.as_ref().is_some_and(|(id, _)| id == &row.id)
                    {
                        selected_click = true;
                    }
                });
            }
            if results.peek().is_some() {
                ui.vertical_centered(|ui| {
                    if outline(ui, "显示更多记录", 132.).clicked() {
                        self.limit += 64;
                    }
                });
            }
            if !selected_click && ui.input(|i| i.pointer.any_pressed()) {
                self.selected = None;
            }
        });
    }

    fn record(&mut self, ui: &mut Ui, row: &RecordView) {
        let (symbol_type, category) = if row.text.is_some() {
            (Symbol::Text, "文字")
        } else if row.image.is_some() {
            (Symbol::Picture, "图片")
        } else {
            (Symbol::File, "文件")
        };
        let reference = row.files.iter().any(|f| f.progress.state != State::Cached);
        let available = row.files.iter().all(|f| f.available);
        let local = row.local;
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(18., 25.), Sense::hover());
            symbol(ui.painter(), r.center(), 17., GREEN, symbol_type);
            ui.label(RichText::new(category).size(13.).color(GREEN));
            ui.label(small("·"));
            let source = if local {
                format!("{}（本机）", row.source)
            } else {
                row.source.clone()
            };
            let w = (ui.available_width() - 224.).max(48.);
            ui.allocate_ui_with_layout(vec2(w, 25.), Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(small(&source)).truncate())
                    .on_hover_text(&source);
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let selection = self.selected.as_ref().filter(|s| s.0 == row.id);
                let label = if reference { "复制引用" } else { "复制" };
                let response = ui
                    .add_enabled(
                        available,
                        egui::Button::new(RichText::new(label).size(13.).color(GREEN))
                            .fill(MINT)
                            .min_size(vec2(80., 29.))
                            .rounding(7.),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                let tip = if selection.is_some() {
                    "复制选中的文字"
                } else if reference {
                    "粘贴时拉取尚未缓存的文件"
                } else {
                    "复制到本机剪贴板"
                };
                if response.on_hover_text(tip).clicked() {
                    self.send(Action::Copy(row.id.clone(), selection.map(|s| s.1.clone())));
                }
                ui.add_space(1.);
                ui.label(small(stamp(row.timestamp_ms)));
            });
        });
        if let Some(text) = &row.text {
            self.text(ui, row, text);
        } else if let Some(bytes) = &row.image {
            self.thumbnail(ui, &row.id, 0, bytes, vec2(172., 106.));
        } else if row.files.len() == 1 {
            self.file(ui, row, 0, &row.files[0]);
        } else {
            let total = row
                .files
                .iter()
                .fold(0u64, |n, f| n.saturating_add(f.progress.total));
            let done = row
                .files
                .iter()
                .fold(0u64, |n, f| n.saturating_add(f.progress.done));
            let busy = row.files.iter().any(|f| active(f.progress.state));
            let open = self.expanded.contains(&row.id);
            ui.horizontal(|ui| {
                ui.label(RichText::new(format!("{} 个文件", row.files.len())).strong());
                ui.label(small(if busy {
                    format!("{} / {}", bytes(done), bytes(total))
                } else {
                    bytes(total)
                }));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if link(ui, if open { "收起" } else { "展开全部" }, GREEN).clicked() {
                        self.expand(&row.id);
                    }
                });
            });
            if !open && !busy {
                let summary = row
                    .files
                    .iter()
                    .take(3)
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                ui.add(egui::Label::new(small(summary)).truncate());
            }
            for (index, file) in row
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| open || active(f.progress.state) || f.error.is_some())
            {
                ui.separator();
                self.file(ui, row, index, file);
            }
        }
    }

    fn expand(&mut self, id: &str) {
        if !self.expanded.remove(id) {
            self.expanded.insert(id.to_owned());
        }
    }
    fn text(&mut self, ui: &mut Ui, row: &RecordView, text: &str) {
        let full = self.expanded.contains(&row.id);
        let mut preview = preview_text(text, full);
        let truncated = preview.len() < text.len();
        let edit = |ui: &mut Ui| {
            let output = egui::TextEdit::multiline(&mut preview)
                .id_salt("text")
                .desired_width(ui.available_width())
                .margin(egui::Margin::same(0.))
                .frame(false)
                .desired_rows(1)
                .show(ui);
            if output.response.has_focus() {
                self.selected = output.cursor_range.and_then(|range| {
                    let r = range.as_sorted_char_range();
                    (!r.is_empty()).then(|| {
                        (
                            row.id.clone(),
                            preview.chars().skip(r.start).take(r.len()).collect(),
                        )
                    })
                });
            }
        };
        if full {
            egui::ScrollArea::vertical()
                .id_salt("full-text")
                .max_height(270.)
                .drag_to_scroll(false)
                .show(ui, edit);
        } else {
            ui.scope(edit);
        }
        if full || truncated {
            ui.horizontal(|ui| {
                if link(ui, if full { "收起" } else { "展开文字" }, GREEN).clicked() {
                    self.expand(&row.id);
                    self.selected = None;
                }
                if full && truncated {
                    ui.label(small("仅预览前 32,768 个字符，未选中时复制全文。"));
                }
            });
        }
    }
    fn file(&mut self, ui: &mut Ui, row: &RecordView, index: usize, file: &FileView) {
        let p = file.progress;
        let state = match p.state {
            _ if !file.available => "不可用",
            State::Cached if row.local => "本机文件",
            State::Cached => "已缓存",
            State::Remote if p.cancelled => "已取消",
            State::Remote => "未拉取",
            State::Paused => "已暂停",
            State::Running => "拉取中",
            State::WaitingForSource => "等待来源上线",
        };
        let color = match p.state {
            _ if !file.available => NEGATIVE,
            State::Paused | State::WaitingForSource => AMBER,
            State::Running | State::Cached => GREEN,
            _ => MUTED,
        };
        ui.horizontal(|ui| {
            if let Some(bytes) = &file.thumbnail {
                self.thumbnail(ui, &row.id, index, bytes, vec2(47., 47.));
            } else {
                let (r, _) = ui.allocate_exact_size(vec2(47., 47.), Sense::hover());
                ui.painter().rect_filled(r, 8., SOFT);
                symbol(ui.painter(), r.center(), 23., MUTED, Symbol::File);
            }
            ui.add_space(2.);
            let controls = match p.state {
                _ if !file.available => 0.,
                State::Cached => 0.,
                State::Remote => 65.,
                _ => 112.,
            };
            let width = (ui.available_width() - controls - 9.).max(80.);
            ui.allocate_ui_with_layout(vec2(width, 45.), Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 4.;
                ui.add(egui::Label::new(RichText::new(&file.name).size(14.5).strong()).truncate())
                    .on_hover_text(&file.name);
                let size = if active(p.state) {
                    format!(
                        "{} / {}   ·   {}%",
                        bytes(p.done),
                        bytes(p.total),
                        100 * u128::from(p.done) / u128::from(p.total.max(1))
                    )
                } else {
                    bytes(p.total)
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{state}   ·   {size}"))
                            .color(color)
                            .size(12.5),
                    )
                    .truncate(),
                );
            });
            if controls > 0. {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    for &control in p.state.controls().iter().rev() {
                        let clicked = match control {
                            Control::Pull => outline(ui, "拉取", 62.),
                            Control::Pause => outline(ui, "暂停", 59.),
                            Control::Resume => outline(ui, "继续", 59.),
                            Control::Cancel => link(ui, "取消", MUTED),
                        }
                        .clicked();
                        if clicked {
                            self.send(Action::Transfer(row.id.clone(), index, control));
                        }
                    }
                });
            }
        });
        if active(p.state) {
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 5.), Sense::hover());
            ui.painter().rect_filled(r, 3., SOFT);
            let t = (p.done as f64 / p.total.max(1) as f64).clamp(0., 1.) as f32;
            ui.painter().rect_filled(
                Rect::from_min_size(r.min, vec2(r.width() * t, 5.)),
                3.,
                color,
            );
        }
        if let Some(error) = &file.error {
            ui.label(RichText::new(error).size(12.5).color(NEGATIVE));
        }
    }
    fn thumbnail(&mut self, ui: &mut Ui, id: &str, index: usize, data: &[u8], size: egui::Vec2) {
        let (r, _) = ui.allocate_exact_size(size, Sense::hover());
        if !ui.is_rect_visible(r) {
            return;
        }
        if self.previews.len() > 256 {
            self.previews.clear();
        }
        let texture = self
            .previews
            .entry((id.to_owned(), index))
            .or_insert_with(|| {
                let image = image::load_from_memory(data).ok()?.into_rgba8();
                let dims = [image.width() as usize, image.height() as usize];
                Some(ui.ctx().load_texture(
                    format!("{id}:{index}"),
                    egui::ColorImage::from_rgba_unmultiplied(dims, image.as_raw()),
                    egui::TextureOptions::LINEAR,
                ))
            });
        ui.painter().rect_filled(r, 7., SOFT);
        if let Some(t) = texture {
            let s = t.size_vec2();
            let scale = (size.x / s.x).min(size.y / s.y);
            let target = Rect::from_center_size(r.center(), s * scale);
            ui.painter().image(
                t.id(),
                target,
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                WHITE,
            );
        } else {
            symbol(ui.painter(), r.center(), 23., MUTED, Symbol::Picture);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn text_preview_never_splits_utf8() {
        let text = "名📁".repeat(120);
        assert_eq!(preview_text(&text, false), "名📁".repeat(90));
        assert_eq!(preview_text("一\n二\n三\n四", false), "一\n二\n三");
        assert_eq!(preview_text("一\n二\n三\n四", true), "一\n二\n三\n四");
    }
}
