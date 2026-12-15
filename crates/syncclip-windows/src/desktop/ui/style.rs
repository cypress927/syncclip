use eframe::egui::{
    self, Color32, Context, FontData, FontDefinitions, FontFamily, FontId, Painter, Pos2, Rect,
    Response, RichText, Sense, Stroke, TextStyle, Ui, Vec2, pos2, vec2,
};

pub const INK: Color32 = Color32::from_rgb(30, 42, 54);
pub const MUTED: Color32 = Color32::from_rgb(94, 111, 126);
pub const SOFT: Color32 = Color32::from_rgb(241, 245, 247);
pub const LINE: Color32 = Color32::from_rgb(220, 228, 233);
pub const GREEN: Color32 = Color32::from_rgb(6, 121, 102);
pub const MINT: Color32 = Color32::from_rgb(222, 244, 235);
pub const NEGATIVE: Color32 = Color32::from_rgb(185, 56, 61);
pub const AMBER: Color32 = Color32::from_rgb(160, 96, 17);
pub const WHITE: Color32 = Color32::WHITE;

pub fn configure(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    let base = std::path::PathBuf::from(
        std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()),
    )
    .join("Fonts");
    if let Some(bytes) = ["msyh.ttc", "msyh.ttf", "Deng.ttf", "simsun.ttc"]
        .into_iter()
        .find_map(|name| std::fs::read(base.join(name)).ok())
    {
        fonts
            .font_data
            .insert("zh".into(), FontData::from_owned(bytes));
        for family in [FontFamily::Proportional, FontFamily::Monospace] {
            fonts
                .families
                .entry(family)
                .or_default()
                .push("zh".to_owned());
        }
    }
    ctx.set_fonts(fonts);
    ctx.set_theme(egui::Theme::Light);
    let mut visuals = egui::Visuals::light();
    visuals.panel_fill = WHITE;
    visuals.window_fill = WHITE;
    visuals.extreme_bg_color = WHITE;
    visuals.override_text_color = Some(INK);
    visuals.text_cursor.stroke = Stroke::new(1.5_f32, GREEN);
    visuals.selection.bg_fill = Color32::from_rgb(183, 230, 215);
    visuals.selection.stroke = Stroke::new(1_f32, GREEN);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1_f32, LINE);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1_f32, GREEN);
    visuals.widgets.active.bg_stroke = Stroke::new(1_f32, GREEN);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1_f32, LINE);
    visuals.widgets.noninteractive.weak_bg_fill = SOFT;
    visuals.widgets.inactive.weak_bg_fill = WHITE;
    visuals.widgets.hovered.weak_bg_fill = MINT;
    visuals.widgets.active.weak_bg_fill = MINT;
    visuals.hyperlink_color = GREEN;
    ctx.set_visuals(visuals);
    ctx.style_mut(|style| {
        style.spacing.item_spacing = vec2(8., 7.);
        style.spacing.button_padding = vec2(11., 6.);
        style.spacing.interact_size.y = 27.;
        style.spacing.scroll.bar_width = 6.;
        for (key, size) in [
            (TextStyle::Small, 12.),
            (TextStyle::Body, 14.),
            (TextStyle::Button, 14.),
            (TextStyle::Heading, 21.),
        ] {
            style.text_styles.insert(key, FontId::proportional(size));
        }
        for item in [
            &mut style.visuals.widgets.inactive,
            &mut style.visuals.widgets.hovered,
            &mut style.visuals.widgets.active,
        ] {
            item.rounding = 7.0.into();
            item.expansion = 0.;
        }
    });
}

pub fn small(text: impl Into<String>) -> RichText {
    RichText::new(text).color(MUTED).size(12.5)
}

