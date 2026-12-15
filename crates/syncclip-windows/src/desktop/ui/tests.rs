use super::*;
use crate::model::{FileView, Invitation};
use egui::{RawInput, Rect, Shape};
use std::sync::mpsc;
use syncclip_core::{session::Progress, transfers::Control};
fn view(state: State) -> View {
    let f = FileView {
        available: true,
        digest: [1; 32],
        name: "三分钟宣传片 2026.mp4".into(),
        progress: Progress {
            state,
            done: 1000,
            total: 1048576,
            cancelled: false,
        },
        thumbnail: None,
        error: None,
    };
    let file = RecordView {
        id: "remote".into(),
        source: "书房工作站".into(),
        timestamp_ms: 1733082100000,
        files: vec![f],
        ..Default::default()
    };
    let text = RecordView {
        id: "text".into(),
        source: "本机".into(),
        local: true,
        timestamp_ms: 1733082120000,
        text: Some("这是一段中文。".into()),
        ..Default::default()
    };
    View {
        group: "我的群组".into(),
        code: "0012".into(),
        device: "台式机".into(),
        address: "192.168.1.2:8282".into(),
        records: vec![file, text],
        ..Default::default()
    }
}
struct Render {
    app: App,
    events: Receiver<Action>,
    ctx: Context,
}
impl Render {
    fn new() -> Self {
        let (tx, events) = mpsc::channel();
        let ctx = Context::default();
        configure(&ctx);
        let app = App::new(&ctx, tx, style::logo(), false);
        Self { app, events, ctx }
    }
    fn draw(&mut self, events: Vec<egui::Event>) -> Vec<(String, Rect)> {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(720., 554.));
        let output = self.ctx.run(
            RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ctx| self.app.paint(ctx),
        );
        let mut labels = Vec::new();
        for shape in output.shapes {
            if let Shape::Text(label) = shape.shape {
                let text = label.galley.text().to_owned();
                let rect = label.visual_bounding_rect();
                if !text.is_empty() {
                    labels.push((text, rect));
                }
            }
        }
        labels
    }
    fn layout(&mut self) -> Vec<(String, Rect)> {
        self.draw(vec![]);
        self.draw(vec![])
    }
    fn find(&mut self, name: &str) -> Rect {
        let labels = self.layout();
        labels
            .iter()
            .find(|(name_, _)| name_ == name)
            .unwrap_or_else(|| panic!("Missing {name} in {labels:?}"))
            .1
    }
    fn click(&mut self, name: &str) {
        let pos = self.find(name).center();
        for pressed in [true, false] {
            self.draw(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
        }
    }
}

#[test]
fn desktop_actions_follow_one_record_across_states() {
    let mut render = Render::new();
    render.app.receive(view(State::Remote));
    assert!(render.find("设置").bottom() < 545.);
    assert!((render.find("加入群组").center().x - 102.).abs() < 4.);
    render.click("复制引用");
    assert!(matches!(render.events.try_recv(),Ok(Action::Copy(id,None)) if id=="remote"));
    for (s, label, expected) in [
        (State::Remote, "拉取", Control::Pull),
        (State::Running, "暂停", Control::Pause),
        (State::Paused, "继续", Control::Resume),
        (State::WaitingForSource, "取消", Control::Cancel),
    ] {
        render.app.receive(view(s));
        render.click(label);
        assert!(
            matches!(render.events.try_recv(),Ok(Action::Transfer(id,0,control)) if control==expected&&id=="remote")
        );
    }
    render.app.receive(view(State::Cached));
    assert!(
        !render
            .layout()
            .iter()
            .any(|(label, _)| label == "复制引用" || label == "拉取")
    );
    render.click("复制");
    assert!(matches!(render.events.try_recv(),Ok(Action::Copy(id,None)) if id=="remote"));
}

#[test]
fn clear_and_pairing_require_explicit_decisions() {
    let mut render = Render::new();
    render.app.receive(view(State::Paused));
    render.click("清空剪贴板");
    assert!(render.events.try_recv().is_err());
    render.click("保留任务，清空其余");
    assert!(matches!(
        render.events.try_recv(),
        Ok(Action::Clear { keep_active: true })
    ));
    render.click("加入群组");
    render.app.code = "0007".into();
    render.app.address = "192.168.1.5:5000".into();
    render.click("取消任务并换组");
    assert!(matches!(render.events.try_recv(),Ok(Action::Join(v)) if v=="0007@192.168.1.5:5000"));
    let mut v = view(State::Paused);
    v.invitation = Some(Invitation {
        id: "one".into(),
        name: "工作电脑".into(),
        address: "192.168.0.10:5".into(),
        verification: "123456".into(),
    });
    render.app.receive(v);
    render.click("拒绝");
    assert!(matches!(render.events.try_recv(),Ok(Action::Decide(id,false)) if id=="one"));
}

#[test]
fn stale_sources_hide_pull_and_shared_tasks_have_one_confirmation() {
    let mut render = Render::new();
    let mut v = view(State::Remote);
    v.records[0].files[0].available = false;
    v.records[0].files[0].error = Some("已退出来源群组".into());
    render.app.receive(v);
    render.click("复制引用");
    assert!(render.events.try_recv().is_err());
    assert!(!render.layout().iter().any(|(label, _)| label == "拉取"));
    let mut v = view(State::Paused);
    let mut second = v.records[0].clone();
    second.id = "duplicate".into();
    second.files[0].name = "同一内容的新文件名".into();
    v.records.push(second);
    render.app.receive(v);
    assert_eq!(render.app.busy_files(), ["三分钟宣传片 2026.mp4"]);
    render.click("清空剪贴板");
    render.click("取消任务并清空");
    assert!(matches!(
        render.events.try_recv(),
        Ok(Action::Clear { keep_active: false })
    ));
}

#[test]
fn manual_paste_never_shares_search_input_or_duplicates_integration() {
    let mut render = Render::new();
    render.app.receive(view(State::Remote));
    render.layout();
    render.draw(vec![egui::Event::Paste("内容".to_owned())]);
    assert!(matches!(render.events.try_recv(), Ok(Action::Share)));
    render.click("搜索文字、文件名或设备");
    render.draw(vec![egui::Event::Paste("工作站".to_owned())]);
    assert_eq!(render.app.search, "工作站");
    assert!(render.events.try_recv().is_err());
    let mut v = view(State::Remote);
    v.enabled = true;
    render.app.receive(v);
    render.click("全部记录");
    render.draw(vec![egui::Event::Paste("内容".to_owned())]);
    assert!(render.events.try_recv().is_err());
}

#[test]
fn selected_text_and_button_use_the_same_copy_action() {
    let mut render = Render::new();
    render.app.receive(view(State::Remote));
    let rect = render.find("这是一段中文。");
    let start = pos2(rect.left() + 1., rect.center().y);
    let end = pos2(rect.center().x, rect.center().y);
    let click = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: Default::default(),
    };
    render.draw(vec![egui::Event::PointerMoved(start), click(start, true)]);
    render.draw(vec![egui::Event::PointerMoved(end)]);
    render.draw(vec![click(end, false)]);
    render.draw(vec![egui::Event::Copy]);
    let Action::Copy(id, Some(selection)) = render.events.try_recv().unwrap() else {
        panic!("selection lost")
    };
    assert_eq!(id, "text");
    assert!(!selection.is_empty() && selection.len() < "这是一段中文。".len());
    render.click("复制");
    assert!(
        matches!(render.events.try_recv(),Ok(Action::Copy(id,Some(text))) if id=="text"&&text==selection)
    );
}
