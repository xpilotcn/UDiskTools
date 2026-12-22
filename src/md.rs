//! 极简 Markdown 只读渲染（FR-05.21 / 5.6 的 L2/L3 说明）。
//!
//! 刻意不引入 `pulldown-cmark` + `egui_extras`：前者约 120 KB，后者还会把图像解码链
//! 带进来。这里按行解析，支持标题、列表、代码块、引用、表格、分隔线与常见行内样式；
//! 遇到不认识的语法就整行当纯文本画出来——**任何输入都不报错、不白屏**。
//!
//! 图片（`![alt](path)`）本版只画一个可点击的占位块：解码 PNG/JPG 需要 WIC 或 GDI+，
//! 属 M4 之后的事，点击会用系统默认看图程序打开。

use crate::theme;
use eframe::egui;
use std::path::{Path, PathBuf};

/// 渲染入口。`base` 是相对链接/图片的基准目录（软件目录）。
pub fn render(ui: &mut egui::Ui, text: &str, base: &Path) {
    let normalized = text.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let raw = lines[i];
        let mut line = raw.trim_end();
        // HTML 兜底：GitHub 上大量 README 用 `<p align="center"><img …></p>` 排版，
        // 原样画出来就是一屏裸标签。纯标签行直接跳过，带文字的把标签剥掉按正文画。
        let owned;
        if line.contains('<') {
            match strip_html(line) {
                HtmlFix::Skip => {
                    i += 1;
                    continue;
                }
                HtmlFix::Text(s) => {
                    owned = s;
                    line = owned.as_str();
                }
            }
        }
        // 代码块 ```lang ... ```
        if line.trim_start().starts_with("```") {
            let mut buf: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with("```") {
                buf.push(lines[i]);
                i += 1;
            }
            i += 1; // 跳过结束围栏（没有也容忍）
            code_block(ui, &buf.join("\n"));
            continue;
        }

        // 分隔线
        let t = line.trim();
        if t == "---" || t == "***" || t == "___" {
            ui.add_space(6.0);
            ui.separator();
            ui.add_space(6.0);
            i += 1;
            continue;
        }

        // 标题
        if let Some((level, rest)) = heading(line) {
            if !ui_has_space(ui) {
                i += 1;
                continue;
            }
            let size = match level {
                1 => 17.0,
                2 => 15.0,
                3 => 13.5,
                4 => 12.5,
                _ => 12.0,
            };
            ui.add_space(if level <= 2 { 6.0 } else { 3.0 });
            let p = theme::pal(ui);
            // v1.38：标题也走显式换行。原来用 `ui.label`，在不规范 README 里
            // 一行超长标题（英文长词、`v1.2.3-beta+build.20261221` 这类）会把面板顶宽
            ui.add(
                egui::Label::new(
                    egui::RichText::new(rest)
                        .size(theme::fs(size))
                        .strong()
                        .color(p.text),
                )
                .wrap(),
            );
            if level <= 2 {
                ui.add_space(2.0);
            }
            i += 1;
            continue;
        }

        // 表格：本行是 |...| 且下一行是 |---|---|
        if t.contains('|') && i + 1 < lines.len() && is_table_sep(lines[i + 1]) {
            let header = split_row(line);
            i += 2;
            let mut rows: Vec<Vec<String>> = Vec::new();
            while i < lines.len() && lines[i].contains('|') && !lines[i].trim().is_empty() {
                rows.push(split_row(lines[i]));
                i += 1;
            }
            table(ui, &header, &rows);
            continue;
        }

        // 引用（含 GitHub 的 `> [!IMPORTANT]` 提示块）
        if let Some(rest) = t.strip_prefix('>') {
            let inner = rest.trim();
            quote(ui, alert_label(inner).unwrap_or(inner));
            i += 1;
            continue;
        }

        // 列表（允许缩进）
        if let Some((indent, marker, rest)) = list_item(line) {
            list_line(ui, indent, marker, rest, base);
            i += 1;
            continue;
        }

        // 普通段落
        if t.is_empty() {
            ui.add_space(4.0);
        } else {
            paragraph(ui, line, base);
        }
        i += 1;
    }
}

fn ui_has_space(ui: &egui::Ui) -> bool {
    !ui.available_rect_before_wrap().height().is_sign_negative()
}

/// `strip_html` 的两种结论
enum HtmlFix {
    /// 整行只有标签（`<p align="center">`、`<img …>`、`<br>`）：跳过
    Skip,
    /// 标签里夹着文字（`<b>简体中文</b>`、`<h1>Arke</h1>`）：留下文字
    Text(String),
}

