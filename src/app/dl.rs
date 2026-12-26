//! v1.84：下载中心（顶栏下载按钮 / 状态栏进度条打开的那张 Edge 风格队列面板）。
//!
//! 从 pp.rs 原样搬出来的第一块：dl_center 一个人就 1269 行，
//! 又把 pp.rs 顶到 1.9 万行（占全项目近一半）。impl App 允许跨文件写，
//! 所以这里只搬绘制代码，状态、调度、下载逻辑仍旧留在 pp.rs。
//!
//! 加新东西时：只跟界面的放这里，改状态机的放 pp.rs。

use super::*;

impl App {
    /// v1.89：一条下载/更新任务的「打开目录」该开哪儿。
    ///
    /// - 有包 id 且清单里找得到 → **这个包自己的目录**（`apps/<分类>/<id>`）
    /// - 任务还没登记成功（没有包 id）→ 它的目标分类目录（目录可能还没建）
    /// - 连分类都没有 → apps 根
    ///
    /// 不再一律指向 apps 根：那样三条任务点「打开目录」开的都是同一个总目录，
    /// 用户还得自己再找一层。
    fn dl_task_dir(&self, pkg_id: Option<&str>, cat: &str) -> Option<PathBuf> {
        if let Some(id) = pkg_id
            && let Some(pkg) = self.catalog.packages.iter().find(|p| p.id == id)
        {
            return Some(pkg_dir_of(&self.root, pkg));
        }
        let root = crate::paths::apps_root(&self.root);
        let cat = cat.trim();
        if !cat.is_empty() {
            let d = root.join(cat);
            if d.is_dir() {
                return Some(d);
            }
        }
        Some(root)
    }

