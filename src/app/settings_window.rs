//! v1.84：设置窗口（FR-10.1）——改动即时生效并落盘，不设「保存」按钮。
//!
//! 从 pp.rs 搬出来的第二块（原 1047 行）。跟 pp/dl.rs 一个规矩：
//! 只搬绘制，状态的读写仍走 App 自己的字段与方法。

use super::*;

impl App {
    pub(super) fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let mut changed = false;
        // v1.34：托盘开关变了要立刻建/删图标，而不是等下次启动
        let mut apply_tray = false;
        // v1.49：顶栏那个「两盘对比」图标挪进来了——它一年也用不上几次，
        // 却和「刷新」「设置」挤在同一排图标里；这里点一下记个标志，出面板的代码留在本函数末尾。
        let mut want_cmp = false;
        // v1.56：自更新区的状态先取一份只读快照——下面那一大段闭包同时持着 `&mut self`
        // 和 ui，直接借 `self.selfup` 会和它打架
        let su = self.selfup.as_ref().map(SuView::of);
        let mut want_self_check = false;
        let mut want_self_dl = false;
        let mut want_self_swap = false;
        let mut want_self_page = false;
        // 固定尺寸 + 自绘外框：字号改成纯字体缩放后，egui::Window 的自动尺寸会让面板随字号长，
        // 而 200% 下它的标题栏背景还会画到窗口外面（实测有多余白块）。
        // 换成 Area + Frame 完全自控：面板恒为 560×700，内容超了就滚动。
        let screen = ctx.content_rect();
        // v1.24：尺寸跟着主窗口走，不再死钉 560×700。
        // 主窗口一旦缩小（或字号拉到 200%），700 高的面板会顶出窗口下沿，
        // 底部按钮直接被裁掉——而 egui 的绘制不会画到窗口外，超出部分等于不存在。
        // 改成"可用空间 - 边距"，内容区本来就有 ScrollArea，压扁后照样能滚到每一项。
        let size = egui::vec2(
            (560.0f32).min((screen.width() - 24.0).max(360.0)),
            (700.0f32).min((screen.height() - 24.0).max(300.0)),
        );
        let pos = self
            .settings_pos
            .map(|p| {
                // 上次的位置可能落在"现在的小窗口"之外，一律拉回可视区
                egui::pos2(
                    p.x.min(screen.max.x - size.x - 8.0).max(screen.min.x + 8.0),
                    p.y.min(screen.max.y - size.y - 8.0).max(screen.min.y + 8.0),
                )
            })
            .unwrap_or_else(|| {
                (screen.center() - size * 0.5).max(screen.min + egui::vec2(10.0, 10.0))
            });
        let area = egui::Area::new(egui::Id::unique("settings_area"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .movable(true)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.line))
                    .corner_radius(egui::CornerRadius::same(14))
                    .inner_margin(egui::Margin::symmetric(14, 10))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 8],
                        blur: 20,
                        spread: 0,
                        color: egui::Color32::from_black_alpha(if p.dark { 90 } else { 26 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(size.x - 28.0);
                        ui.set_height(size.y - 20.0);
                        // 标题栏：左标题 + 右关闭（自绘，避免 Window 的自动尺寸）
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("设置")
                                    .size(theme::fs(14.5))
                                    .strong()
                                    .color(p.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(10.0);
                                    if close_x(ui, p, "关闭").clicked()
                                    {
                                        open = false;
                                    }
                                },
                            );
                        });
                        ui.separator();
                        let mut sa = egui::ScrollArea::vertical().auto_shrink([false, false]);
                        // v1.47b：截图专用——一次性把"界面"区滚进视野
                        if let Some(y) = self.set_scroll.take() {
                            sa = sa.vertical_scroll_offset(y);
                        }
                        sa.max_width(size.x - 28.0)
                            // 必须显式给高度上限：Area 里 available_height 是"很大"，
                            // 不给的话 ScrollArea 会按内容全高绘制，再被外框 set_height 裁掉 ——
                            // 表现就是"面板内容显示不全、还滚不动"。扣掉内边距与标题行。
                            .max_height((size.y - 64.0).max(160.0))
                            // 面板高度随主窗口收缩后，滚动条常显才看得出"下面还有"
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                            )
                            .show(ui, |ui| {
                                ui.add_space(2.0);
                                ui.scope(|ui| {
                                    ui.set_width(size.x - 28.0);
                                    // v1.54b：本面板里所有按钮统一"浅绿底 + 深绿描边"，
                                    // 与详情页的胶囊按钮同一套语言，一眼看得出哪里能点。
                                    // 只改 weak_bg_fill / bg_stroke：fg_stroke 是滚动条把手的来源，
                                    // 动它会让滚动条跟着发绿。
                                    {
                                        let mut v = ui.visuals().clone();
                                        // 输入框必须和按钮区分开：egui 0.38 的 TextEdit 底色默认取
                                        // `text_edit_bg_color`（未设时回落 extreme_bg_color），
                                        // 这里钉成"内嵌浅灰"，浅绿就只代表"可以点的按钮"。
                                        v.text_edit_bg_color = Some(p.inner);
                                        // 只染"按钮底"：bg_stroke 一律不动 —— 它是输入框/数值框的边框来源，
                                        // 一起染绿会让输入框和按钮长成一个样（实测确实糊成一片）。
                                        v.widgets.inactive.weak_bg_fill = p.accent_weak;
                                        v.widgets.hovered.weak_bg_fill =
                                            theme::mix(p.accent_weak, p.accent, 0.25);
                                        v.widgets.active.weak_bg_fill =
                                            theme::mix(p.accent_weak, p.accent, 0.40);
                                        ui.set_visuals(v);
                                    }
                                    ui.add_space(4.0);

                // ---- 软件源（v1.54）
                // 放在最上面：换源决定"整个软件库从哪儿来"，优先级高于更新策略
                {
                    use crate::settings::SourceMode;
                    let pal_s = theme::pal(ui);
                    let weak_s = ui.visuals().weak_text_color();
                    theme::section_title(ui, "软件源");
                    ui.add_space(2.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label("获取软件源方式");
                        for m in [SourceMode::Network, SourceMode::Local] {
                            if toggle_chip(
                                ui,
                                self.prefs.source_mode == m,
                                m.label(),
                                true,
                                m.hint(),
                            )
                            .clicked()
                            {
                                self.prefs.source_mode = m;
                                self.src_msg = None;
                                changed = true;
                                // 切到离线时，程序目录下若已有现成的 appsource.json 就先填上，
                                // 省得用户再点一次"选择…"（U 盘里通常就有一份）
                                if m == SourceMode::Local && self.prefs.source_file.trim().is_empty() {
                                    let guess = self.root.join("appsource.json");
                                    if guess.is_file() {
                                        // 存相对 root 的文件名：换盘/换机后路径自动跟着走
                                        self.prefs.source_file = "appsource.json".to_string();
                                    }
                                }
                            }
                        }
                    });
                    ui.label(
                        egui::RichText::new(self.prefs.source_mode.hint())
                            .small()
                            .color(weak_s),
                    );

                    if self.prefs.source_mode == SourceMode::Network {
                        ui.add_space(4.0);
                        ui.label("软件源地址");
                        let busy = self.verify_rx.is_some();
                        // 独占一整行：源地址通常很长，挤在按钮旁边只会看到 "https://api.github.com/…"
                        if ui
                            .add_enabled_ui(!busy, |ui| {
                                text_field(
                                    ui,
                                    &mut self.src_draft,
                                    true,
                                    f32::INFINITY,
                                    1,
                                    crate::source::DEFAULT_URL,
                                )
                            })
                            .inner
                            .on_hover_text(
                                "留空 = 用内置的默认软件源；\n填了自己的地址后要点「验证并保存」，格式不合格不会保存",
                            )
                            .changed()
                        {
                            self.src_msg = None;
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "留空就用内置的默认软件源，不用填写也不用验证；填了自己的地址才需要验证",
                                )
                                .small()
                                .color(weak_s),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label("源文件");
                            let shown = {
                                let f = self.prefs.source_file.trim();
                                if f.is_empty() {
                                    "（还没选）".to_string()
                                } else {
                                    std::path::Path::new(f)
                                        .file_name()
                                        .map(|s| s.to_string_lossy().to_string())
                                        .unwrap_or_else(|| f.to_string())
                                }
                            };
                            ui.add(
                                egui::Label::new(egui::RichText::new(shown).color(weak_s))
                                    .truncate(),
                            )
                            .on_hover_text({
                                let f = self.prefs.source_file.trim();
                                if f.is_empty() {
                                    "还没选文件：点下面的「导入清单…」选一份".to_string()
                                } else {
                                    f.to_string()
                                }
                            });
                        });
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(
                                    "离线模式只读这份文件、不联网；还没选文件时用下面的「导入清单…」选一份，选完它就是离线源",
                                )
                                .small()
                                .color(weak_s),
                            )
                            .wrap(),
                        );
                    }

                    // 导出：当前清单本身就能当源（格式与 appsource.json 完全一致）
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        // 网络源的「验证并保存」跟鞋在这一行，两种模式都只有一个动作行，视觉更整
                        if self.prefs.source_mode == SourceMode::Network {
                            let busy = self.verify_rx.is_some();
                            if act_button(
                                ui,
                                p,
                                None,
                                if busy { "验证中…" } else { "验证并保存" },
                                ActKind::Tonal,
                                "拉一次这个地址，按软件源格式严格校验；通过才写进配置并立刻生效",
                            )
                            .clicked()
                                && !busy
                            {
                                self.verify_source_url(ui.ctx());
                            }
                        }
                        if act_button(
                            ui,
                            p,
                            None,
                            "导入清单…",
                            ActKind::Tonal,
                            if self.prefs.source_mode == SourceMode::Local {
                                "选一份 appsource.json 或本程序导出过的清单 json：只补当前清单里没有的分类和包，已有条目一个字段都不动；离线模式下这份文件同时会放到程序目录，成为离线源"
                            } else {
                                "选一份 appsource.json 或本程序导出过的清单 json：只补当前清单里没有的分类和包，已有条目一个字段都不动（也可以把 json 直接拖进窗口）"
                            },
                        )
                        .clicked()
                        {
                            let dir = self.root.to_string_lossy().to_string();
                            if let Some(p) = crate::picker::pick_json(Some(&dir)) {
                                // 离线模式：选中的文件同时登记成离线源（原「选择…」的职责）
                                if self.prefs.source_mode == SourceMode::Local {
                                    self.adopt_local_source(&p);
                                    changed = true;
                                }
                                self.import_list_file(&p);
                            }
                        }
                        if act_button(
                            ui,
                            p,
                            None,
                            "导出当前清单为软件源…",
                            ActKind::Tonal,
                            "把当前清单写成 appsource.json，覆盖程序目录里那份（和 UDiskTools.exe 同目录）：格式与远端软件源完全一致，可以直接分享给别人，也能当离线源或备份",
                        )
                        .clicked()
                        {
                            self.export_catalog();
                            self.src_msg = Some((
                                true,
                                "已写入程序目录的 appsource.json（与软件源格式一致）".to_string(),
                            ));
                        }
                    });

                    if let Some((ok, msg)) = self.src_msg.clone() {
                        let col = if ok { pal_s.accent_dark } else { pal_s.warn };
                        ui.add(
                            egui::Label::new(egui::RichText::new(msg).small().color(col)).wrap(),
                        );
                    }
                }
                theme::section_sep(ui, theme::pal(ui));

                let weak = ui.visuals().weak_text_color();
                // ---- 更新（Q2 / FR-08.10 / FR-13.3）
                theme::section_title(ui, "更新");
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("更新方式");
                    for m in [
                        crate::settings::UpdateMode::Auto,
                        crate::settings::UpdateMode::Manual,
                    ] {
                        if toggle_chip(
                            ui,
                            self.prefs.update_mode == m,
                            m.label(),
                            true,
                            m.hint(),
                        )
                        .clicked()
                        {
                            self.prefs.update_mode = m;
                            changed = true;
                        }
                    }
                });
                ui.label(
                    egui::RichText::new(self.prefs.update_mode.hint())
                        .small()
                        .color(weak),
                );
                ui.add_space(6.0);

                if toggle_chip(
                    ui,
                    self.prefs.check_on_start,
                    "启动时检查更新",
                    false,
                    "关闭后只能在设置里点「检查软件源清单」手动触发",
                )
                .clicked()
                {
                    self.prefs.check_on_start = !self.prefs.check_on_start;
                    changed = true;
                }

                ui.horizontal_wrapped(|ui| {
                    ui.label("检查间隔");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.prefs.update_interval_hours)
                                .range(0..=168)
                                .suffix(" 小时"),
                        )
                        .on_hover_text("距上次成功拉取超过这个时长才自动检查；0 = 每次启动都查")
                        .changed()
                    {
                        changed = true;
                    }
                    ui.label(
                        egui::RichText::new("（0 = 每次启动都查）")
                            .small()
                            .color(weak),
                    );
                });

                let mut mb = self.prefs.auto_update_max_mb;
                ui.horizontal_wrapped(|ui| {
                    ui.label("自动更新单包上限");
                    if ui
                        .add(egui::DragValue::new(&mut mb).range(0..=4096).suffix(" MB"))
                        .on_hover_text("静默更新时单次下载超过这个体积就跳过并提示；0 = 不限制（默认 512 MB）")
                        .changed()
                    {
                        self.prefs.auto_update_max_mb = mb;
                        changed = true;
                    }
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new("手动点「更新此包 / 全部更新」不受此上限约束")
                            .small()
                            .color(weak),
                    )
                    .wrap(),
                );

                // v1.47：保留旧版本（全局默认）。单个包可在新建/编辑软件包里单独决定
                ui.add_space(6.0);
                if toggle_chip(
                    ui,
                    self.prefs.keep_old,
                    "更新时保留旧版本（全局默认）",
                    false,
                    "勾上：替换前把旧文件复制到 包目录\\.versions\\<时间戳>\\，只留最近 1 份。\n\
                     不勾：更新成功后删掉本次备份，磁盘只留新版本。\n\
                     单个软件包可在「编辑软件包」里单独设置，优先于这里。",
                )
                .clicked()
                {
                    self.prefs.keep_old = !self.prefs.keep_old;
                    changed = true;
                }
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "默认不保留。新建软件包时会按这里的勾选状态给该包填初值，之后以包自己的设置为准",
                        )
                        .small()
                        .color(weak),
                    )
                    .wrap(),
                );

                // FR-08.4 下载镜像：一行一个模板，{url} 为原地址占位；按序尝试后回落直连
                ui.add_space(6.0);
                ui.label("下载镜像（每行一个，{url} 为原始地址）");
                let mut mtext = self.prefs.mirrors.join("\n");
                if text_field(
                    ui,
                    &mut mtext,
                    false,
                    f32::INFINITY,
                    2,
                    "https://fastgit.cc/{url}",
                )
                .on_hover_text(
                    "只对公开 GitHub 资产生效，按顺序尝试、全失败再回落直连；留空 = 纯直连。带凭据的私有资产不走镜像",
                )
                .changed()
                {
                    self.prefs.mirrors = mtext
                        .lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect();
                    changed = true;
                }
                ui.label(
                    egui::RichText::new(
                        "内置一组加速前缀（最快的一条排在前面），某个失效时删掉那一行即可；留空仍会走内置",
                    )
                    .small()
                    .color(weak),
                );

                // FR-13.12（v1.33）附加源：主源优先，附加源只补主源没有的包
                ui.add_space(6.0);
                ui.label("附加源（每行一个 URL，主源优先）");
                let mut stext = self.prefs.extra_sources.join("\n");
                if text_field(
                    ui,
                    &mut stext,
                    false,
                    f32::INFINITY,
                    2,
                    "https://example.com/appsource.json",
                )
                .on_hover_text(
                    "朋友分享的 appsource.json 或 raw 地址，按顺序在主源之后拉取；同 id 一律主源胜出，附加源只补主源没有的包。某条拉取失败只跳过它，不影响其它源",
                )
                .changed()
                {
                    self.prefs.extra_sources = stext
                        .lines()
                        .map(|l| l.trim().to_string())
                        .filter(|l| !l.is_empty())
                        .collect();
                    changed = true;
                }
                ui.label(
                    egui::RichText::new("用于订阅别人推荐的清单；补进来的包会标注来源")
                        .small()
                        .color(weak),
                );

                theme::section_sep(ui, theme::pal(ui));

                // ---- 下载（v1.45）：并发上限 + 源清单检查（原来在顶栏）
                theme::section_title(ui, "下载");
                ui.horizontal_wrapped(|ui| {
                    ui.label("同时下载数量");
                    // 轨道色临时改成 hover 灰（同「界面字号」）：主题把 inactive 底设成纯白，白卡片上看不见
                    let pal = theme::pal(ui);
                    let mut n = self.prefs.max_dl.clamp(1, 5);
                    let resp = ui
                        .scope(|ui| {
                            ui.visuals_mut().widgets.inactive.bg_fill = pal.hover;
                            ui.visuals_mut().widgets.inactive.weak_bg_fill = pal.hover;
                            ui.visuals_mut().widgets.hovered.bg_fill = pal.hover;
                            ui.visuals_mut().widgets.hovered.weak_bg_fill = pal.hover;
                            ui.visuals_mut().widgets.active.bg_fill = pal.accent_weak;
                            ui.spacing_mut().slider_width = 140.0;
                            ui.add(
                                egui::Slider::new(&mut n, 1..=5)
                                    .step_by(1.0)
                                    .custom_formatter(|v, _| format!("{v:.0} 个")),
                            )
                        })
                        .inner;
                    if resp
                        .on_hover_text(
                            "GitHub 导入、其他版本下载、软件库更新共用这个并发上限；多出来的先排队",
                        )
                        .changed()
                    {
                        self.prefs.max_dl = n;
                        changed = true;
                    }
                    ui.label(
                        egui::RichText::new("（1~5，默认 3）")
                            .small()
                            .color(weak),
                    );
                });
                ui.add_space(4.0);
                // v1.87：软件保存目录（默认 <数据目录>/apps，可换到别的盘）
                // 换目录 = 把已有软件拷过去并删旧目录，所以要确认 + 进度窗口。
                let apps_now = crate::paths::apps_root(&self.root);
                ui.horizontal_wrapped(|ui| {
                    ui.label("软件保存目录");
                    ui.label(
                        egui::RichText::new(apps_now.display().to_string())
                            .small()
                            .color(weak),
                    );
                });
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("更改…")
                        .on_hover_text(
                            "把软件包目录换到别的盘或别的文件夹；已有软件会被迁移过去（逐个文件拷贝，耗时视体积而定）",
                        )
                        .clicked()
                        && let Some(p) = crate::picker::pick_dir(
                            "选择软件保存目录（软件会全部迁移到这里）",
                        )
                    {
                        self.ask_migrate(p);
                    }
                    if !self.prefs.apps_dir.trim().is_empty()
                        && ui
                            .button("恢复默认")
                            .on_hover_text(format!("改回 {}", self.root.join("apps").display()))
                            .clicked()
                    {
                        self.ask_migrate(self.root.join("apps"));
                    }
                });
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(
                            "下载与更新都先落到临时目录，校验通过后再搬进这个目录；改目录会先确认再迁移，迁移期间请先别关软件",
                        )
                        .small()
                        .color(weak),
                    )
                    .wrap(),
                );

                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("检查软件源清单")
                        .on_hover_text(
                            "拉取软件源清单与本地比对，列出可补的包与版本差异",
                        )
                        .clicked()
                    {
                        self.show_upd = true;
                        self.start_update_check(ui.ctx());
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "查当前软件源里有没有新包、有没有新版本；查某个软件自己的上游版本，用顶栏「软件库更新」",
                    )
                    .small()
                    .color(weak),
                );

                theme::section_sep(ui, theme::pal(ui));

                // ---- 日志（FR-11.1 / 11.3）：压成一行，设置面板本来就长
                theme::section_title(ui, "日志");
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("打开日志目录")
                        .on_hover_text(format!(
                            "每次运行的事件、更新与崩溃信息都写在这里：\n{}",
                            crate::log::current_path(&self.root).display()
                        ))
                        .clicked()
                    {
                        let dir = crate::log::dir_of(&self.root);
                        let _ = std::fs::create_dir_all(&dir);
                        crate::shell::open_path(&dir).ok();
                    }
                    ui.label(
                        egui::RichText::new(if !self.readonly {
                            "记录中 · 每天一个文件 / 单文件 5 MB / 保留 7 天"
                        } else {
                            "未启用（目录不可写）"
                        })
                        .small()
                        .color(weak),
                    );
                });

                theme::section_sep(ui, theme::pal(ui));

                // ---- 界面
                theme::section_title(ui, "界面");
                ui.add_space(2.0);
                // 字号排在最前：它一改，窗口逻辑高度就变，放下面容易被挤出可视区
                ui.horizontal_wrapped(|ui| {
                    ui.label("界面字号");
                    // v1.47b：档位按钮取代连续滑块。
                    // 原来每拖过 5% 就 apply_font_scale 一次（重建字体图集 + 全套尺寸重算），
                    // 而且滑块自身也随字号变高变位、指针追不上——拖动时整屏一跳一跳。
                    // 现在点一次应用一次，界面只在点击的瞬间变一下，操作可预期。
                    let p = theme::pal(ui);
                    let s = theme::scale();
                    for (v, label) in [
                        (0.9_f32, "90%"),
                        (1.0, "100%"),
                        (1.1, "110%"),
                        (1.25, "125%"),
                        (1.5, "150%"),
                    ] {
                        let on = (self.zoom - v).abs() < 0.001;
                        let text = egui::RichText::new(label)
                            .size(theme::fs(11.5))
                            .color(if on {
                                egui::Color32::WHITE
                            } else {
                                p.text
                            });
                        let btn = egui::Button::new(text)
                            .fill(if on { p.accent } else { p.inner })
                            .stroke(egui::Stroke::new(
                                1.0,
                                if on { p.accent } else { p.line },
                            ))
                            .min_size(egui::vec2(46.0 * s, 24.0 * s));
                        let resp = ui.add(btn).on_hover_text(match v {
                            0.9 => "比默认字号小一档，一屏能多放内容",
                            1.0 => "默认字号，推荐",
                            1.1 => "稍大一点，长时间看不累",
                            1.25 => "明显放大，适合高分屏",
                            _ => "最大档，一屏放得最少",
                        });
                        if resp.clicked() && !on {
                            self.zoom = v;
                            self.prefs.ui_scale = v;
                            self.apply_font_scale(ctx);
                            changed = true;
                        }
                    }
                    if (self.zoom - 1.0).abs() > 0.001
                        && ui
                            .button(egui::RichText::new("重置").size(theme::fs(11.0)))
                            .on_hover_text("恢复到 100% 默认字号")
                            .clicked()
                    {
                        self.zoom = 1.0;
                        self.prefs.ui_scale = 1.0;
                        self.apply_font_scale(ctx);
                        changed = true;
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "只放大界面字体，窗口大小保持不变；字号变大后一屏能放的内容会变少，属正常。\
                         每点一次应用一档。",
                    )
                    .small()
                    .color(weak),
                );
                ui.add_space(4.0);
                let mut dark = ui.visuals().dark_mode;
                if toggle_chip(ui, dark, "深色主题", false, "").clicked() {
                    dark = !dark;
                    ctx.set_theme(if dark {
                        egui::ThemePreference::Dark
                    } else {
                        egui::ThemePreference::Light
                    });
                    self.prefs.dark = dark;
                    changed = true;
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("默认视图");
                    for v in View::ALL {
                        // v1.54c：和上面单选项统一成绿胶囊，别再一半胶囊一半灰标签
                        if toggle_chip(ui, self.prefs.view == v, v.label(), true, "").clicked() {
                            self.prefs.view = v;
                            changed = true;
                        }
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    // v1.23：主界面不再放这一档，只留在这里（只对大图标视图有意义）
                    ui.label("大图标尺寸")
                        .on_hover_text("只影响「大图标」视图的图标尺寸");
                    for (px, name) in [(64u32, "大 64"), (48, "中 48"), (32, "小 32")] {
                        if toggle_chip(ui, self.prefs.icon_size == px, name, true, "").clicked() {
                            self.prefs.icon_size = px;
                            changed = true;
                        }
                    }
                });

                theme::section_sep(ui, theme::pal(ui));

                // ---- 展开模式（FR-05.24）
                // v1.74：这四颗勾选原来一条一行竖着堆，面板不宽的情况下白占四行高度。
                // 改成一行横排、窄了自动换行——两两并排时观感最像"一组开关"。
                ui.horizontal_wrapped(|ui| {
                    if toggle_chip(
                        ui,
                        self.prefs.expand_programs,
                        "展开模式",
                        false,
                        "开启后「大图标」视图把包里的每个程序平铺成独立图标，双击直接启动那个程序",
                    )
                    .clicked()
                    {
                        self.prefs.expand_programs = !self.prefs.expand_programs;
                        changed = true;
                    }
                    if toggle_chip(
                        ui,
                        self.prefs.minimize_on_start,
                        "启动后最小化",
                        false,
                        "勾上后本程序启动即收进任务栏，方便它自己再去启动别的工具（不常驻托盘，点任务栏图标恢复）",
                    )
                    .clicked()
                    {
                        self.prefs.minimize_on_start = !self.prefs.minimize_on_start;
                        changed = true;
                    }
                    // v1.34 托盘常驻
                    if toggle_chip(
                        ui,
                        self.prefs.tray_icon,
                        "显示托盘图标",
                        false,
                        "通知区显示一个图标：左键点它把窗口叫回来，右键出「显示 / 隐藏 / 退出」菜单",
                    )
                    .clicked()
                    {
                        self.prefs.tray_icon = !self.prefs.tray_icon;
                        changed = true;
                        apply_tray = true;
                    }
                    if toggle_chip(
                        ui,
                        self.prefs.tray_on_close,
                        "关闭时收进托盘",
                        false,
                        "勾上后点窗口的 × 不退出，只隐藏；真正退出要在托盘图标右键菜单里选「退出」（或先取消本项）",
                    )
                    .clicked()
                    {
                        self.prefs.tray_on_close = !self.prefs.tray_on_close;
                        changed = true;
                    }
                });

                theme::section_sep(ui, theme::pal(ui));

                // ---- 回收站（FR-14.6）
                theme::section_title(ui, "回收站");
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("保留");
                    if ui
                        .add(
                            egui::DragValue::new(&mut self.prefs.trash_days)
                                .range(0..=365)
                                .suffix(" 天"),
                        )
                        .on_hover_text("超过这个天数的项目在下次启动时自动清理；0 = 不自动清理")
                        .changed()
                    {
                        changed = true;
                    }
                    if ui
                        .button("清空回收站")
                        .on_hover_text("永久删除回收站里的全部项目，不可恢复")
                        .clicked()
                    {
                        let (n, bytes) = self.empty_trash();
                        self.status = if n == 0 {
                            "回收站已经是空的".to_string()
                        } else {
                            format!("已清空回收站：{n} 项 / {:.1} MB", bytes as f64 / 1_048_576.0)
                        };
                        changed = true;
                    }
                });
                ui.label(
                    egui::RichText::new(
                        "删除的包先进回收站，10 秒内可在状态栏撤销；超过保留天数后只能在这里手工还原",
                    )
                    .small()
                    .color(weak),
                );
                theme::section_sep(ui, theme::pal(ui));

                // ---- 本程序（v1.56：自更新）
                {
                    let pal = theme::pal(ui);
                    theme::section_title(ui, "本程序");
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(format!(
                            "版本 v{} · 单文件，更新只替换 UDiskTools.exe 这一份",
                            crate::selfup::VERSION
                        ))
                        .small()
                        .color(weak),
                    );
                    ui.add_space(3.0);
                    let checking = su.as_ref().is_some_and(|s| s.checking);
                    ui.horizontal_wrapped(|ui| {
                        if act_button(
                            ui,
                            pal,
                            None,
                            if checking {
                                "正在查询…"
                            } else {
                                "检查新版本"
                            },
                            ActKind::Primary,
                            "查本项目在 GitHub 上的最新发布，和本机版本比对。只查询，不改任何文件",
                        )
                        .clicked()
                        {
                            want_self_check = true;
                        }
                        if let Some(info) = su.as_ref().and_then(|s| s.info.as_ref())
                            && !info.page.is_empty()
                            && act_button(
                                ui,
                                pal,
                                None,
                                "看发布页",
                                ActKind::Link,
                                "在浏览器打开这次发布的更新说明",
                            )
                            .clicked()
                        {
                            want_self_page = true;
                        }
                    });
                    if let Some(s) = &su {
                        if !s.err.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("⚠ {}", s.err))
                                    .small()
                                    .color(pal.warn),
                            );
                        }
                        if !s.dl_err.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("⚠ {}", s.dl_err))
                                    .small()
                                    .color(pal.warn),
                            );
                        }
                        if let Some(info) = &s.info {
                            if s.staged.is_some() {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "新版本 v{} 已下载（{}），等替换",
                                        info.version,
                                        human_bytes(info.size)
                                    ))
                                    .small()
                                    .color(pal.accent_dark),
                                );
                                ui.add_space(2.0);
                                if act_button(
                                    ui,
                                    pal,
                                    None,
                                    "立即重启并替换",
                                    ActKind::Primary,
                                    "关掉当前进程，把新版本换上来并重新打开；旧版本留成 UDiskTools.old.exe，想退回改个名字即可",
                                )
                                .clicked()
                                {
                                    want_self_swap = true;
                                }
                            } else if let Some(live) = &s.live {
                                ui.add_space(2.0);
                                ui.add(
                                    egui::ProgressBar::new(live.ratio())
                                        .desired_width(240.0)
                                        .text(format!(
                                            "{} / {}",
                                            human_bytes(live.got()),
                                            human_bytes(info.size)
                                        )),
                                );
                                let hint = live.hint();
                                if !hint.is_empty() {
                                    ui.label(
                                        egui::RichText::new(format!("来源：{hint}"))
                                            .small()
                                            .color(weak),
                                    );
                                }
                            } else if info.newer {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "发现新版本 {}（{}）{}",
                                        info.tag,
                                        human_bytes(info.size),
                                        if info.sha256.is_some() {
                                            " · 上游带 SHA-256"
                                        } else {
                                            " · 上游没给校验值"
                                        }
                                    ))
                                    .small()
                                    .color(pal.accent_dark),
                                );
                                if !info.notes.is_empty() {
                                    ui.label(
                                        egui::RichText::new(&info.notes).small().color(weak),
                                    );
                                }
                                ui.add_space(2.0);
                                if act_button(
                                    ui,
                                    pal,
                                    None,
                                    "下载新版本",
                                    ActKind::Primary,
                                    "把新版本下到程序目录（UDiskTools.new.exe），校验体积与 SHA-256 通过后再让你决定什么时候替换",
                                )
                                .clicked()
                                {
                                    want_self_dl = true;
                                }
                            } else {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "线上最新 v{}，本机 v{} 不比它旧（可能还没发布）",
                                        info.version,
                                        crate::selfup::VERSION
                                    ))
                                    .small()
                                    .color(weak),
                                );
                            }
                        }
                    }
                    ui.label(
                        egui::RichText::new(
                            "下载走设置里的镜像链；校验不过不会换上去，旧版本永远留着能回退",
                        )
                        .small()
                        .color(weak),
                    );
                }

                theme::section_sep(ui, theme::pal(ui));

                // ---- 只读信息
                theme::section_title(ui, "当前环境");
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(format!("源：{}", self.source_url))
                        .small()
                        .monospace()
                        .color(weak),
                );
                let has_token = crate::cred::has_token(&self.root);
                ui.label(
                    egui::RichText::new(if has_token {
                        "凭据：已保存（仅本机当前账户可解密）"
                    } else {
                        "凭据：未配置（私有仓库需要访问令牌，可在「软件库更新」面板填写）"
                    })
                    .small()
                    .color(weak),
                );
                ui.label(
                    egui::RichText::new(format!("数据目录：{}", self.root.display()))
                        .small()
                        .monospace()
                        .color(weak),
                );
                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    if act_button(
                        ui,
                        theme::pal(ui),
                        None,
                        "扫描损坏文件",
                        ActKind::Tonal,
                        "逐包重算校验值，列出被改动或缺失的文件。单个包也可以右键「重算校验值」单独检查",
                    )
                    .clicked()
                    {
                        self.scan_pkgs();
                    }
                    if act_button(
                        ui,
                        theme::pal(ui),
                        None,
                        "与另一块 U 盘对比",
                        ActKind::Tonal,
                        "选另一块 U 盘的根目录，列出仅本地有 / 仅对方有 / 版本不同的包。只读，两边都不改动",
                    )
                    .clicked()
                    {
                        want_cmp = true;
                    }
                });
                                });
                            });
                    });
            });
        // 记住拖动后的位置（下次打开还在原处）
        self.settings_pos = Some(area.response.rect.min);

        self.show_settings = open;
        if want_cmp {
            // v1.49：设置面板留在原地（用户可能还要继续调），对比面板盖在上面
            self.cmp = Some(CmpPanel::new());
        }
        // v1.56：自更新区四个动作（都在设置面板关掉之后做，避免在闭包里改 self）
        if want_self_page
            && let Some(page) = self
                .selfup
                .as_ref()
                .and_then(|s| s.info.as_ref())
                .map(|i| i.page.clone())
            && !page.is_empty()
            && let Err(e) = crate::shell::open_url(&page)
        {
            self.status = format!("打不开发布页：{}", first_line(&e));
        }
        if want_self_dl {
            self.begin_self_download(ctx);
        }
        if want_self_swap {
            self.swap_self();
        }
        if want_self_check {
            self.begin_self_check(ctx);
        }
        if apply_tray {
            if self.prefs.tray_icon {
                if self.tray.is_none() {
                    self.tray = crate::tray::Tray::init(&format!(
                        "UDiskTools · {} 个包",
                        self.catalog.packages.len()
                    ));
                }
                self.status = if self.tray.is_some() {
                    "托盘图标已启用（左键点图标回窗口，右键出菜单）".to_string()
                } else {
                    "托盘图标没建起来（系统没给通知区，主窗口不受影响）".to_string()
                };
            } else {
                self.tray = None;
                self.status = "托盘图标已关闭".to_string();
            }
        }
        if changed {
            self.prefs.save(&self.root).ok();
            self.touch_prefs();
            self.status = format!(
                "设置已保存：{} · 检查间隔 {} 小时",
                self.prefs.update_mode.label(),
                self.prefs.update_interval_hours
            );
        }
    }
}
