//! 视觉层：配色、圆角、字号、控件尺寸。
//!
//! 参考基线：LightC 2.19.4 的浅色卡片风（见 `doc/assets/ref-lightc-2026.png`）：
//! 暖白画布 + 纯白大圆角卡片 + 草绿强调色 + 胶囊选中 + 小字号灰阶层次。
//! 深色是同一套结构的暗色映射，两份共用一个 `Palette` 接口，界面代码只读字段、不写死颜色。

use std::sync::atomic::{AtomicU32, Ordering};

use eframe::egui::{self, Color32, CornerRadius, FontId, TextStyle};

/// 全局字号缩放（80%~200%，1.0 = 设计基线）。
///
/// v1.16 起字号不再靠 `Context::set_zoom_factor`：那个会改 `pixels_per_point`，
/// egui-winit 为保持"逻辑尺寸不变"会去改窗口物理大小，拖滑块时窗口会跟着变。
/// 这里只乘字号与随字走的尺寸，`pixels_per_point` 一动不动，窗口大小恒定。
static FONT_SCALE: AtomicU32 = AtomicU32::new(0x3F80_0000); // 1.0f32 的位模式

/// 下发字号缩放（设置面板与启动时各调一次）。
pub fn set_scale(s: f32) {
    FONT_SCALE.store(s.clamp(0.5, 3.0).to_bits(), Ordering::Relaxed);
}

/// 当前字号缩放。
pub fn scale() -> f32 {
    f32::from_bits(FONT_SCALE.load(Ordering::Relaxed))
}

/// 把一个"设计基准字号"换算成当前字号。界面里所有写死的字号都必须过这一层，
/// 否则放大时会出现"正文变大、角标还是 9px"的断层。
pub fn fs(base: f32) -> f32 {
    base * scale()
}

// ---- 可点元素的最小热区（v1.48 统一的尺寸规范）----
//
// 界面里两件事必须分开想：
//   1. **字号**（`fs`）决定"看得见多大"；
//   2. **热区**（`hit`）决定"点得中多大"。
//
// v1.47 及以前两者混着用：`glyph_button` 固定 26 箱、图标只有 5 px 半径，
// 面板右上角的关闭是 `frame(false)` 的 13 px "×" 字——实际热区才十几个像素，
// 鼠标稍偏就点空；字号放大到 150% 后字体变大、热区不变，比例更失衡。
//
// 这里定三档，全部按界面缩放换算，加新控件时优先复用：
//   · `HIT_ICON` 32 —— 顶栏图标按钮（设置 / 主题 / 刷新 / 对比 / 新建）
//   · `HIT_CLOSE` 30 —— 面板与弹窗右上角的关闭
//   · `HIT_CHIP` 26 —— 行内小方块（新建分类的 "+"）
// 原则：能一次点中的最小边长不低于 26；主操作给到 32，且图标占热区 40%~50%。
pub const HIT_ICON: f32 = 32.0;
pub const HIT_CLOSE: f32 = 30.0;
pub const HIT_CHIP: f32 = 26.0;

/// 热区边长换算：设计值 × 界面缩放（与 `fs` 同一套缩放，字号放大时热区同步跟上）
pub fn hit(base: f32) -> f32 {
    base * scale()
}

/// 一套配色。所有界面代码都从这里取色，禁止在绘制处写 `Color32::from_rgb`。
#[derive(Clone, Copy)]
pub struct Palette {
    /// 窗口画布底色（卡片之间的缝）
    pub canvas: Color32,
    /// 卡片底
    pub card: Color32,
    /// 卡片内嵌区块（浅一档的块，如首页磁盘行、空态区）
    pub inner: Color32,
    /// 分隔线 / 卡片描边
    pub line: Color32,
    /// 主文字
    pub text: Color32,
    /// 次级文字（副标题、说明）
    pub text2: Color32,
    /// 弱文字（提示、计数、占位）
    pub muted: Color32,
    /// 强调色（草绿）
    pub accent: Color32,
    /// 强调色按下态
    pub accent_dark: Color32,
    /// 强调色的浅底（图标块、标签底）
    pub accent_weak: Color32,
    /// v1.66：浅绿填充（批量总进度条用，比 `accent` 更淡，读起来比深绿"轻"）
    pub accent_light: Color32,
    /// v1.66：浅绿条上的文字色（深色，保证在浅绿上仍然清楚）
    pub on_accent_light: Color32,
    /// 悬停底色
    pub hover: Color32,
    /// 错误/警告文字
    pub warn: Color32,
    /// 当前是否深色
    pub dark: bool,
}