/// 剥掉一行里的 HTML 标签，并还原几个常见实体。
///
/// 只在 render 的循环里用，且每次最多处理一行，代价可忽略。宁可少显示一行装饰，
/// 也不要把 `<img src="…" width="96" />` 这种原样糊在用户脸上。
fn strip_html(line: &str) -> HtmlFix {
    let mut out = String::new();
    let mut in_tag = false;
    for c in line.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let t = out.trim();
    if t.is_empty() {
        return HtmlFix::Skip;
    }
    let restored = t
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&");
    let restored = restored.trim().to_string();
    if restored.is_empty() {
        HtmlFix::Skip
    } else {
        HtmlFix::Text(restored)
    }
}
/// GitHub 的提示块标记 `[!NOTE]` / `[!IMPORTANT]` 之类换成中文短标签。
///
/// 不换的话 `[!IMPORTANT]` 会被行内链接解析啃成 `[[IMPORTANT]` 上屏——实测就是这样。
fn alert_label(line: &str) -> Option<&'static str> {
    let inner = line.strip_prefix("[!")?.strip_suffix(']')?;
    match inner.to_ascii_uppercase().as_str() {
        "NOTE" => Some("提示"),
        "TIP" => Some("小技巧"),
        "IMPORTANT" => Some("重要"),
        "WARNING" => Some("注意"),
        "CAUTION" => Some("小心"),
        _ => None,
    }
}

fn heading(line: &str) -> Option<(usize, &str)> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = t[hashes..].strip_prefix(' ')?;
    Some((hashes, rest.trim()))
}

fn is_table_sep(line: &str) -> bool {
    let t = line.trim();
    if !t.contains('-') || !t.contains('|') {
        return false;
    }
    t.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn split_row(line: &str) -> Vec<String> {
    line.trim()
        .trim_matches('|')
        .split('|')
        .map(|c| c.trim().to_string())
        .collect()
}

fn list_item(line: &str) -> Option<(usize, char, &str)> {
    let indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
    let rest = &line[indent..];
    for m in ['-', '*', '+'] {
        if let Some(r) = rest.strip_prefix(m)
            && let Some(r) = r.strip_prefix(' ')
        {
            return Some((indent, m, r.trim()));
        }
    }
    // 有序列表 1. / 2)
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() {
        let tail = &rest[digits.len()..];
        if let Some(r) = tail.strip_prefix(". ").or_else(|| tail.strip_prefix(") ")) {
            return Some((indent, '#', r.trim()));
        }
    }
    None
}

fn list_line(ui: &mut egui::Ui, indent: usize, marker: char, rest: &str, base: &Path) {
    let p = theme::pal(ui);
    let depth = (indent / 2).min(4);
    // v1.38：缩进 4 级 + 项目符号已经吃掉几十像素，正文宽度必须按剩余宽度算，
    // 否则深层嵌套列表项会顶到面板外面
    let avail = (ui.available_width() - 10.0 * depth as f32 - 12.0).max(60.0);
    ui.horizontal_wrapped(|ui| {
        ui.set_max_width(avail + 10.0 * depth as f32 + 12.0);
        ui.add_space(10.0 * depth as f32);
        let bullet = if marker == '#' { "·" } else { "•" };
        ui.label(
            egui::RichText::new(bullet)
                .size(theme::fs(11.8))
                .color(p.accent),
        );
        inline(ui, rest, base);
    });
}

fn paragraph(ui: &mut egui::Ui, line: &str, base: &Path) {
    // v1.38：给整段钳一个上限宽度，行内各段都在这条线内换行
    let avail = ui.available_width().max(60.0);
    ui.horizontal_wrapped(|ui| {
        ui.set_max_width(avail);
        inline(ui, line, base);
    });
}

fn quote(ui: &mut egui::Ui, text: &str) {
    let p = theme::pal(ui);
    // v1.38：`outer - 20.0` 在窄抽屉里可能是负数（set_width 会 panic 或撑出面板），
    // 一律夹到安全下限，并改用 set_max_width 让引用块可以继续收窄
    let inner_w = (ui.available_width() - 20.0).max(40.0);
    egui::Frame::new()
        .fill(p.inner)
        .inner_margin(egui::Margin::symmetric(8, 5))
        .corner_radius(egui::CornerRadius::same(6))
        .show(ui, |ui| {
            ui.set_max_width(inner_w);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(text)
                        .size(theme::fs(11.5))
                        .color(p.text2)
                        .italics(),
                )
                .wrap(),
            );
        });
}

