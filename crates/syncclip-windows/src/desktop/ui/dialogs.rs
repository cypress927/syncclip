use super::*;

impl App {
    pub(super) fn dialog(&mut self, ctx: &Context) {
        let Some(modal) = self.modal else { return };
        if modal != Modal::Invite
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))
        {
            self.modal = None;
            return;
        }
        let title = match modal {
            Modal::Group => "群组成员",
            Modal::Join => "加入群组",
            Modal::Leave => "退出当前群组",
            Modal::Clear => "清空剪贴板",
            Modal::Settings => "设置",
            Modal::Invite => "新设备请求加入",
        };
        let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Middle, Id::new("scrim")));
        painter.rect_filled(ctx.screen_rect(), 0., Color32::from_black_alpha(76));
        egui::Window::new(title)
            .order(egui::Order::Foreground)
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .anchor(Align2::CENTER_CENTER, [0., 0.])
            .frame(Frame::none().fill(WHITE).inner_margin(22.).rounding(14.))
            .show(ctx, |ui| {
                ui.set_width(424.);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).size(21.).strong());
                    if modal != Modal::Invite {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if icon_button(ui, Symbol::Close, "关闭").clicked() {
                                self.modal = None;
                            }
                        });
                    }
                });
                ui.add_space(9.);
                match modal {
                    Modal::Group => self.members(ui),
                    Modal::Join => self.join(ui),
                    Modal::Leave => self.leave(ui),
                    Modal::Clear => self.clear_dialog(ui),
                    Modal::Settings => self.settings(ui),
                    Modal::Invite => self.invite(ui),
                }
            });
    }
    fn members(&mut self, ui: &mut Ui) {
        let model = self.model.clone();
        ui.label(small(format!(
            "群组 {}   ·   {} 台在线，共 {} 台设备",
            model.group.to_ascii_uppercase(),
            self.online(),
            model.peers.len() + 1
        )));
        ui.add_space(4.);
        egui::ScrollArea::vertical()
            .max_height(254.)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let device = |ui: &mut Ui, name: &str, address: &str, online: bool, last: &str| {
                    ui.horizontal(|ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(35., 35.), Sense::hover());
                        ui.painter()
                            .rect_filled(r, 8., if online { MINT } else { SOFT });
                        symbol(
                            ui.painter(),
                            r.center(),
                            20.,
                            if online { GREEN } else { MUTED },
                            Symbol::Device,
                        );
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 3.;
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(name).strong());
                                ui.label(
                                    RichText::new(if online { "在线" } else { "离线" })
                                        .size(12.)
                                        .color(if online { GREEN } else { MUTED }),
                                );
                            });
                            ui.label(small(address));
                            if !online && !last.is_empty() {
                                ui.label(small(format!("最近在线  {last}")));
                            }
                        });
                    });
                };
                device(
                    ui,
                    &format!("{}（本机）", model.device),
                    &model.address,
                    true,
                    "",
                );
                for peer in &model.peers {
                    ui.separator();
                    device(ui, &peer.name, &peer.address, peer.online, &peer.last_seen);
                }
            });
        ui.add_space(8.);
        ui.separator();
        ui.horizontal(|ui| {
            if link(ui, "退出群组", NEGATIVE).clicked() {
                self.modal = Some(Modal::Leave);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "加入其他群组", 115., GREEN).clicked() {
                    self.open_join();
                }
            });
        });
    }
    pub(super) fn busy_files(&self) -> Vec<&str> {
        let mut seen = HashSet::new();
        self.model
            .records
            .iter()
            .flat_map(|r| r.files.iter())
            .filter(|f| active(f.progress.state) && seen.insert(f.digest))
            .map(|f| f.name.as_str())
            .collect()
    }
    fn switch_warning(&self, ui: &mut Ui) -> bool {
        let files = self.busy_files();
        if files.is_empty() {
            return false;
        }
        Frame::none()
            .fill(Color32::from_rgb(255, 247, 230))
            .inner_margin(10.)
            .rounding(7.)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("切换成功后，将取消当前群组未完成的任务。")
                        .size(13.)
                        .color(AMBER),
                );
                ui.add(egui::Label::new(small(files.join("、"))).truncate());
            });
        true
    }
    fn join(&mut self, ui: &mut Ui) {
        ui.label("输入另一台电脑上的 4 位邀请码。对方确认后，本机将退出当前群组并加入新群组。");
        ui.label(small("加入后，本机新复制的内容会自动共享给新群组。"));
        ui.add_space(5.);
        ui.label(small("邀请码"));
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.code)
                .font(FontId::monospace(22.))
                .desired_width(f32::INFINITY)
                .hint_text("0000")
                .char_limit(4)
                .margin(Margin::symmetric(12., 8.)),
        );
        self.code.retain(|c| c.is_ascii_digit());
        ui.label(small("邀请设备地址（可选，留空自动发现）"));
        let address = ui.add(
            egui::TextEdit::singleline(&mut self.address)
                .desired_width(f32::INFINITY)
                .hint_text("IP 地址:端口")
                .char_limit(80)
                .margin(Margin::symmetric(12., 9.)),
        );
        let addr = self.address.trim().to_owned();
        let addr_ok = addr.is_empty()
            || addr
                .parse::<std::net::SocketAddrV4>()
                .is_ok_and(|a| a.port() != 0);
        if !addr_ok {
            ui.label(
                RichText::new("请输入有效的 IPv4 地址和端口。")
                    .color(NEGATIVE)
                    .size(12.5),
            );
        }
        let busy = self.switch_warning(ui);
        ui.add_space(6.);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let valid = self.code.len() == 4 && addr_ok;
            let submit = ui
                .add_enabled_ui(valid, |ui| {
                    button(
                        ui,
                        if busy {
                            "取消任务并换组"
                        } else {
                            "请求加入"
                        },
                        110.,
                        if busy { NEGATIVE } else { GREEN },
                    )
                })
                .inner;
            let enter = ui.input(|i| i.key_pressed(Key::Enter))
                && (edit.lost_focus() || address.lost_focus());
            if valid && (submit.clicked() || (enter && !busy)) {
                let mut value = self.code.clone();
                if !addr.is_empty() {
                    value.push('@');
                    value.push_str(&addr);
                }
                self.send(Action::Join(value));
                self.modal = None;
            }
            if outline(ui, "返回", 70.).clicked() {
                self.modal = None;
            }
        });
    }
    fn leave(&mut self, ui: &mut Ui) {
        ui.label("本机将创建新的个人群组，不再与当前群组同步。已缓存的文件保留在本机。");
        let busy = self.switch_warning(ui);
        ui.add_space(9.);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if button(
                ui,
                if busy {
                    "取消任务并退出群组"
                } else {
                    "退出群组"
                },
                102.,
                NEGATIVE,
            )
            .clicked()
            {
                self.send(Action::Leave);
                self.modal = None;
            }
            if outline(ui, "返回", 68.).clicked() {
                self.modal = None;
            }
        });
    }
    fn clear_dialog(&mut self, ui: &mut Ui) {
        ui.label(format!(
            "将清除本机 {} 条记录和 {} 文件缓存。",
            self.model.records.len(),
            bytes(self.model.cache_bytes)
        ));
        ui.label(small(
            "同时解除本程序持有的剪贴板引用。源文件、已粘贴的副本及其他设备上的记录不受影响。",
        ));
        let files = self.busy_files();
        let busy = !files.is_empty();
        if busy {
            ui.add_space(4.);
            ui.label(RichText::new("以下任务尚未完成").color(AMBER));
            egui::ScrollArea::vertical()
                .max_height(116.)
                .show(ui, |ui| {
                    for name in files {
                        ui.add(egui::Label::new(small(name)).truncate());
                    }
                });
        }
        ui.add_space(9.);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if button(
                ui,
                if busy {
                    "取消任务并清空"
                } else {
                    "清空剪贴板"
                },
                106.,
                NEGATIVE,
            )
            .clicked()
            {
                self.send(Action::Clear { keep_active: false });
                self.modal = None;
            }
            if busy && outline(ui, "保留任务，清空其余", 145.).clicked() {
                self.send(Action::Clear { keep_active: true });
                self.modal = None;
            }
            if outline(ui, "返回", 65.).clicked() {
                self.modal = None;
            }
        });
    }
    fn settings(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(AUTO_APPLY_LABEL).size(15.).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if toggle(ui, self.model.auto_apply).clicked() {
                    self.send(Action::SetAutoApply(!self.model.auto_apply));
                }
            });
        });
        ui.label(small("开启后，其他设备新复制的内容可在本机直接粘贴。关闭后，其他设备的新内容只显示在记录中，不会覆盖本机剪贴板。"));
        ui.label(
            RichText::new("无论开关状态如何，本机新复制的内容都会共享给群组，可能包含密码等敏感信息。请只加入可信群组。")
                .color(AMBER)
                .size(12.5),
        );
        ui.add_space(4.);
        ui.separator();
        ui.add_space(3.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("开机自启").size(15.).strong());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if toggle(ui, self.startup).clicked() {
                    match host::set_startup(!self.startup) {
                        Ok(()) => self.startup = host::startup_enabled(),
                        Err(e) => self.notify(format!("无法更新启动项。{e}")),
                    }
                }
            });
        });
        ui.label(small("登录 Windows 后自动运行，面板收起至托盘。"));
        ui.add_space(4.);
        ui.separator();
        ui.add_space(3.);
        ui.horizontal(|ui| {
            ui.label(RichText::new("文件缓存").size(15.).strong());
            ui.label(small(bytes(self.model.cache_bytes)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if link(ui, "打开接收目录", GREEN).clicked() {
                    self.send(Action::OpenFolder);
                }
            });
        });
        ui.label(small("已拉取的文件会一直保留，直到你清空剪贴板。"));
        ui.add_space(10.);
        ui.horizontal(|ui| {
            if link(ui, "退出 SyncClip", MUTED).clicked() {
                self.closing = true;
                ui.ctx().request_repaint();
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if button(ui, "完成", 78., GREEN).clicked() {
                    self.modal = None;
                }
            });
        });
    }
    fn invite(&mut self, ui: &mut Ui) {
        let Some(request) = self.model.invitation.clone() else {
            self.modal = None;
            return;
        };
        ui.label(RichText::new(&request.name).size(17.).strong());
        ui.label(small(&request.address));
        if !request.verification.is_empty() {
            ui.label("请核对两台电脑上显示的验证码。");
            ui.label(
                RichText::new(&request.verification)
                    .monospace()
                    .size(24.)
                    .color(GREEN),
            );
        }
        ui.label(small("允许后，这台设备也会收到本机新复制的内容。"));
        ui.add_space(7.);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            for accept in [true, false] {
                let answer = if accept {
                    button(ui, "允许加入", 96., GREEN)
                } else {
                    outline(ui, "拒绝", 68.)
                };
                if answer.clicked() {
                    self.send(Action::Decide(request.id.clone(), accept));
                    self.modal = None;
                }
            }
        });
    }
}