const LIGHT: Palette = Palette {
    canvas: Color32::from_rgb(0xF3, 0xF3, 0xF0),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    inner: Color32::from_rgb(0xF7, 0xF7, 0xF4),
    line: Color32::from_rgb(0xEA, 0xEA, 0xE4),
    text: Color32::from_rgb(0x24, 0x24, 0x28),
    text2: Color32::from_rgb(0x55, 0x55, 0x5D),
    // v1.49：原来是 0x6E6E78，白卡上的对比度约 5.1:1，看着有点"灰得发虚"
    // （小字号 + 灰底卡片尤其明显）。往上提一档到 0x5C5C66，约 6.4:1，
    // 仍在 WCAG AA(4.5:1) 之上，但还不至于和正文 text2 抢层级。
    muted: Color32::from_rgb(0x5C, 0x5C, 0x66),
    accent: Color32::from_rgb(0x1F, 0xBF, 0x5B),
    accent_dark: Color32::from_rgb(0x0B, 0x7A, 0x38),
    accent_weak: Color32::from_rgb(0xE7, 0xF8, 0xEE),
    accent_light: Color32::from_rgb(0x63, 0xD2, 0x8C),
    on_accent_light: Color32::from_rgb(0x05, 0x3A, 0x1F),
    hover: Color32::from_rgb(0xF0, 0xF0, 0xEC),
    warn: Color32::from_rgb(0xC0, 0x39, 0x2B),
    dark: false,
};

const DARK: Palette = Palette {
    canvas: Color32::from_rgb(0x17, 0x17, 0x1A),
    card: Color32::from_rgb(0x1F, 0x1F, 0x23),
    inner: Color32::from_rgb(0x26, 0x26, 0x2B),
    line: Color32::from_rgb(0x30, 0x30, 0x36),
    text: Color32::from_rgb(0xE9, 0xE9, 0xEC),
    text2: Color32::from_rgb(0xB2, 0xB2, 0xBA),
    muted: Color32::from_rgb(0x8E, 0x8E, 0x99),
    accent: Color32::from_rgb(0x2B, 0xD2, 0x6B),
    accent_dark: Color32::from_rgb(0x22, 0xB2, 0x59),
    accent_weak: Color32::from_rgb(0x1A, 0x33, 0x24),
    accent_light: Color32::from_rgb(0x35, 0xC0, 0x6B),
    on_accent_light: Color32::from_rgb(0x04, 0x1F, 0x11),
    hover: Color32::from_rgb(0x2A, 0x2A, 0x30),
    warn: Color32::from_rgb(0xFF, 0x7B, 0x72),
    dark: true,
};

/// 按当前主题取配色。
pub fn pal(ui: &egui::Ui) -> Palette {
    if ui.visuals().dark_mode { DARK } else { LIGHT }
}