fn code_block(ui: &mut egui::Ui, code: &str) {
    let p = theme::pal(ui);
    let inner_w = (ui.available_width() - 20.0).max(40.0);
    egui::Frame::new()
        .fill(p.inner)
        .stroke(egui::Stroke::new(1.0, p.line))
        .corner_radius(egui::CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_max_width(inner_w);
            // 代码块本身靠横向滚动，不换行；这里只保证滚动条的视口不超出面板
            egui::ScrollArea::horizontal()
                .id_salt("md_code")
                .max_width(inner_w)
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(code)
                                .monospace()
                                .size(theme::fs(11.0))
                                .color(p.text2),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
        });
    ui.add_space(4.0);
}

/// 表格列宽与"是否需要横向滚动"。
///
/// v1.38：原来一律等分可用宽度、最小 48 px，列一多（README 常见 5~8 列的功能表、
/// 下载表）总宽就超过面板，`horizontal_top` 不会换行，整张表被裁在面板外——
/// 这就是"撑破详情页、信息显示不全"的主因。现在给列宽一个可读下限 72 px，
/// 放不下就让整张表横向滚动，表格自己滚动，绝不往面板外顶。
fn table_layout(avail: f32, cols: usize, gap: f32) -> (f32, bool) {
    let cols = cols.max(1);
    let n = cols as f32;
    let even = (avail.max(60.0) - gap * (n - 1.0)) / n;
    let cw = even.max(72.0);
    (cw, cw * n + gap * (n - 1.0) > avail + 0.5)
}

fn table(ui: &mut egui::Ui, header: &[String], rows: &[Vec<String>]) {
    let p = theme::pal(ui);
    let cols = header.len().max(1);
    let gap = 12.0;
    let (cw, wide) = table_layout(ui.available_width(), cols, gap);

    fn draw_row(
        ui: &mut egui::Ui,
        p: theme::Palette,
        cells: &[String],
        head: bool,
        cols: usize,
        cw: f32,
        gap: f32,
    ) {
        ui.horizontal_top(|ui| {
            for c in 0..cols {
                let t = cells.get(c).cloned().unwrap_or_default();
                ui.allocate_ui_with_layout(
                    egui::vec2(cw, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_max_width(cw);
                        let mut rt =
                            egui::RichText::new(if head { t.clone() } else { strip_inline(&t) })
                                .size(theme::fs(if head { 11.5 } else { 11.3 }))
                                .color(if head { p.text } else { p.text2 });
                        if head {
                            rt = rt.strong();
                        }
                        // 单元里可能是一条几百字符的直链，必须显式换行
                        ui.add(egui::Label::new(rt).wrap());
                    },
                );
                if c + 1 < cols {
                    ui.add_space(gap);
                }
            }
        });
    }

    let total_w = cw * cols as f32 + gap * (cols as f32 - 1.0);
    let body = |ui: &mut egui::Ui| {
        draw_row(ui, p, header, true, cols, cw, gap);
        ui.add_space(2.0);
        ui.separator();
        for r in rows {
            draw_row(ui, p, r, false, cols, cw, gap);
        }
    };
    if wide {
        egui::ScrollArea::horizontal()
            .id_salt(ui.next_auto_id())
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.set_min_width(total_w);
                body(ui);
            });
    } else {
        body(ui);
    }
    ui.add_space(4.0);
}

enum Seg {
    Text(String),
    Bold(String),
    Italic(String),
    Code(String),
    Link(String, String),
    Image(String, PathBuf),
}