    /// v1.37：Edge 风格的下载中心（顶栏下载按钮、状态栏进度条都打开这里）。
    ///
    /// 以前 GitHub 导入、其他版本下载、整包更新各自为政：前两个各有一个弹窗，
    /// 更新只在状态栏留一行——想看"我到底在下什么"得挨个点，也分不清谁快谁卡。
    /// 这里合成一张面板：一条任务一张小卡（类型图标 + 标题 + 状态、进度条、
    /// 大小·速度·剩余、来源·落点、这一条自己的操作），底部是全局的取消/清理。
    ///
    /// v1.45：同一时刻可以有好几条在跑（上限来自设置），面板按 `dl → 排队 → var → upds → 整包更新`
    /// 的顺序列，每条的暂停 / 继续 / 取消 / 移除都只作用于它自己。
    pub(super) fn dl_center(&mut self, ctx: &egui::Context) {
        if !self.show_dl {
            return;
        }
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Kind {
            Import,
            Variant,
            Apply,
            /// v1.45：软件库更新（每包一条）
            Upd,
            /// v1.41：排队等前面那条结束，还没开始
            Queued,
        }
        struct Item {
            kind: Kind,
            /// v1.45：这条任务在 `dl` / `var` / `upds` 里的 id（排队项没有）
            id: Option<u64>,
            title: String,
            tag: String,
            line: String,
            note: String,
            frac: f32,
            live: bool,
            bad: bool,
            dir: Option<PathBuf>,
            /// v1.41：这是排队项（不算"已结束"，也不占进度条）
            queued: bool,
            /// 排队项在 `gh_queue` 里的下标
            qpos: Option<usize>,
            /// v1.42：已暂停（进度条与百分比留在停手那一刻）
            paused: bool,
            /// v1.62：已经点过「取消」，线程还在收尾（最多 1.5 s）——
            /// 这一栏不再给"取消"按钮，改成「取消中…」并压住整卡操作，防止连点
            cancelling: bool,
        }

        let mut items: Vec<Item> = Vec::new();
        for j in &self.dl {
            let sn = j.live.snap();
            let frac = if sn.total > 0 && sn.phase != ghimport::Phase::Api {
                (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
            } else if j.done.is_some() {
                1.0
            } else {
                0.0
            };
            let mut line = String::new();
            // v1.46：已经结束的任务不再显示"正在查最新 release…"这种进行中的话术
            if sn.phase == ghimport::Phase::Api && j.done.is_none() {
                line.push_str("正在查最新 release…");
            } else if sn.total > 0 {
                line.push_str(&format!(
                    "{} / {}",
                    human_bytes(sn.got),
                    human_bytes(sn.total)
                ));
            } else if sn.got > 0 {
                line.push_str(&human_bytes(sn.got));
            }
            if j.done.is_none() && sn.phase == ghimport::Phase::Download && j.speed > 1.0 {
                line.push_str(&format!(" · {}/s", human_bytes(j.speed as u64)));
                let left = sn.total.saturating_sub(sn.got) as f64 / j.speed;
                if left.is_finite() && left > 0.5 && left < 3600.0 {
                    line.push_str(&format!(" · 剩 {}", human_dur(left as u64)));
                }
            }
            // v1.69：任务已结束（已导入/失败/取消）或暂停时不再挂 hint——
            // 否则会出现「已导入 · 清单里已出现 X」下面还写着「来源 已解压，等待登记」
            // 这种自相矛盾的残留（hint 是最后一步设的，收尾后没人清）。
            let live_hint = j.done.is_none() && !j.paused && !j.live.cancelled();
            if live_hint && !sn.hint.is_empty() {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("来源 {}", sn.hint));
            }
            // v1.42：暂停中不再刷"已用"，那串秒数对停住的任务没有意义
            if j.done.is_none() && !j.paused {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("已用 {:.0}s", j.t0.elapsed().as_secs_f32()));
            }
            let (tag, bad, note) = match &j.done {
                Some(Ok(n)) => ("已导入".to_string(), false, format!("清单里已出现 {n}")),
                Some(Err(e)) => (
                    if e == crate::fetch::PAUSED {
                        "已取消".to_string()
                    } else {
                        "失败".to_string()
                    },
                    true,
                    e.clone(),
                ),
                // v1.42：暂停与"进行中"要分开——暂停时线程已经退出，点的是「继续」
                None if j.paused => (
                    "已暂停".to_string(),
                    false,
                    "分片已保留，点「继续」接着下".to_string(),
                ),
                // v1.62：点了取消、线程还在收尾
                None if j.live.cancelled() => (
                    "取消中".to_string(),
                    false,
                    "已通知停手，分片随后清理".to_string(),
                ),
                None => ("进行中".to_string(), false, String::new()),
            };
            items.push(Item {
                kind: Kind::Import,
                id: Some(j.id),
                title: j.title.clone(),
                tag,
                line,
                note,
                frac,
                live: j.done.is_none() && !j.paused,
                bad,
                // v1.87：「打开目录」要指向软件的**实际保存目录**，临时区只是过路的地方
                // v1.89：进一步指到**这个软件自己的目录**（apps/<分类>/<id>）；
                // 任务还没登记成功（没有包 id）就先退到它的目标分类目录
                dir: self.dl_task_dir(j.pkg_id.as_deref(), &j.cat),
                queued: false,
                qpos: None,
                paused: j.paused,
                cancelling: j.done.is_none() && j.live.cancelled(),
            });
        }
        // v1.41：排队中的一键导入也列出来——点了"拉取并新建"却没动静，就是因为看不到它
        for (i, q) in self.gh_queue.iter().enumerate() {
            let title = match &q.asset {
                Some(a) => format!("{} · {a}", q.repo),
                None => format!("{} · 最新 release", q.repo),
            };
            items.push(Item {
                kind: Kind::Queued,
                id: None,
                title,
                tag: "排队中".to_string(),
                line: format!("第 {} 位，有空位就自动开始", i + 1),
                note: String::new(),
                frac: 0.0,
                live: false,
                bad: false,
                dir: None,
                queued: true,
                qpos: Some(i),
                paused: false,
                cancelling: false,
            });
        }
        // v1.45：还没轮到槽位的变体 / 更新也列出来（不然"全部更新"点了像没反应）
        for (i, p) in self.pend.iter().enumerate() {
            let (title, kind) = match p {
                Pend::Var { name, .. } => (name.clone(), Kind::Variant),
                Pend::Upd { to, pkg_id } => {
                    let name = self
                        .catalog
                        .packages
                        .iter()
                        .find(|x| &x.id == pkg_id)
                        .map(|x| x.name.clone())
                        .unwrap_or_else(|| pkg_id.clone());
                    (
                        if to.is_empty() {
                            name
                        } else {
                            format!("{name} → {to}")
                        },
                        Kind::Upd,
                    )
                }
            };
            items.push(Item {
                kind,
                id: None,
                title,
                tag: "排队中".to_string(),
                line: format!("第 {} 位，有空位就自动开始", i + 1),
                note: String::new(),
                frac: 0.0,
                live: false,
                bad: false,
                dir: None,
                queued: true,
                // 变体 / 更新的排队项在 `pend` 里，用负数偏移区分（`queue_drop` 只认 gh_queue）
                qpos: None,
                paused: false,
                cancelling: false,
            });
        }
        for j in &self.var {
            let sn = j.live.snap();
            let frac = if sn.total > 0 {
                (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
            } else if j.done.is_some() {
                1.0
            } else {
                0.0
            };
            let mut line = String::new();
            if sn.total > 0 {
                line.push_str(&format!(
                    "{} / {}",
                    human_bytes(sn.got),
                    human_bytes(sn.total)
                ));
            } else if sn.got > 0 {
                line.push_str(&human_bytes(sn.got));
            }
            if j.done.is_none() && j.speed > 1.0 {
                line.push_str(&format!(" · {}/s", human_bytes(j.speed as u64)));
                let left = sn.total.saturating_sub(sn.got) as f64 / j.speed;
                if left.is_finite() && left > 0.5 && left < 3600.0 {
                    line.push_str(&format!(" · 剩 {}", human_dur(left as u64)));
                }
            }
            // v1.69：任务收尾后 `hint` 没人清（最后一步定的是"已解压，等待登记"），
            // 会和「已导入」自相矛盾，只在进行中显示
            let live_hint = j.done.is_none() && !j.paused && !j.live.cancelled();
            if live_hint && !sn.hint.is_empty() {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("来源 {}", sn.hint));
            }
            // v1.42：暂停中不再刷"已用"，那串秒数对停住的任务没有意义
            if j.done.is_none() && !j.paused {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("已用 {:.0}s", j.t0.elapsed().as_secs_f32()));
            }
            let (tag, bad, note) = match &j.done {
                Some(Ok(_)) => {
                    let mut n = if j.archive {
                        "按原样保存压缩包，没有解压".to_string()
                    } else {
                        "文件已放好，双击即用".to_string()
                    };
                    if let Some(b) = &j.backup {
                        let old = b
                            .file_name()
                            .map(|s| s.to_string_lossy().to_string())
                            .unwrap_or_default();
                        n.push_str(&format!("；同名旧文件已备份为 {old}"));
                    }
                    ("已保存".to_string(), false, n)
                }
                Some(Err(e)) => (
                    if e == crate::fetch::PAUSED {
                        "已取消".to_string()
                    } else {
                        "失败".to_string()
                    },
                    true,
                    e.clone(),
                ),
                None if j.paused => (
                    "已暂停".to_string(),
                    false,
                    "分片已保留，点「继续」接着下".to_string(),
                ),
                // v1.62：点了取消、线程还在收尾
                None if j.live.cancelled() => (
                    "取消中".to_string(),
                    false,
                    "已通知停手，分片随后清理".to_string(),
                ),
                None => ("进行中".to_string(), false, String::new()),
            };
            items.push(Item {
                kind: Kind::Variant,
                id: Some(j.id),
                title: j.name.clone(),
                tag,
                line,
                note,
                frac,
                live: j.done.is_none() && !j.paused,
                bad,
                dir: Some(j.dir.clone()),
                queued: false,
                qpos: None,
                paused: j.paused,
                cancelling: j.done.is_none() && j.live.cancelled(),
            });
        }
        for j in &self.upds {
            let sn = j.live.snap();
            let frac = if sn.total > 0 {
                (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
            } else if j.done.is_some() {
                1.0
            } else {
                0.0
            };
            let mut line = String::new();
            if sn.got > 0 {
                line.push_str(&human_bytes(sn.got));
                // v1.58：总量现在能拿到了，顺手把"已下 / 总量"补全，用户一眼能估还要多久
                if sn.total > 0 {
                    line.push_str(&format!(" / {}", human_bytes(sn.total)));
                }
            } else if sn.total > 0 && j.done.is_none() {
                line.push_str(&format!("0 B / {}", human_bytes(sn.total)));
            }
            if j.done.is_none() && !j.paused && j.speed > 1.0 {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("{}/s", human_bytes(j.speed as u64)));
            }
            if j.paused {
                // v1.59：暂停后 hint 停在停手那一刻的步骤文案（常见是"下载中"），
                // 再照原样显示会让人以为还在下，这里换成状态说明
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str("已暂停，分片已保留");
            } else if !sn.hint.is_empty() {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&sn.hint);
            }
            if j.done.is_none() && !j.paused {
                if !line.is_empty() {
                    line.push_str(" · ");
                }
                line.push_str(&format!("已用 {:.0}s", j.t0.elapsed().as_secs_f32()));
            }
            let (tag, bad, note) = match &j.done {
                Some(Ok(n)) => (
                    "已更新".to_string(),
                    false,
                    format!("{n}（新版本 {}）", j.to_version),
                ),
                Some(Err(e)) => (
                    if e == "已取消" {
                        "已取消".to_string()
                    } else {
                        "失败".to_string()
                    },
                    true,
                    e.clone(),
                ),
                None => (
                    if j.paused {
                        // v1.59：暂停中的不再显示"更新中"，否则用户看不出停没停
                        "已暂停".to_string()
                    } else if j.live.cancelled() {
                        // v1.62：取消已下，线程还在收尾
                        "取消中".to_string()
                    } else {
                        "更新中".to_string()
                    },
                    false,
                    j.to_version.clone(),
                ),
            };
            items.push(Item {
                kind: Kind::Upd,
                id: Some(j.id),
                title: j.name.clone(),
                tag,
                line,
                note,
                frac,
                live: j.done.is_none() && !j.paused,
                bad,
                // v1.89：更新任务的「打开目录」指到这个包自己的目录
                dir: self.dl_task_dir(Some(&j.pkg_id), ""),
                queued: false,
                qpos: None,
                paused: j.paused && j.done.is_none(),
                cancelling: j.done.is_none() && j.live.cancelled(),
            });
        }
        if matches!(self.apply, ApplyState::Running { .. })
            && let Some(pr) = &self.apply_prog
        {
            let sn = pr.snap();
            let frac = if sn.total > 0 {
                sn.done as f32 / sn.total as f32
            } else {
                0.0
            };
            let line = if sn.cur.is_empty() {
                format!("共 {} 个包，准备中…", sn.total)
            } else {
                format!("{}/{} · 正在处理 {}", sn.done, sn.total, sn.cur)
            };
            items.push(Item {
                kind: Kind::Apply,
                id: None,
                title: format!("更新 {} 个软件包", sn.total),
                tag: if pr.is_paused() {
                    "已暂停".to_string()
                } else {
                    "更新中".to_string()
                },
                line,
                note: if sn.fail > 0 {
                    format!("已失败 {} 个", sn.fail)
                } else {
                    String::new()
                },
                frac,
                live: true,
                bad: false,
                dir: Some(crate::paths::apps_root(&self.root)),
                queued: false,
                qpos: None,
                paused: false,
                cancelling: false,
            });
        }

        let s = theme::scale();
        let screen = ctx.content_rect();
        let w = (410.0 * s).min((screen.width() - 32.0).max(300.0));
        // 锚在顶栏下载按钮下方（按钮位置由 top_bar 每帧登记）；
        // 取不到时退回右上角，保证面板不会跑到窗口外。
        let pos = match self.dl_btn_rect {
            Some(r) => {
                let x = (r.right() - w).clamp(
                    screen.min.x + 8.0,
                    (screen.max.x - w - 8.0).max(screen.min.x + 8.0),
                );
                egui::pos2(x, r.bottom() + 8.0)
            }
            None => egui::pos2(
                (screen.max.x - w - 14.0).max(screen.min.x + 8.0),
                screen.min.y + 56.0,
            ),
        };
        let max_h = (screen.max.y - pos.y - 12.0).max(170.0);

        let mut close = false;
        // v1.45：这一帧里对某一条任务的动作（只认第一次点击，避免同帧串台）
        // 用元组而不是自定义枚举字段，是为了让它和下面的 apply 全局开关分开
        let mut job_act: Option<(u64, JobAct)> = None;
        // v1.46：底部「全部重试」收集到的任务 id
        let mut retry_all: Vec<u64> = Vec::new();
        // v1.45：「全部取消」：所有在跑 / 暂停的任务一起停
        let mut cancel_all = false;
        let mut clear_done = false;
        let mut queue_drop: Option<usize> = None;
        let mut queue_clear = false;
        let mut toggle_pause = false;
        let mut cancel_apply = false;
        // v1.59：更新批量的「全部暂停 / 全部继续」
        let mut pause_all_upd = false;
        let mut resume_all_upd = false;
        let mut open_path: Option<PathBuf> = None;
        // v1.89：点了「更改保存目录」——目录选择器是阻塞式 Win32 对话框，
        // 不能在这个闭包里开（会打断这一帧的绘制），先记下、出闭包再处理
        let mut pick_new_dir = false;

        egui::Area::new(egui::Id::unique("dl_center"))
            .order(egui::Order::Foreground)
            .fixed_pos(pos)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.line))
                    .corner_radius(egui::CornerRadius::same(14))
                    .inner_margin(egui::Margin::symmetric(12, 10))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 8],
                        blur: 22,
                        spread: 0,
                        color: Color32::from_black_alpha(if p.dark { 96 } else { 30 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(w - 24.0);
                        // ---- 标题行
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("下载")
                                    .size(theme::fs(14.0))
                                    .strong()
                                    .color(p.text),
                            );
                            let live_n = items.iter().filter(|i| i.live).count();
                            if live_n > 0 {
                                ui.label(
                                    egui::RichText::new(format!("{live_n} 项进行中"))
                                        .size(theme::fs(10.5))
                                        .color(p.muted),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if close_x(ui, p, "收起面板（任务继续跑，点右上角下载按钮再看）").clicked()
                                    {
                                        close = true;
                                    }
                                    // v1.89：文件夹图标右侧的「更改软件保存目录」文字链接
                                    // （复用设置里那套：选目录 → 体检 → 确认 → 进度窗 → 迁移）
                                    ui.add_space(2.0);
                                    if act_button(
                                        ui,
                                        p,
                                        None,
                                        "更改保存目录",
                                        ActKind::Link,
                                        "把软件保存目录换到别的盘或文件夹；已有软件会全部迁移过去（逐个文件拷贝，耗时视体积而定）",
                                    )
                                    .clicked()
                                    {
                                        pick_new_dir = true;
                                    }
                                    ui.add_space(2.0);
                                    if act_button(
                                        ui,
                                        p,
                                        Some(Icon::Folder),
                                        "",
                                        ActKind::Link,
                                        "打开软件保存目录（下载/更新的成品都落在这里）",
                                    )
                                    .clicked()
                                    {
                                        open_path = Some(crate::paths::apps_root(&self.root));
                                    }
                                },
                            );
                        });
                        ui.add_space(4.0);
                        ui.separator();

                        // ---- 任务列表
                        egui::ScrollArea::vertical()
                            .max_height((max_h - 76.0 * s).max(90.0))
                            .auto_shrink([false, true])
                            .id_salt("dl_center_scroll")
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                if items.is_empty() {
                                    ui.add_space(14.0);
                                    ui.label(
                                        egui::RichText::new("没有正在进行的下载或更新")
                                            .size(theme::fs(11.8))
                                            .color(p.text2),
                                    );
                                    ui.add_space(3.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "新建软件包时贴 GitHub 地址、或在详情页「其他版本」里点下载，任务都会出现在这里。",
                                        )
                                        .size(theme::fs(10.3))
                                        .color(p.muted),
                                    );
                                    ui.add_space(14.0);
                                }
                                for it in &items {
                                    egui::Frame::new()
                                        .fill(p.inner)
                                        .corner_radius(egui::CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(10, 8))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            // 第一行：类型圆图标 + 标题 + 右侧百分比
                                            ui.horizontal(|ui| {
                                                let (r, _) = ui.allocate_exact_size(
                                                    egui::vec2(20.0 * s, 20.0 * s),
                                                    Sense::hover(),
                                                );
                                                ui.painter().circle_filled(r.center(), 10.0 * s, p.card);
                                                let (ic, col) = match it.kind {
                                                    Kind::Import => (Icon::Download, p.accent_dark),
                                                    Kind::Variant => (Icon::Download, p.text2),
                                                    Kind::Apply => (Icon::Refresh, p.accent_dark),
                                                    Kind::Upd => (Icon::Refresh, p.accent_dark),
                                                    Kind::Queued => (Icon::Download, p.muted),
                                                };
                                                paint_glyph(ui.painter(), r.center(), 5.6 * s, ic, col);
                                                ui.add_space(2.0);
                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&it.title)
                                                            .size(theme::fs(11.8))
                                                            .strong()
                                                            .color(p.text),
                                                    );
                                                    let tagc = if it.bad {
                                                        p.warn
                                                    } else if it.live {
                                                        p.text2
                                                    } else {
                                                        p.accent_dark
                                                    };
                                                    ui.label(
                                                        egui::RichText::new(&it.tag)
                                                            .size(theme::fs(10.0))
                                                            .color(tagc),
                                                    );
                                                });
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Min),
                                                    |ui| {
                                                        // v1.58：算不出百分比时（总量未知）不显示 0%，
                                                        // 免得用户以为卡死在起点
                                                        if it.paused || (it.live && it.frac > 0.0) {
                                                            ui.label(
                                                                egui::RichText::new(format!(
                                                                    "{:.0}%",
                                                                    it.frac * 100.0
                                                                ))
                                                                .size(theme::fs(12.0))
                                                                .strong()
                                                                .color(if it.paused {
                                                                    p.muted
                                                                } else {
                                                                    p.text
                                                                }),
                                                            );
                                                        }
                                                    },
                                                );
                                            });
                                            if it.live || it.paused {
                                                ui.add_space(5.0);
                                                let col = if it.paused || it.cancelling {
                                                    p.muted
                                                } else if it.kind == Kind::Apply {
                                                    p.accent_dark
                                                } else {
                                                    p.accent
                                                };
                                                // v1.58：还算不出百分比（总量未知，或整包更新刚进第一个包）
                                                // 时画一段匀速滑过的光带，表明"在动"，而不是一条空槽像卡死
                                                if it.live && !it.cancelling && it.frac <= 0.0 {
                                                    thin_bar_indet(
                                                        ui,
                                                        p,
                                                        col,
                                                        ui.input(|i| i.time) as f32,
                                                    );
                                                    ui.ctx().request_repaint();
                                                } else {
                                                    thin_bar(ui, p, it.frac, col);
                                                }
                                            }
                                            if !it.line.is_empty() {
                                                ui.add_space(3.0);
                                                ui.label(
                                                    egui::RichText::new(&it.line)
                                                        .size(theme::fs(10.2))
                                                        .color(p.text2),
                                                );
                                            }
                                            if !it.note.is_empty() {
                                                ui.label(
                                                    egui::RichText::new(&it.note)
                                                        .size(theme::fs(10.0))
                                                        .color(if it.bad { p.warn } else { p.muted }),
                                                );
                                            }
                                            // 第二行：这一条自己的操作
                                            ui.add_space(4.0);
                                            ui.horizontal(|ui| {
                                                // v1.62：点过取消的这一栏立刻变「取消中…」，
                                                // 按钮收起——之前能连点，越点越让人以为没生效
                                                if it.cancelling {
                                                    ui.label(
                                                        egui::RichText::new("取消中…")
                                                            .size(theme::fs(10.5))
                                                            .color(p.muted),
                                                    );
                                                } else {
                                                match it.kind {
                                                    Kind::Import => {
                                                        if it.live {
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Pause),
                                                                "暂停",
                                                                ActKind::Link,
                                                                "停在当前数据块，已下的部分保留，随时可以继续",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Pause));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Close),
                                                                "取消下载",
                                                                ActKind::Link,
                                                                "取消后已下载的临时文件会被清掉",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Cancel));
                                                            }
                                                        } else if it.paused {
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Play),
                                                                "继续",
                                                                ActKind::Link,
                                                                "从已下的部分接着下（断点续传）",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Resume));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Close),
                                                                "取消并清理",
                                                                ActKind::Link,
                                                                "删掉已下的分片与续传记录",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Cancel));
                                                            }
                                                        } else {
                                                            // v1.46：失败/取消过的才给"重试"
                                                            if it.bad
                                                                && act_button(
                                                                    ui,
                                                                    p,
                                                                    Some(Icon::Refresh),
                                                                    "重试",
                                                                    ActKind::Tonal,
                                                                    "按原来的仓库与分类重新提交到下载队列",
                                                                )
                                                                .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Retry,
                                                                ));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                None,
                                                                "移除记录",
                                                                ActKind::Link,
                                                                "只从列表移除，不影响已导入的包",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Drop,
                                                                ));
                                                            }
                                                        }
                                                    }
                                                    Kind::Variant => {
                                                        if it.live {
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Pause),
                                                                "暂停",
                                                                ActKind::Link,
                                                                "停在当前数据块，已下的部分保留，随时可以继续",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Pause));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                None,
                                                                "取消下载",
                                                                ActKind::Link,
                                                                "取消后已下载的部分会被删掉",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Cancel));
                                                            }
                                                        } else if it.paused {
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Play),
                                                                "继续",
                                                                ActKind::Link,
                                                                "从已下的部分接着下（断点续传）",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Resume));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Close),
                                                                "取消并清理",
                                                                ActKind::Link,
                                                                "删掉已下的分片，旧版备份送回原位",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((it.id.unwrap_or(0), JobAct::Cancel));
                                                            }
                                                        } else {
                                                            if it.bad
                                                                && act_button(
                                                                    ui,
                                                                    p,
                                                                    Some(Icon::Refresh),
                                                                    "重试",
                                                                    ActKind::Tonal,
                                                                    "重新下载这个版本，从头开始（会先清掉残留分片）",
                                                                )
                                                                .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Retry,
                                                                ));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                None,
                                                                "移除记录",
                                                                ActKind::Link,
                                                                "只从列表移除，已保存的文件不动",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Drop,
                                                                ));
                                                            }
                                                        }
                                                    }
                                                    // v1.59：更新任务也能暂停了（分片保留，继续走 Range 续传）
                                                    Kind::Upd => {
                                                        if it.live
                                                            && act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Pause),
                                                                "暂停",
                                                                ActKind::Link,
                                                                "停在当前数据块，已下的部分保留，随时可以继续",
                                                            )
                                                            .clicked()
                                                        {
                                                            job_act = Some((
                                                                it.id.unwrap_or(0),
                                                                JobAct::Pause,
                                                            ));
                                                        }
                                                        if it.paused
                                                            && act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Play),
                                                                "继续",
                                                                ActKind::Link,
                                                                "从已下的部分接着下（断点续传）",
                                                            )
                                                            .clicked()
                                                        {
                                                            job_act = Some((
                                                                it.id.unwrap_or(0),
                                                                JobAct::Resume,
                                                            ));
                                                        }
                                                        if (it.live || it.paused)
                                                            && act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Close),
                                                                "取消更新",
                                                                ActKind::Link,
                                                                "放弃这个包的更新并清掉已下的分片；已替换的文件不回滚，清单保持旧版本",
                                                            )
                                                            .clicked()
                                                        {
                                                            job_act = Some((
                                                                it.id.unwrap_or(0),
                                                                JobAct::Cancel,
                                                            ));
                                                        }
                                                        if !it.live && !it.paused {
                                                            // v1.46：更新失败的可以再排一次
                                                            if it.bad
                                                                && act_button(
                                                                    ui,
                                                                    p,
                                                                    Some(Icon::Refresh),
                                                                    "重试",
                                                                    ActKind::Tonal,
                                                                    "重新提交这个包的更新，仍然走队列限流",
                                                                )
                                                                .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Retry,
                                                                ));
                                                            }
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                None,
                                                                "移除记录",
                                                                ActKind::Link,
                                                                "只从列表移除，不动已更新的文件",
                                                            )
                                                            .clicked()
                                                            {
                                                                job_act = Some((
                                                                    it.id.unwrap_or(0),
                                                                    JobAct::Drop,
                                                                ));
                                                            }
                                                        }
                                                    }
                                                    Kind::Apply => {
                                                        let paused = self
                                                            .apply_prog
                                                            .as_ref()
                                                            .is_some_and(|x| x.is_paused());
                                                        if act_button(
                                                            ui,
                                                            p,
                                                            Some(if paused {
                                                                Icon::Play
                                                            } else {
                                                                Icon::Pause
                                                            }),
                                                            if paused { "继续" } else { "暂停" },
                                                            ActKind::Link,
                                                            "当前包做完后停在包边界，不会留下半个文件",
                                                        )
                                                        .clicked()
                                                        {
                                                            toggle_pause = true;
                                                        }
                                                        if act_button(
                                                            ui,
                                                            p,
                                                            None,
                                                            "取消更新",
                                                            ActKind::Link,
                                                            "已完成的包保留，未开始的包跳过",
                                                        )
                                                        .clicked()
                                                        {
                                                            cancel_apply = true;
                                                        }
                                                    }
                                                    // v1.41：还没开始的任务只能出队
                                                    Kind::Queued => {
                                                        if act_button(
                                                            ui,
                                                            p,
                                                            Some(Icon::Close),
                                                            "移出队列",
                                                            ActKind::Link,
                                                            "只是不下了，什么都没下载",
                                                        )
                                                        .clicked()
                                                        {
                                                            queue_drop = it.qpos;
                                                        }
                                                    }
                                                }
                                                } // else：这一条正在取消，按钮先收起
                                                if let Some(d) = &it.dir
                                                    && act_button(
                                                        ui,
                                                        p,
                                                        Some(Icon::Folder),
                                                        "打开目录",
                                                        ActKind::Link,
                                                        &d.display().to_string(),
                                                    )
                                                    .clicked()
                                                {
                                                    open_path = Some(d.clone());
                                                }
                                            });
                                        });
                                    ui.add_space(6.0);
                                }
                            });

                        // ---- 底部全局操作
                        // v1.59：更新批量的「总进度」放在这里，一眼能看出整批还剩多少
                        if let Some((b_done, b_total, b_frac)) = self.batch_progress() {
                            ui.add_space(2.0);
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("更新总进度 {b_done}/{b_total} 包"))
                                        .size(theme::fs(10.5))
                                        .color(p.text2),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        ui.label(
                                            egui::RichText::new(format!("{:.0}%", b_frac * 100.0))
                                                .size(theme::fs(10.5))
                                                .strong()
                                                .color(p.text),
                                        );
                                        if let Some(n) = {
                                            let n = self.batch_paused_n();
                                            if n > 0 { Some(n) } else { None }
                                        } {
                                            ui.label(
                                                egui::RichText::new(format!("暂停 {n}"))
                                                    .size(theme::fs(10.0))
                                                    .color(p.muted),
                                            );
                                        }
                                    },
                                );
                            });
                            ui.add_space(3.0);
                            thin_bar(ui, p, b_frac, p.accent_dark);
                            // v1.59：这一批的暂停/继续也放在这里，跟面板里的按钮一致
                            let b_live = self.batch_live();
                            let b_paused = self.batch_paused_n();
                            if b_live || b_paused > 0 {
                                ui.add_space(3.0);
                                ui.horizontal(|ui| {
                                    if b_paused > 0
                                        && act_button(
                                            ui,
                                            p,
                                            Some(Icon::Play),
                                            &format!("继续全部更新（{b_paused}）"),
                                            ActKind::Link,
                                            "所有暂停中的更新一起接着下（断点续传）",
                                        )
                                        .clicked()
                                    {
                                        resume_all_upd = true;
                                    }
                                    if b_live
                                        && act_button(
                                            ui,
                                            p,
                                            Some(Icon::Pause),
                                            "暂停全部更新",
                                            ActKind::Link,
                                            "正在下的全部停在当前数据块，已下的部分保留",
                                        )
                                        .clicked()
                                    {
                                        pause_all_upd = true;
                                    }
                                });
                            }
                        }
                        // v1.62：已经点了取消、线程还在收尾的单独计，不再算"进行中"
                        let cancelling_n = items.iter().filter(|i| i.cancelling).count();
                        let live_n = items.iter().filter(|i| i.live && !i.cancelling).count();
                        // v1.42：暂停项既不算"进行中"也不算"已完成"，单独计
                        let paused_n = items.iter().filter(|i| i.paused).count();
                        // v1.41：排队项既不是"进行中"也不是"已完成"，单独算，别让"清除已完成"亮着
                        let done_n = items
                            .iter()
                            .filter(|i| !i.live && !i.queued && !i.paused && !i.cancelling)
                            .count();
                        let queued_n = items.iter().filter(|i| i.queued).count();
                        // v1.46：可以重试的（失败了或被打断，且已经不在跑）
                        let retry_ids: Vec<u64> = items
                            .iter()
                            .filter(|i| i.bad && !i.live && !i.paused && !i.queued)
                            .filter_map(|i| i.id)
                            .collect();
                        if live_n > 0 || done_n > 0 || queued_n > 0 || paused_n > 0 || cancelling_n > 0 {
                            ui.add_space(2.0);
                            ui.separator();
                            // v1.46：按钮从 3 个变成最多 5 个，窄窗口下用换行布局，
                            // 免得最右边的「下载目录」被前一个按钮压住
                            ui.horizontal_wrapped(|ui| {
                                // v1.62：取消已经在收尾的，明确写出来，别让人以为没点上
                                if cancelling_n > 0 {
                                    ui.label(
                                        egui::RichText::new(format!("取消中 {cancelling_n}…"))
                                            .size(theme::fs(10.2))
                                            .color(p.muted),
                                    );
                                }
                                if !retry_ids.is_empty()
                                    && act_button(
                                        ui,
                                        p,
                                        Some(Icon::Refresh),
                                        &format!("全部重试（{}）", retry_ids.len()),
                                        ActKind::Tonal,
                                        "把列表里失败/被取消的任务全部重新提交，按「同时下载数量」依次跑",
                                    )
                                    .clicked()
                                {
                                    retry_all = retry_ids.clone();
                                }
                                if live_n + paused_n > 0
                                    && act_button(
                                        ui,
                                        p,
                                        None,
                                        &format!("全部取消（{}）", live_n + paused_n),
                                        ActKind::Link,
                                        "取消所有正在进行的下载与更新（暂停中的一并清掉）",
                                    )
                                    .clicked()
                                {
                                    cancel_all = true;
                                    cancel_apply = true;
                                }
                                if done_n > 0
                                    && act_button(
                                        ui,
                                        p,
                                        None,
                                        &format!("清除已完成（{done_n}）"),
                                        ActKind::Link,
                                        "把结束态的任务从列表里清掉",
                                    )
                                    .clicked()
                                {
                                    clear_done = true;
                                }
                                if queued_n > 0
                                    && act_button(
                                        ui,
                                        p,
                                        None,
                                        &format!("清空队列（{queued_n}）"),
                                        ActKind::Link,
                                        "还没开始的任务全部撤掉，正在下的那条不受影响",
                                    )
                                    .clicked()
                                {
                                    queue_clear = true;
                                }
                            });
                        }
                    });
            });

        // v1.45：某一条任务上的动作（暂停 / 继续 / 取消 / 移除），只作用于它自己
        if let Some((id, act)) = job_act {
            self.apply_job_act(ctx, id, act);
        }
        // v1.59：下载中心里的「暂停全部更新 / 继续全部更新」
        if pause_all_upd {
            let mut n = 0usize;
            for j in &self.upds {
                if j.done.is_none() && !j.paused {
                    j.live.pause();
                    n += 1;
                }
            }
            if n > 0 {
                self.status = format!("正在暂停 {n} 个更新…");
            }
        }
        if resume_all_upd {
            let ids: Vec<u64> = self
                .upds
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            let n = ids.len();
            for id in ids {
                self.resume_upd(ctx, id);
            }
            if n > 0 {
                self.status = format!("继续 {n} 个更新（断点续传）");
            }
        }
        // v1.46：全部重试——逐条走和单条重试完全相同的路径，
        // 所以「同时下载数量」的限流照样生效，多出来的会进队列。
        if !retry_all.is_empty() {
            let n = retry_all.len();
            for id in retry_all {
                self.retry_job(ctx, id);
            }
            self.status = format!("已重新提交 {n} 个任务");
            ctx.request_repaint();
        }
        if cancel_all {
            use std::sync::atomic::Ordering::Relaxed;
            let paused_dl: Vec<u64> = self
                .dl
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            let paused_var: Vec<u64> = self
                .var
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            // v1.59：暂停中的更新线程已经退出了，置 cancel 不再有用，得整条丢掉
            let paused_upd: Vec<u64> = self
                .upds
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            for j in &self.dl {
                j.live.cancel.store(true, Relaxed);
            }
            for j in &self.var {
                j.live.cancel.store(true, Relaxed);
            }
            for j in &self.upds {
                j.live.cancel.store(true, Relaxed);
            }
            for id in paused_dl {
                self.discard_import(id);
            }
            for id in paused_var {
                self.discard_var(id);
            }
            for id in paused_upd {
                self.discard_upd(id);
            }
            self.status = "正在取消所有下载与更新…".to_string();
            // v1.62：立刻重画，让每条马上变成「取消中…」，不用等下一次鼠标事件
            ctx.request_repaint();
        }
        if cancel_apply {
            if let Some(pr) = self.apply_prog.as_ref() {
                pr.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            self.status = "正在取消更新（已完成的包保留）…".to_string();
        }
        if toggle_pause && let Some(pr) = self.apply_prog.as_ref() {
            pr.toggle_pause();
            self.status = if pr.is_paused() {
                "更新已暂停：当前包做完后停下".to_string()
            } else {
                "更新已继续".to_string()
            };
        }
        if clear_done {
            self.dl.retain(|j| j.done.is_none() || j.fake);
            self.var.retain(|j| j.done.is_none());
            self.upds.retain(|j| j.done.is_none());
            // v1.41：清完已完成的那些，队列里的下一条马上接上
            self.pump_jobs(ctx);
        }
        if let Some(i) = queue_drop
            && let Some(q) = self.gh_queue.remove(i)
        {
            self.status = format!("已把 {} 移出队列", q.repo);
            crate::log::info(format!("GitHub 导入出队：{}", q.repo));
            self.save_queue();
        }
        if queue_clear && !self.gh_queue.is_empty() {
            let n = self.gh_queue.len();
            self.gh_queue.clear();
            self.status = format!("已清空队列（{n} 个任务未开始）");
            crate::log::info(format!("GitHub 导入队列已清空：{n} 个"));
            self.save_queue();
        }
        if let Some(d) = open_path {
            let _ = crate::shell::open_dir(&d);
        }
        // v1.89：下载面板里的「更改保存目录」走和设置页完全相同的一条路
        // （选目录 → 同路径/包含关系/只读/容量预检 → 确认弹窗 → 进度窗 → 整库迁移）
        if pick_new_dir
            && let Some(p) =
                crate::picker::pick_dir("选择软件保存目录（软件会全部迁移到这里）")
        {
            self.ask_migrate(p);
        }
        if close {
            self.show_dl = false;
        }
    }
}