/// 把配色与尺寸写进 egui 样式。切主题后要重新调用（`App` 每帧比对一次，见 `App::sync_theme`）。
pub fn apply(ctx: &egui::Context, dark: bool) {
    let p = if dark { DARK } else { LIGHT };
    let theme = if dark {
        egui::Theme::Dark
    } else {
        egui::Theme::Light
    };
    let mut style = (*ctx.style_of(theme)).clone();
    let v = &mut style.visuals;

    v.dark_mode = dark;
    v.override_text_color = Some(p.text);
    v.panel_fill = p.canvas;
    v.window_fill = p.card;
    v.extreme_bg_color = p.inner;
    v.faint_bg_color = p.inner;
    v.window_stroke = egui::Stroke::new(1.0, p.line);
    v.window_corner_radius = CornerRadius::same(14);
    v.menu_corner_radius = CornerRadius::same(10);
    v.window_shadow = egui::epaint::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: if dark {
            Color32::from_black_alpha(80)
        } else {
            Color32::from_black_alpha(18)
        },
    };
    v.popup_shadow = v.window_shadow;

    // 选中：绿色描边 + 很淡的绿底（列表/胶囊的选中态在绘制处另有处理）
    // v1.54c：描边从 1 px 提到 1.5 px —— 这一项同时是 TextEdit 聚焦时的边框
    // （`TextEditStyle` 聚焦取 `selection.stroke`），加粗后聚焦框明显得多
    v.selection.bg_fill = if dark {
        p.accent_weak
    } else {
        Color32::from_rgb(0xEC, 0xFA, 0xF1)
    };
    v.selection.stroke = egui::Stroke::new(1.5 * scale(), p.accent);
    v.hyperlink_color = p.accent;

    // 控件：白底 + 细描边 + 8 px 圆角；悬停换底色，按下用浅绿
    let w = &mut v.widgets;
    w.noninteractive.bg_fill = p.card;
    w.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.line);
    w.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text2);
    w.noninteractive.corner_radius = CornerRadius::same(8);

    w.inactive.bg_fill = p.card;
    w.inactive.weak_bg_fill = p.card;
    // v1.54c：输入框/下拉框的边框就是这一项（`TextEditStyle` 非聚焦取 `bg_stroke`），
    // 原来 1 px 的 `line`(#EAEAE4) 在白卡上几乎看不见，用户反馈"太淡"。加深到
    // to 1.5 px + line↔text2 半混，仍比正文线弱，不会糊成一片。
    w.inactive.bg_stroke = egui::Stroke::new(1.5 * scale(), mix(p.line, p.text2, 0.5));
    // 滚动条滑块取的就是这一项（见 `ScrollStyle::foreground_color`）。
    // 用 text2 而不是 text：常驻滚动条若用正文黑，会在白卡上像一根黑杠，太抢眼；
    // 未激活控件的文字本来就该比激活态浅一档。
    w.inactive.fg_stroke = egui::Stroke::new(1.0, p.text2);
    w.inactive.corner_radius = CornerRadius::same(8);

    w.hovered.bg_fill = p.hover;
    w.hovered.weak_bg_fill = p.hover;
    w.hovered.bg_stroke = egui::Stroke::new(1.5 * scale(), mix(p.line, p.text2, 0.65));
    w.hovered.fg_stroke = egui::Stroke::new(1.0, p.text);
    w.hovered.corner_radius = CornerRadius::same(8);

    w.active.bg_fill = p.accent_weak;
    w.active.weak_bg_fill = p.accent_weak;
    w.active.bg_stroke = egui::Stroke::new(1.0, p.accent);
    w.active.fg_stroke = egui::Stroke::new(1.0, p.accent_dark);
    w.active.corner_radius = CornerRadius::same(8);

    w.open.bg_fill = p.hover;
    w.open.weak_bg_fill = p.hover;
    w.open.bg_stroke = egui::Stroke::new(1.0, p.line);
    w.open.corner_radius = CornerRadius::same(8);

    // 字号：标题压到 19 px（参考图标题不夸张），正文 13.5 更接近系统界面观感
    // 全部 × 字号缩放；行高/间距/滑块宽也跟着长，否则字一大就互相压。
    let s = scale();
    style.text_styles = [
        (TextStyle::Heading, FontId::proportional(19.0 * s)),
        (TextStyle::Body, FontId::proportional(13.5 * s)),
        (TextStyle::Button, FontId::proportional(13.5 * s)),
        (TextStyle::Small, FontId::proportional(11.0 * s)),
        (TextStyle::Monospace, FontId::monospace(12.5 * s)),
    ]
    .into();

    style.spacing.item_spacing = egui::vec2(8.0 * s, 7.0 * s);
    style.spacing.button_padding = egui::vec2(10.0 * s, 5.0 * s);
    style.spacing.window_margin = egui::Margin::same(12);
    style.spacing.menu_margin = egui::Margin::same(8);
    style.spacing.interact_size.y = 26.0 * s;
    style.spacing.slider_width = 120.0 * s;

    // 滚动条：v1.53 换成"细常驻 + 悬停变实"的悬浮条。
    // 之前是 solid 模式 + 6 px 实心 text2(#55555D)：在白卡上像一根黑杠，又细又抓不住
    // （用户反馈"深灰刺眼、太细、不好拖"）。floating 模式的好处是不透明度可分三档：
    //   静止 57%（淡显、不抢眼）→ 鼠标进滚动区 73% → 压到把手上 100% 实心（明确可拖）。
    // v1.53a：用户要求"鼠标移上去不用变粗、灰色再减 5%"——所以 bar_width 与
    // floating_width 取同值 9 px（悬停只变实不膨胀），两级不透明度各降 5 个点。
    // `floating_allocated_width` 仍留 14 px 给内容让位，变宽也不会挤动布局。
    let mut scroll = egui::style::ScrollStyle::floating();
    scroll.floating_allocated_width = 14.0 * s;
    scroll.floating_width = 9.0 * s;
    scroll.bar_width = 9.0 * s;
    scroll.handle_min_length = 44.0 * s;
    scroll.bar_inner_margin = 0.0;
    scroll.bar_outer_margin = 0.0;
    scroll.foreground_color = true;
    scroll.dormant_handle_opacity = 0.57;
    scroll.active_handle_opacity = 0.73;
    scroll.interact_handle_opacity = 1.0;
    scroll.dormant_background_opacity = 0.0;
    scroll.active_background_opacity = 0.45;
    scroll.interact_background_opacity = 1.0;
    style.spacing.scroll = scroll;
    // v1.84：关掉 egui 的隐式动画计时（默认 0.083 s）。浮动滚动条靠它做"悬停淡入"，
    // 但实测「鼠标停在详情抽屉上」会让 egui 的 delayed_highlight 每帧 request_repaint
    // → 120 帧/秒、单核 60%。置 0 后悬停/离开仍是瞬时切换，肉眼差别极小，
    // 但界面不再因为"鼠标停在那儿"而满速重绘。
    style.animation_time = 0.0;

    ctx.set_style_of(theme, style);
}