/// 行内样式扫描：`**粗**`、`*斜*`、`` `代码` ``、`[文字](链接)`、`![说明](图片)`
fn inline_segs(s: &str) -> Vec<Seg> {
    let mut out = Vec::new();
    let chars: Vec<char> = s.chars().collect();
    let mut buf = String::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        // 图片
        if c == '!'
            && chars.get(i + 1) == Some(&'[')
            && let Some((label, url, next)) = parse_link(&chars, i + 1)
        {
            flush(&mut buf, &mut out);
            out.push(Seg::Image(label, PathBuf::from(url)));
            i = next;
            continue;
        }
        // 链接
        if c == '['
            && let Some((label, url, next)) = parse_link(&chars, i)
        {
            flush(&mut buf, &mut out);
            out.push(Seg::Link(label, url));
            i = next;
            continue;
        }
        // 代码
        if c == '`'
            && let Some(off) = chars[i + 1..].iter().position(|x| *x == '`')
        {
            flush(&mut buf, &mut out);
            out.push(Seg::Code(chars[i + 1..i + 1 + off].iter().collect()));
            i = i + off + 2;
            continue;
        }
        // 粗体 / 斜体
        if c == '*' {
            let double = chars.get(i + 1) == Some(&'*');
            let (marker_len, seg_double) = if double { (2, true) } else { (1, false) };
            let mut j = i + marker_len;
            let mut found = None;
            while j < chars.len() {
                if chars[j] == '*' && (!seg_double || chars.get(j + 1) == Some(&'*')) {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end) = found
                && end > i + marker_len
            {
                let text: String = chars[i + marker_len..end].iter().collect();
                flush(&mut buf, &mut out);
                out.push(if seg_double {
                    Seg::Bold(text)
                } else {
                    Seg::Italic(text)
                });
                i = end + marker_len;
                continue;
            }
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut buf, &mut out);
    out
}

fn flush(buf: &mut String, out: &mut Vec<Seg>) {
    if !buf.is_empty() {
        out.push(Seg::Text(std::mem::take(buf)));
    }
}

/// 解析 `[文字](目标)`，返回（文字, 目标, 目标后一位下标）
fn parse_link(chars: &[char], start: usize) -> Option<(String, String, usize)> {
    let mut i = start + 1;
    let mut label = String::new();
    while i < chars.len() && chars[i] != ']' {
        label.push(chars[i]);
        i += 1;
    }
    if chars.get(i) != Some(&']') || chars.get(i + 1) != Some(&'(') {
        return None;
    }
    i += 2;
    let mut url = String::new();
    while i < chars.len() && chars[i] != ')' {
        url.push(chars[i]);
        i += 1;
    }
    if chars.get(i) != Some(&')') {
        return None;
    }
    Some((label, url.trim().to_string(), i + 1))
}

fn inline(ui: &mut egui::Ui, line: &str, base: &Path) {
    let p = theme::pal(ui);
    // v1.38：行内每一段都显式 `.wrap()`。
    // 原来用 `ui.label`，在 `horizontal_wrapped` 里虽然默认会换行，
    // 但一个几十字符的 URL / SHA256 长串没有断点，还是会横着挤出面板。
    // 显式 wrap 后 epaint 允许在任意字形处断行，最坏情况也只是单词被切开。
    for seg in inline_segs(line) {
        match seg {
            Seg::Text(t) => {
                ui.add(
                    egui::Label::new(egui::RichText::new(t).size(theme::fs(11.8)).color(p.text2))
                        .wrap(),
                );
            }
            Seg::Bold(t) => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(t)
                            .size(theme::fs(11.8))
                            .strong()
                            .color(p.text),
                    )
                    .wrap(),
                );
            }
            Seg::Italic(t) => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(t)
                            .size(theme::fs(11.8))
                            .italics()
                            .color(p.text2),
                    )
                    .wrap(),
                );
            }
            Seg::Code(t) => {
                // v1.38：原来是 `Frame` 套一个 Label。Frame 在横向布局里会按内容撑开，
                // 一段几十字符的路径就能把整个抽屉顶宽（实测 240 px 被顶到 390 px）。
                // 改成单个 Label + 底色：既能跟着正文换行，也不会向外要宽度。
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(t)
                            .monospace()
                            .size(theme::fs(10.8))
                            .color(p.text)
                            .background_color(p.inner),
                    )
                    .wrap(),
                );
            }
            Seg::Link(text, url) => {
                let r = ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .size(theme::fs(11.8))
                            .color(p.accent_dark)
                            .underline(),
                    )
                    .sense(egui::Sense::click())
                    .wrap(),
                );
                if r.on_hover_text(&url).clicked() {
                    let _ = crate::shell::open_path(Path::new(&url));
                }
            }
            Seg::Image(alt, path) => {
                // 本版不解码图片：画一个可点击的占位块，点了交给系统看图程序
                let target = if path.is_absolute() {
                    path.clone()
                } else {
                    base.join(&path)
                };
                let text = if alt.is_empty() {
                    format!("🖼 {}", path.display())
                } else {
                    format!("🖼 {alt}")
                };
                let r = ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .size(theme::fs(11.3))
                            .color(p.accent_dark),
                    )
                    .sense(egui::Sense::click())
                    .wrap(),
                );
                if r.on_hover_text(format!("点击用系统程序打开：{}", target.display()))
                    .clicked()
                {
                    let _ = crate::shell::open_path(&target);
                }
            }
        }
    }
}