pub fn button(ui: &mut Ui, text: &str, width: f32, color: Color32) -> Response {
    let button = egui::Button::new(RichText::new(text).color(WHITE).size(14.))
        .fill(color)
        .stroke(Stroke::NONE)
        .rounding(8.)
        .min_size(vec2(width, 34.));
    let r = ui.add(button);
    if r.hovered() || r.is_pointer_button_down_on() {
        ui.painter().rect_filled(
            r.rect,
            8.,
            Color32::from_black_alpha(if r.is_pointer_button_down_on() {
                33
            } else {
                15
            }),
        );
    }
    r.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn outline(ui: &mut Ui, text: &str, width: f32) -> Response {
    ui.add_sized(
        [width, 32.],
        egui::Button::new(RichText::new(text).color(INK).size(13.5)).rounding(7.),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn link(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let response = ui.add(
        egui::Label::new(RichText::new(text).size(13.).color(color))
            .selectable(false)
            .sense(Sense::click()),
    );
    if response.hovered() {
        ui.painter().hline(
            response.rect.x_range(),
            response.rect.bottom(),
            Stroke::new(1_f32, color),
        );
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn toggle(ui: &mut Ui, checked: bool) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(40., 23.), Sense::click());
    ui.painter().rect_filled(
        rect,
        12.,
        if checked {
            GREEN
        } else {
            Color32::from_rgb(166, 180, 191)
        },
    );
    let t = ui.ctx().animate_bool(response.id, checked);
    ui.painter().circle_filled(
        pos2(rect.left() + 11.5 + t * 17., rect.center().y),
        8.5,
        WHITE,
    );
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn bytes(value: u64) -> String {
    if value < 1024 {
        return format!("{value} B");
    }
    let mut x = value as f64;
    let mut unit = "B";
    for suffix in ["KB", "MB", "GB", "TB", "PB", "EB"] {
        if x < 1024. {
            break;
        }
        x /= 1024.;
        unit = suffix;
    }
    format!("{x:.1} {unit}")
}

#[derive(Clone, Copy)]
pub enum Symbol {
    All,
    File,
    Text,
    Picture,
    Transfer,
    Group,
    Settings,
    Refresh,
    Search,
    Trash,
    Device,
    Close,
    Folder,
}

pub fn symbol(p: &Painter, center: Pos2, size: f32, color: Color32, kind: Symbol) {
    let s = size / 24.;
    let point = |x: f32, y: f32| center + vec2((x - 12.) * s, (y - 12.) * s);
    let stroke = Stroke::new((s * 1.85).max(1.25), color);
    let path = |points: &[(f32, f32)]| {
        p.add(egui::Shape::line(
            points.iter().map(|&(x, y)| point(x, y)).collect(),
            stroke,
        ));
    };
    let rect = |x1, y1, x2, y2, r: f32| {
        p.rect_stroke(
            Rect::from_two_pos(point(x1, y1), point(x2, y2)),
            r * s,
            stroke,
        );
    };
    let circle = |x, y, r: f32| {
        p.circle_stroke(point(x, y), r * s, stroke);
    };
    match kind {
        Symbol::All => {
            path(&[
                (7., 4.),
                (4., 4.),
                (4., 21.),
                (20., 21.),
                (20., 4.),
                (17., 4.),
            ]);
            rect(8., 2., 16., 6., 1.);
            path(&[(8., 11.), (16., 11.)]);
            path(&[(8., 15.), (14., 15.)]);
        }
        Symbol::File => {
            path(&[
                (5., 2.),
                (14., 2.),
                (19., 7.),
                (19., 22.),
                (5., 22.),
                (5., 2.),
            ]);
            path(&[(14., 2.), (14., 8.), (19., 8.)]);
            path(&[(9., 13.), (15., 13.)]);
            path(&[(9., 17.), (13., 17.)]);
        }
        Symbol::Text => {
            path(&[(3., 7.), (3., 4.), (21., 4.), (21., 7.)]);
            path(&[(12., 4.), (12., 20.)]);
            path(&[(8., 20.), (16., 20.)]);
        }
        Symbol::Picture => {
            rect(2., 3., 22., 21., 3.);
            circle(8., 9., 1.6);
            path(&[(3., 17.), (8., 13.), (12., 17.), (17., 11.), (22., 16.)]);
        }
        Symbol::Transfer => {
            path(&[(7., 3.), (7., 20.)]);
            path(&[(2., 15.), (7., 20.), (12., 15.)]);
            path(&[(17., 21.), (17., 4.)]);
            path(&[(12., 9.), (17., 4.), (22., 9.)]);
        }
        Symbol::Group => {
            circle(9., 7., 3.6);
            path(&[
                (2., 20.),
                (2., 17.),
                (5., 14.),
                (13., 14.),
                (16., 17.),
                (16., 20.),
            ]);
            path(&[(15., 4.), (18., 5.), (19., 7.), (18., 10.), (16., 11.)]);
            path(&[(18., 14.), (21., 16.), (22., 20.)]);
        }
        Symbol::Settings => {
            circle(12., 12., 7.);
            circle(12., 12., 2.7);
            for k in 0..8 {
                let d = Vec2::angled(std::f32::consts::FRAC_PI_4 * k as f32);
                p.line_segment(
                    [center + d * 7. * s, center + d * 10. * s],
                    Stroke::new(2.6 * s, color),
                );
            }
        }
        Symbol::Refresh => {
            path(&[
                (20., 9.),
                (17., 5.),
                (13., 3.),
                (8., 4.),
                (5., 7.),
                (4., 10.),
            ]);
            path(&[(14., 9.), (20., 9.), (20., 3.)]);
            path(&[
                (4., 15.),
                (7., 19.),
                (11., 21.),
                (16., 20.),
                (19., 17.),
                (20., 14.),
            ]);
            path(&[(4., 21.), (4., 15.), (10., 15.)]);
        }
        Symbol::Search => {
            circle(10., 10., 7.);
            path(&[(15., 15.), (21., 21.)]);
        }
        Symbol::Trash => {
            path(&[(3., 6.), (21., 6.)]);
            path(&[(9., 5.), (9., 3.), (15., 3.), (15., 5.)]);
            path(&[(5., 6.), (6., 21.), (18., 21.), (19., 6.)]);
            path(&[(10., 10.), (10., 17.)]);
            path(&[(14., 10.), (14., 17.)]);
        }
        Symbol::Device => {
            rect(2., 3., 22., 17., 2.);
            path(&[(12., 17.), (12., 21.)]);
            path(&[(7., 21.), (17., 21.)]);
        }
        Symbol::Folder => {
            path(&[
                (2., 5.),
                (10., 5.),
                (12., 8.),
                (22., 8.),
                (22., 20.),
                (2., 20.),
                (2., 5.),
            ]);
            path(&[(2., 11.), (22., 11.)]);
        }
        Symbol::Close => {
            path(&[(6., 6.), (18., 18.)]);
            path(&[(18., 6.), (6., 18.)]);
        }
    }
}

pub fn icon_button(ui: &mut Ui, kind: Symbol, tip: &str) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(26., 26.), Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, 6., SOFT);
    }
    symbol(
        ui.painter(),
        rect.center(),
        18.,
        if response.hovered() { GREEN } else { MUTED },
        kind,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
}

// A pair of white offset page outlines, drawn from the same source at both
// notification area and window sizes. Supersampling keeps 16 px edges clean.
pub fn logo() -> egui::IconData {
    egui::IconData {
        rgba: crate::icon::rgba(64),
        width: 64,
        height: 64,
    }
}
