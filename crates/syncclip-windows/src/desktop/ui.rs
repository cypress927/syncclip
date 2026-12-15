mod dialogs;
mod host;
mod records;
mod style;
#[cfg(test)]
mod tests;

use super::model::{Action, RecordView, View};
use eframe::egui::{
    self, Align, Align2, Color32, Context, FontId, Frame, Id, Key, Layout, Margin, RichText, Sense,
    Stroke, TextureHandle, Ui, ViewportCommand, pos2, vec2,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        mpsc::{Receiver, Sender},
    },
    time::{Duration, Instant},
};
use style::*;
use syncclip_core::transfers::State;

pub fn run(
    rx: Receiver<View>,
    tx: Sender<Action>,
    hidden: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let logo = style::logo();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("SyncClip")
            .with_inner_size([860., 656.])
            .with_min_inner_size([720., 554.])
            .with_icon(logo.clone())
            .with_active(!hidden)
            .with_visible(!hidden),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "SyncClip",
        options,
        Box::new(move |cc| {
            configure(&cc.egui_ctx);
            let host = host::Desktop::new(cc, rx, tx.clone(), &logo)?;
            Ok(Box::new(Window {
                host,
                first_hidden: hidden,
                panel: App::new(&cc.egui_ctx, tx, logo, host::startup_enabled()),
            }))
        }),
    )?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Filter {
    All,
    Text,
    Files,
    Images,
    Active,
}
impl Filter {
    const ITEMS: [(Self, Symbol, &'static str); 5] = [
        (Self::All, Symbol::All, "全部记录"),
        (Self::Text, Symbol::Text, "文字"),
        (Self::Files, Symbol::File, "文件"),
        (Self::Images, Symbol::Picture, "图片"),
        (Self::Active, Symbol::Transfer, "传输中"),
    ];
    fn matches(self, r: &RecordView) -> bool {
        match self {
            Self::All => true,
            Self::Text => r.text.is_some(),
            Self::Files => !r.files.is_empty(),
            Self::Images => r.image.is_some() || r.files.iter().any(|f| f.thumbnail.is_some()),
            Self::Active => r.files.iter().any(|f| active(f.progress.state)),
        }
    }
}
fn active(s: State) -> bool {
    matches!(s, State::Running | State::WaitingForSource | State::Paused)
}

#[derive(Clone, Copy, PartialEq)]
enum Modal {
    Group,
    Join,
    Leave,
    Clear,
    Settings,
    Invite,
}
struct Window {
    host: host::Desktop,
    first_hidden: bool,
    panel: App,
}
struct App {
    tx: Sender<Action>,
    logo: TextureHandle,
    model: Arc<View>,
    filter: Filter,
    search: String,
    modal: Option<Modal>,
    code: String,
    address: String,
    toast: Option<(Instant, String)>,
    last_notice: Option<u64>,
    startup: bool,
    closing: bool,
    expanded: HashSet<String>,
    previews: HashMap<(String, usize), Option<TextureHandle>>,
    selected: Option<(String, String)>,
    limit: usize,
    seek_top: bool,
}

impl App {
    fn new(ctx: &Context, tx: Sender<Action>, logo: egui::IconData, startup: bool) -> Self {
        let logo = ctx.load_texture(
            "SyncClip",
            egui::ColorImage::from_rgba_unmultiplied([64, 64], &logo.rgba),
            egui::TextureOptions::LINEAR,
        );
        Self {
            tx,
            logo,
            startup,
            model: Arc::new(View::default()),
            filter: Filter::All,
            search: String::new(),
            modal: None,
            code: String::new(),
            address: String::new(),
            toast: None,
            last_notice: None,
            closing: false,
            expanded: HashSet::new(),
            previews: HashMap::new(),
            selected: None,
            limit: 64,
            seek_top: false,
        }
    }
    fn send(&self, action: Action) {
        let _ = self.tx.send(action);
    }
    fn online(&self) -> usize {
        1 + self.model.peers.iter().filter(|p| p.online).count()
    }
    fn notify(&mut self, text: impl Into<String>) {
        self.toast = Some((Instant::now(), text.into()));
    }
    fn receive(&mut self, view: View) {
        if let Some((serial, ref message)) = view.notice
            && self.last_notice != Some(serial)
        {
            self.notify(message.clone());
            self.last_notice = Some(serial);
        }
        if view.invitation.as_ref().map(|i| &i.id) != self.model.invitation.as_ref().map(|i| &i.id)
        {
            self.modal = view.invitation.as_ref().map(|_| Modal::Invite);
        }
        if view.group != self.model.group {
            self.code.clear();
            self.address.clear();
            if self.modal != Some(Modal::Invite) {
                self.modal = None;
            }
        }
        if view.records.len() < self.model.records.len() {
            self.previews.clear();
            self.expanded.clear();
            self.selected = None;
            self.limit = 64;
        }
        self.model = Arc::new(view);
    }
    fn open_join(&mut self) {
        self.code.clear();
        self.address.clear();
        self.modal = Some(Modal::Join);
    }
    fn choose_filter(&mut self, filter: Filter) {
        self.filter = filter;
        self.limit = 64;
        self.seek_top = true;
        self.selected = None;
    }
    fn sidebar(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 5.;
        ui.add_space(6.);
        ui.horizontal(|ui| {
            ui.add_space(4.);
            ui.image((self.logo.id(), vec2(32., 32.)));
            ui.label(RichText::new("SyncClip").size(23.).strong().color(INK));
        });
        ui.add_space(14.);
        let model = self.model.clone();
        let group = if model.group.len() == 16 && model.group.bytes().all(|c| c.is_ascii_hexdigit())
        {
            format!("群组 · {}", model.group[..6].to_ascii_uppercase())
        } else if model.group.is_empty() {
            "我的群组".to_owned()
        } else {
            model.group.clone()
        };
        Frame::none()
            .fill(WHITE)
            .stroke(Stroke::new(1_f32, LINE))
            .rounding(12.)
            .inner_margin(12.)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(18., 18.), Sense::hover());
                    symbol(ui.painter(), r.center(), 18., GREEN, Symbol::Group);
                    if ui
                        .add(
                            egui::Label::new(RichText::new(group).strong().size(14.))
                                .truncate()
                                .selectable(false)
                                .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("查看群组成员")
                        .clicked()
                    {
                        self.modal = Some(Modal::Group);
                    }
                });
                ui.horizontal(|ui| {
                    let (r, _) = ui.allocate_exact_size(vec2(10., 16.), Sense::hover());
                    ui.painter().circle_filled(r.center(), 3.5, GREEN);
                    if link(ui, &format!("{} 台在线", self.online()), GREEN).clicked() {
                        self.modal = Some(Modal::Group);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if link(ui, "成员", MUTED).clicked() {
                            self.modal = Some(Modal::Group);
                        }
                    });
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(small("本机邀请码"));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if icon_button(ui, Symbol::Refresh, "刷新邀请码，10 分钟内有效").clicked()
                        {
                            self.send(Action::RefreshCode);
                        }
                    });
                });
                let code = if model.code.is_empty() {
                    "----"
                } else {
                    &model.code
                };
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.;
                    let width = (ui.available_width() - 15.) / 4.;
                    for digit in code.chars().take(4) {
                        let (r, _) = ui.allocate_exact_size(vec2(width, 36.), Sense::hover());
                        ui.painter().rect_filled(r, 7., SOFT);
                        ui.painter().text(
                            r.center(),
                            Align2::CENTER_CENTER,
                            digit,
                            FontId::monospace(21.),
                            INK,
                        );
                    }
                })
                .response
                .on_hover_text("在另一台电脑上输入，10 分钟内有效");
                ui.add_space(2.);
                if outline(ui, "加入群组", ui.available_width()).clicked() {
                    self.open_join();
                }
            });
        ui.add_space(9.);
        ui.spacing_mut().item_spacing.y = 3.;
        for (filter, kind, title) in Filter::ITEMS {
            let selected = self.filter == filter;
            let count = model.records.iter().filter(|r| filter.matches(r)).count();
            let (rect, response) =
                ui.allocate_exact_size(vec2(ui.available_width(), 36.), Sense::click());
            let color = if selected { GREEN } else { MUTED };
            if selected || response.hovered() {
                ui.painter()
                    .rect_filled(rect, 8., if selected { MINT } else { WHITE });
            }
            symbol(
                ui.painter(),
                pos2(rect.left() + 20., rect.center().y),
                18.,
                color,
                kind,
            );
            ui.painter().text(
                pos2(rect.left() + 39., rect.center().y),
                Align2::LEFT_CENTER,
                title,
                FontId::proportional(14.),
                if selected { GREEN } else { INK },
            );
            ui.painter().text(
                pos2(rect.right() - 12., rect.center().y),
                Align2::RIGHT_CENTER,
                count,
                FontId::proportional(13.),
                color,
            );
            if response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                self.choose_filter(filter);
            }
        }
        ui.add_space((ui.available_height() - 60.).max(3.));
        ui.separator();
        let (rect, response) =
            ui.allocate_exact_size(vec2(ui.available_width(), 43.), Sense::click());
        if response.hovered() {
            ui.painter().rect_filled(rect, 8., WHITE);
        }
        let p = ui.painter();
        symbol(
            p,
            pos2(rect.left() + 19., rect.center().y),
            20.,
            MUTED,
            Symbol::Settings,
        );
        p.text(
            pos2(rect.left() + 38., rect.center().y),
            Align2::LEFT_CENTER,
            "设置",
            FontId::proportional(14.),
            INK,
        );
        p.text(
            pos2(rect.right() - 8., rect.center().y),
            Align2::RIGHT_CENTER,
            if model.enabled {
                "已接入"
            } else {
                "手动模式"
            },
            FontId::proportional(12.),
            if model.enabled { GREEN } else { MUTED },
        );
        if response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("接入系统剪贴板和开机自启")
            .clicked()
        {
            self.modal = Some(Modal::Settings);
        }
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.heading(RichText::new("剪贴板").size(24.).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.model.enabled && button(ui, "分享当前剪贴板", 138., GREEN).clicked()
                {
                    self.send(Action::Share);
                }
                if self.model.enabled {
                    let r = ui
                        .add(
                            egui::Label::new(RichText::new("已接入系统剪贴板").color(GREEN))
                                .sense(Sense::click()),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand);
                    ui.painter().circle_filled(
                        pos2(r.rect.left() - 11., r.rect.center().y),
                        4.,
                        GREEN,
                    );
                    if r.clicked() {
                        self.modal = Some(Modal::Settings);
                    }
                }
            });
        });
        ui.add_space(8.);
        ui.horizontal(|ui| {
            let width = ui.available_width() - 126.;
            Frame::none()
                .fill(WHITE)
                .rounding(8.)
                .stroke(Stroke::new(1_f32, LINE))
                .inner_margin(Margin::symmetric(9., 3.))
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(18., 28.), Sense::hover());
                        symbol(ui.painter(), r.center(), 17., MUTED, Symbol::Search);
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.search)
                                .id(Id::new("history-search"))
                                .desired_width(width - 63.)
                                .frame(false)
                                .hint_text("搜索文字、文件名或设备")
                                .char_limit(192),
                        );
                        if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, Key::F)) {
                            edit.request_focus();
                        }
                        if edit.changed() {
                            self.limit = 64;
                            self.seek_top = true;
                        }
                        if !self.search.is_empty()
                            && icon_button(ui, Symbol::Close, "清除搜索").clicked()
                        {
                            self.search.clear();
                            self.seek_top = true;
                        }
                    });
                });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let empty = self.model.records.is_empty() && self.model.cache_bytes == 0;
                let (r, response) = ui.allocate_exact_size(vec2(94., 32.), Sense::click());
                let color = if empty {
                    Color32::from_rgb(156, 170, 181)
                } else if response.hovered() {
                    NEGATIVE
                } else {
                    MUTED
                };
                symbol(
                    ui.painter(),
                    pos2(r.left() + 10., r.center().y),
                    17.,
                    color,
                    Symbol::Trash,
                );
                ui.painter().text(
                    r.right_center(),
                    Align2::RIGHT_CENTER,
                    "清空剪贴板",
                    FontId::proportional(13.),
                    color,
                );
                if !empty
                    && response
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    self.modal = Some(Modal::Clear);
                }
            });
        });
        if !self.model.joining.is_empty() {
            Frame::none()
                .fill(MINT)
                .rounding(7.)
                .inner_margin(8.)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(&self.model.joining).color(GREEN));
                });
        }
        ui.add_space(6.);
    }

    fn status(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(17., 23.), Sense::hover());
            symbol(ui.painter(), r.center(), 16., MUTED, Symbol::Device);
            ui.allocate_ui_with_layout(
                vec2(ui.available_width() - 170., 20.),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.add(
                        egui::Label::new(small(format!("{}  ·  本机", self.model.device)))
                            .truncate(),
                    );
                },
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if link(
                    ui,
                    &format!("缓存  {}", bytes(self.model.cache_bytes)),
                    MUTED,
                )
                .on_hover_text("打开接收目录")
                .clicked()
                {
                    self.send(Action::OpenFolder);
                }
                let (r, _) = ui.allocate_exact_size(vec2(16., 20.), Sense::hover());
                symbol(ui.painter(), r.center(), 16., MUTED, Symbol::Folder);
            });
        });
    }
    fn toast(&mut self, ctx: &Context) {
        if let Some((instant, text)) = &self.toast {
            let Some(remaining) = Duration::from_secs(5).checked_sub(instant.elapsed()) else {
                self.toast = None;
                return;
            };
            ctx.request_repaint_after(remaining);
            egui::Area::new(Id::new("notice"))
                .anchor(Align2::CENTER_BOTTOM, [0., -46.])
                .order(egui::Order::Tooltip)
                .interactable(false)
                .show(ctx, |ui| {
                    Frame::none()
                        .fill(INK)
                        .rounding(9.)
                        .inner_margin(Margin::symmetric(16., 10.))
                        .show(ui, |ui| {
                            ui.set_max_width(460.);
                            ui.label(RichText::new(text).color(WHITE).size(13.));
                        });
                });
        }
    }
}