/// 表格单元里的行内标记直接脱掉（表格内不做富文本，省一层嵌套）
///
/// v1.35：`[文字](url)` 要只留文字——README 的"下载"表整列都是 release 直链，
/// 原样画出来每一格都塞着几十个字符的 URL，表格会被撑得没法看。
fn strip_inline(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(p) = rest.find("](") {
        let after = &rest[p + 2..];
        let Some(close) = after.find(')') else { break };
        let seg = &rest[..p];
        match seg.rfind('[') {
            Some(b) => {
                out.push_str(&seg[..b]);
                out.push_str(&seg[b + 1..]);
            }
            None => out.push_str(seg),
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out.replace("**", "").replace(['`', '*'], "")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.35：README 里的 HTML 排版要么剥干净留字，要么整行丢掉，不能裸标签上屏
    #[test]
    fn html_lines_are_cleaned() {
        assert!(matches!(strip_html(r#"<p align="center">"#), HtmlFix::Skip));
        assert!(matches!(
            strip_html(r#"<img src="a.svg" width="96" />"#),
            HtmlFix::Skip
        ));
        assert!(matches!(strip_html("<br>"), HtmlFix::Skip));
        assert!(matches!(strip_html("<!-- 注释 -->"), HtmlFix::Skip));
        match strip_html("<h1 align=\"center\">Arke</h1>") {
            HtmlFix::Text(t) => assert_eq!(t, "Arke"),
            _ => panic!("应该留下标题文字"),
        }
        match strip_html("<a href=\"README.md\">English</a> · <b>简体中文</b>") {
            HtmlFix::Text(t) => assert_eq!(t, "English · 简体中文"),
            _ => panic!("应该留下导航文字"),
        }
        match strip_html("&lt; 3 &amp; &gt; 1") {
            HtmlFix::Text(t) => assert_eq!(t, "< 3 & > 1"),
            _ => panic!("实体要还原"),
        }
    }

    /// v1.35：表格单元只留链接文字，别把整条 URL 画进格子
    #[test]
    fn table_layouts_never_overflow_the_panel() {
        // 两列：等分即可，不滚动
        let (cw, wide) = table_layout(300.0, 2, 12.0);
        assert!(!wide);
        assert!((cw - 144.0).abs() < 0.01);
        // 五列塞进 200 px：压到最小列宽后整表横向滚动，总宽不超过列宽×列数＋间隙
        let (cw, wide) = table_layout(200.0, 5, 12.0);
        assert!(wide);
        assert!(cw >= 72.0);
        assert!((cw * 5.0 + 12.0 * 4.0 - 408.0).abs() < 0.01);
    }

    #[test]
    fn table_cell_keeps_link_text_only() {
        assert_eq!(
            strip_inline("[arke.exe](https://github.com/a/b/releases/download/x/arke.exe)"),
            "arke.exe"
        );
        assert_eq!(strip_inline("**粗** 与 `代码`"), "粗 与 代码");
        assert_eq!(strip_inline("没有链接"), "没有链接");
    }

    /// v1.35：GitHub 提示块标记换成中文，别让 `[!IMPORTANT]` 原样上屏
    #[test]
    fn alert_markers_become_labels() {
        assert_eq!(alert_label("[!IMPORTANT]"), Some("重要"));
        assert_eq!(alert_label("[!note]"), Some("提示"));
        assert_eq!(alert_label("[!WHATEVER]"), None);
        assert_eq!(alert_label("普通引用"), None);
    }

    #[test]
    fn inline_styles_parse() {
        let segs = inline_segs("见 **粗** 与 `code` 与 [文档](https://x.y)");
        assert!(matches!(&segs[1], Seg::Bold(t) if t == "粗"));
        assert!(matches!(&segs[3], Seg::Code(t) if t == "code"));
        assert!(matches!(&segs[5], Seg::Link(t, u) if t == "文档" && u == "https://x.y"));
    }

    #[test]
    fn image_and_heading() {
        let segs = inline_segs("![截图](img/a.png)");
        assert!(matches!(&segs[0], Seg::Image(a, p) if a == "截图" && p == Path::new("img/a.png")));
        assert_eq!(heading("### 小标题"), Some((3, "小标题")));
        assert_eq!(heading("#没有空格"), None);
    }

    #[test]
    fn list_and_table_helpers() {
        assert_eq!(list_item("  - 二级项"), Some((2, '-', "二级项")));
        assert_eq!(list_item("1. 第一"), Some((0, '#', "第一")));
        assert!(is_table_sep("|---|:--:|"));
        assert_eq!(split_row("| a | b |"), vec!["a", "b"]);
    }

    #[test]
    fn unterminated_markup_is_text() {
        // 半个粗体标记不该吞掉后面全部内容
        let segs = inline_segs("**没闭合");
        assert!(matches!(&segs[0], Seg::Text(t) if t == "**没闭合"));
    }
}