/// 分区标题（设置面板的大项名）：统一品牌绿 + 加粗，和按钮的浅绿呼应。
pub fn section_title(ui: &mut egui::Ui, text: &str) {
    let p = pal(ui);
    let col = if p.dark { p.accent } else { p.accent_dark };
    ui.label(egui::RichText::new(text).strong().size(fs(13.0)).color(col));
}

/// 两色线性混合（t=0 取 a，t=1 取 b）。用来从调色板派生悬停/按下态，不新增常量。
pub fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 * (1.0 - t) + y as f32 * t).round() as u8;
    Color32::from_rgba_premultiplied(
        f(a.r(), b.r()),
        f(a.g(), b.g()),
        f(a.b(), b.b()),
        f(a.a(), b.a()),
    )
}

/// 设置面板的分区线：上下各 12 px 留白 + 1.5 px 淡绿线（v1.54c 由灰改淡绿）。
///
/// `ui.separator()` 用的是 `visuals.widgets.noninteractive.bg_stroke`（几乎就是卡片色），
/// 一块块设置堆在一起时根本看不出分界。用"品牌绿向 line 压淡"的颜色：比浅绿按钮淡，
/// 又比原来的灰线有识别度，不会喧宾夺主。
pub fn section_sep(ui: &mut egui::Ui, p: Palette) {
    ui.add_space(12.0);
    let w = ui.available_width();
    let s = scale();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 1.5 * s), egui::Sense::hover());
    ui.painter().hline(
        rect.x_range(),
        rect.center().y,
        egui::Stroke::new(1.5 * s, mix(p.accent_weak, p.accent, 0.55)),
    );
    ui.add_space(12.0);
}

/// 一张标准卡片：白色、14 px 圆角、1 px 描边、内边距 14/12。
pub fn card(p: Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(p.card)
        .stroke(egui::Stroke::new(1.0, p.line))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(14, 12))
}

/// 主按钮（v1.74 起统一为"重要按钮"）：品牌绿实底 + 白字 + 8 px 矩形圆角。
///
/// 全软件的按钮只留三档，别再加第四种长相：
///   · 重要（本函数 `primary`）——绿实底白字，例如顶栏「软件库更新」、空态「新建软件包…」；
///   · 普通（`secondary`）——浅绿底 + 深绿字；
///   · 链接（`ActKind::Link`，见 app.rs 的 `act_button`）——无底淡绿字，悬停加深。
/// 圆角一律 8 px（原来是 16 px 胶囊，用户反馈"圆角形状"要与卡片/输入框统一）。
pub fn primary<'a>(text: impl Into<egui::WidgetText>, p: Palette) -> egui::Button<'a> {
    egui::Button::new(text.into().color(Color32::WHITE))
        .fill(p.accent)
        .corner_radius(CornerRadius::same(8))
        .min_size(egui::vec2(0.0, 30.0))
}

/// 普通按钮：浅绿底 + 深绿字 + 8 px 矩形圆角（v1.74 由"白底细边"改来）。
///
/// 之前次级按钮一律白底 + 灰边，整块面板上按钮和输入框长得一样，主次全靠猜；
/// 现在普通动作统一浅绿，重要动作用 `primary` 深绿，一眼能分出层级。
pub fn secondary<'a>(text: impl Into<egui::WidgetText>, p: Palette) -> egui::Button<'a> {
    egui::Button::new(text.into().color(p.accent_dark))
        .fill(p.accent_weak)
        .corner_radius(CornerRadius::same(8))
        .min_size(egui::vec2(0.0, 30.0))
}