impl eframe::App for Window {
    fn update(&mut self, ctx: &Context, _: &mut eframe::Frame) {
        if let Some(view) = self.host.latest() {
            self.panel.receive(view);
        }
        if self.host.exiting() || self.panel.closing {
            ctx.send_viewport_cmd(ViewportCommand::Close);
            return;
        }
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.host.hide();
        } else if std::mem::take(&mut self.first_hidden)
            && self.panel.model.invitation.is_none()
            && self.panel.model.reveal == 0
        {
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        }
        self.panel.paint(ctx);
        self.host.allow_manual_paste(self.panel.manual_paste(ctx));
    }
}

impl App {
    fn manual_paste(&self, ctx: &Context) -> bool {
        self.modal.is_none()
            && !self.model.enabled
            && !ctx.memory(|m| m.has_focus(Id::new("history-search")))
    }
    fn paint(&mut self, ctx: &Context) {
        if self.modal.is_none() {
            let paths: Vec<_> = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|d| d.path.clone())
                    .collect()
            });
            if !paths.is_empty() {
                self.send(Action::ShareFiles(paths));
            }
            if self.manual_paste(ctx)
                && ctx.input(|i| i.events.iter().any(|e| matches!(e, egui::Event::Paste(_))))
            {
                self.send(Action::Share);
            }
            if let Some((id, selection)) = &self.selected
                && ctx.input_mut(|i| {
                    let n = i.events.len();
                    i.events.retain(|e| !matches!(e, egui::Event::Copy));
                    n != i.events.len()
                })
            {
                self.send(Action::Copy(id.clone(), Some(selection.clone())));
            }
        }
        let disabled = self.modal.is_some();
        egui::SidePanel::left("navigation")
            .resizable(false)
            .exact_width(204.)
            .frame(
                Frame::none()
                    .fill(SOFT)
                    .inner_margin(Margin::symmetric(15., 15.)),
            )
            .show(ctx, |ui| {
                if disabled {
                    ui.disable();
                }
                self.sidebar(ui);
            });
        egui::TopBottomPanel::bottom("status")
            .show_separator_line(true)
            .frame(
                Frame::none()
                    .fill(WHITE)
                    .inner_margin(Margin::symmetric(23., 8.)),
            )
            .show(ctx, |ui| {
                if disabled {
                    ui.disable();
                }
                self.status(ui);
            });
        egui::CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(WHITE)
                    .inner_margin(Margin::symmetric(23., 22.)),
            )
            .show(ctx, |ui| {
                if disabled {
                    ui.disable();
                }
                self.header(ui);
                self.records(ui);
            });
        if self.modal.is_some() {
            self.dialog(ctx);
        }
        self.toast(ctx);
        if self.modal.is_none() && ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("drop")));
            let r = ctx.screen_rect().shrink(12.);
            p.rect_filled(r, 13., Color32::from_rgba_unmultiplied(233, 250, 245, 245));
            p.rect_stroke(r, 13., Stroke::new(2_f32, GREEN));
            p.text(
                r.center(),
                Align2::CENTER_CENTER,
                "松开后分享到当前群组",
                FontId::proportional(21.),
                GREEN,
            );
        }
    }
}
