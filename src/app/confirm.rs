//! v1.87：二次确认弹窗 + 软件保存目录迁移。
//!
//! 这个程序原来所有"破坏性动作"都是点了就干（删除、仅移出清单），删除虽然能撤销，
//! 但用户在清单里一眼看不出后果。这里补一个**通用的确认弹窗**：
//! 标题 + 说清后果的正文 + 「取消 / 确定」，危险动作的确定按钮走警示色。
//!
//! 同一套弹窗也用来给「修改软件保存目录」做二次确认——迁移要拷几个 GB，
//! 必须让用户明确知道"要花时间、期间别关软件"。

use super::*;

/// 确认弹窗里可能发起的动作
pub(super) enum ConfirmAct {
    /// (catalog 包下标, 只清清单而不删文件)
    Delete(usize, bool),
    /// 把软件包目录迁移到新路径
    Migrate(PathBuf),
}

/// 通用二次确认弹窗的载荷
pub(super) struct Confirm {
    pub title: String,
    pub body: String,
    /// 确定按钮文案
    pub ok: String,
    /// 危险动作（删除类）：确定按钮用警示色
    pub danger: bool,
    pub act: ConfirmAct,
}

/// 迁移过程里后台线程发给界面的消息
pub(super) enum MigMsg {
    /// 源目录总字节（开始拷之前先量一遍）
    Total(u64),
    /// 刚拷完的文件（相对路径）+ 累计已拷字节
    File(String, u64),
    Done(Result<(), String>),
}

/// 正在跑的迁移任务（进度窗口的数据源）
pub(super) struct MigrateJob {
    pub from: PathBuf,
    pub to: PathBuf,
    pub rx: std::sync::mpsc::Receiver<MigMsg>,
    pub total: u64,
    pub done: u64,
    /// 当前正在拷的文件（相对路径）
    pub cur: String,
    pub err: Option<String>,
    /// 已经结束（成功后窗口自动收尾，失败则停在窗口上让用户看清楚）
    pub finished: bool,
}

impl App {
    /// 删除 / 仅移出清单前先问一句
    pub(super) fn ask_delete(&mut self, idx: usize, meta_only: bool) {
        let Some(pkg) = self.catalog.packages.get(idx) else {
            return;
        };
        let dir = pkg_dir_of(&self.root, pkg);
        let name = pkg.name.clone();
        let days = self.prefs.trash_days;
        let (title, body, ok) = if meta_only {
            (
                "仅从清单移除？".to_string(),
                format!(
                    "「{name}」会从清单里消失，但磁盘上的文件原样保留（一个字节都不删）：\n{}\n\n\
                     软件不会再出现在列表里，也不会再被更新/校验；\n\
                     之后想重新纳入管理，用「新建软件包」指向这个目录即可。",
                    dir.display()
                ),
                "移出清单".to_string(),
            )
        } else {
            (
                "删除这个软件包？".to_string(),
                format!(
                    "「{name}」的文件会被移入回收站（data/.trash），清单里同时移除：\n{}\n\n\
                     删除后 10 秒内可以点状态栏的「撤销」还原；\n\
                     超过回收站保留天数（{days} 天）后会连回收站一起清掉，那就真的找不回来了。",
                    dir.display()
                ),
                "删除".to_string(),
            )
        };
        self.confirm = Some(Confirm {
            title,
            body,
            ok,
            danger: true,
            act: ConfirmAct::Delete(idx, meta_only),
        });
    }

    /// 用户挑好新目录后：先做一串体检，通过了再弹确认
    pub(super) fn ask_migrate(&mut self, new_dir: PathBuf) {
        let from = crate::paths::apps_root(&self.root);
        if crate::paths::same_path(&from, &new_dir) {
            self.status = "新目录和当前目录是同一个，无需迁移".to_string();
            return;
        }
        // 新旧目录不能互相包含（否则会自己拷自己、或删掉刚拷的东西）
        if new_dir.starts_with(&from) || from.starts_with(&new_dir) {
            self.status = format!(
                "新目录不能和当前目录互相包含：当前 {} / 新目录 {}",
                from.display(),
                new_dir.display()
            );
            return;
        }
        if self.readonly {
            self.status = "数据目录不可写，无法迁移".to_string();
            return;
        }
        // 目标盘容量预检：先量源目录大小，再看目标盘剩余
        let need = crate::paths::dir_bytes(&from);
        let need_gb = need as f64 / 1_073_741_824.0;
        if let Some(d) = crate::sysinfo::disk_of(&new_dir)
            && d.free_gb + 0.05 < need_gb
        {
            self.status = format!(
                "目标盘 {} 剩余 {:.1} GB，装不下这 {:.1} GB 的软件，换一个目录再试",
                d.letter, d.free_gb, need_gb
            );
            return;
        }
        let packages = self.catalog.packages.len();
        self.confirm = Some(Confirm {
            title: "迁移软件保存目录？".to_string(),
            body: format!(
                "这些软件将从\n{}\n迁移到\n{}\n\n\
                 共 {packages} 个软件包、约 {}。\n\
                 迁移是逐文件拷贝，几百 MB 到几 GB 可能要几十秒到几分钟；\n\
                 拷贝完成并全部成功后才删除旧目录，中途失败不会丢软件。\n\
                 迁移期间请先别关软件，也不要动这两个目录。",
                from.display(),
                new_dir.display(),
                fmt_size(need)
            ),
            ok: "开始迁移".to_string(),
            danger: false,
            act: ConfirmAct::Migrate(new_dir),
        });
    }

    /// 确认弹窗本体（每帧调用；没弹窗就什么也不做）
    pub(super) fn confirm_ui(&mut self, ctx: &egui::Context) {
        let Some(c) = self.confirm.take() else {
            return;
        };
        let mut decided: Option<bool> = None;
        egui::Window::new(egui::RichText::new(&c.title).size(theme::fs(14.0)))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(440.0)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(&c.body)
                        .size(theme::fs(12.0))
                        .color(p.text2),
                );
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(theme::secondary("取消", p).min_size(egui::vec2(84.0, 26.0)))
                        .clicked()
                    {
                        decided = Some(false);
                    }
                    let ok = if c.danger {
                        egui::Button::new(
                            egui::RichText::new(&c.ok)
                                .size(theme::fs(12.5))
                                .color(Color32::WHITE),
                        )
                        .fill(p.warn)
                    } else {
                        theme::primary(&c.ok, p)
                    };
                    if ui.add(ok.min_size(egui::vec2(96.0, 26.0))).clicked() {
                        decided = Some(true);
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            decided = Some(false);
        }
        match decided {
            None => self.confirm = Some(c),
            Some(false) => {}
            Some(true) => match c.act {
                ConfirmAct::Delete(idx, meta_only) => self.delete_package(idx, meta_only),
                ConfirmAct::Migrate(to) => self.start_migrate(to),
            },
        }
    }

    /// 真正开跑迁移：后台线程拷文件，进度写进 `migrate`
    fn start_migrate(&mut self, to: PathBuf) {
        let from = crate::paths::apps_root(&self.root);
        let pref = if crate::paths::same_path(&to, &self.root.join("apps")) {
            String::new()
        } else {
            to.display().to_string()
        };
        if !from.is_dir() {
            // 还没有任何软件：不用拷，直接改设置
            self.prefs.apps_dir = pref;
            let _ = self.prefs.save(&self.root);
            crate::paths::set_root(to.clone());
            let _ = std::fs::create_dir_all(&to);
            self.status = format!("软件保存目录已设为 {}", to.display());
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (f, t) = (from.clone(), to.clone());
        std::thread::spawn(move || {
            let total = crate::paths::dir_bytes(&f);
            tx.send(MigMsg::Total(total)).ok();
            match crate::paths::copy_tree(&f, &t, |rel, _n, acc| {
                tx.send(MigMsg::File(rel.to_string(), acc)).ok();
            }) {
                Ok(()) => match std::fs::remove_dir_all(&f) {
                    Ok(()) => tx.send(MigMsg::Done(Ok(()))).ok(),
                    Err(e) => tx
                        .send(MigMsg::Done(Err(format!(
                            "拷贝已完成、新目录可用，但旧目录删不掉（可能被占用）：{e}\n\
                             可以稍后手动删除 {}",
                            f.display()
                        ))))
                        .ok(),
                },
                Err(e) => tx.send(MigMsg::Done(Err(e))).ok(),
            };
        });
        self.migrate = Some(MigrateJob {
            from,
            to,
            rx,
            total: 0,
            done: 0,
            cur: String::new(),
            err: None,
            finished: false,
        });
        self.status = "正在迁移软件保存目录…".to_string();
    }

    /// 迁移进度窗口（迁移期间禁止关闭软件）
    pub(super) fn migrate_ui(&mut self, ctx: &egui::Context) {
        let Some(job) = self.migrate.as_mut() else {
            return;
        };
        loop {
            match job.rx.try_recv() {
                Ok(MigMsg::Total(t)) => job.total = t,
                Ok(MigMsg::File(rel, acc)) => {
                    job.cur = rel;
                    job.done = acc;
                }
                Ok(MigMsg::Done(r)) => {
                    job.finished = true;
                    match r {
                        Ok(()) => job.done = job.total,
                        Err(e) => job.err = Some(e),
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    job.finished = true;
                    break;
                }
            }
        }
        let total = job.total;
        let frac = (job.done as f32 / total.max(1) as f32).clamp(0.0, 1.0);
        let err = job.err.clone();
        let finished = job.finished;
        let (from, to) = (job.from.clone(), job.to.clone());
        let cur = job.cur.clone();
        let mut close_now = false;
        egui::Window::new(egui::RichText::new("正在迁移软件保存目录").size(theme::fs(14.0)))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(460.0)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(format!("{} → {}", from.display(), to.display()))
                        .size(theme::fs(11.0))
                        .color(p.muted),
                );
                ui.add_space(8.0);
                if finished {
                    match &err {
                        Some(e) => ui.label(
                            egui::RichText::new(format!("迁移失败：{e}"))
                                .size(theme::fs(12.0))
                                .color(p.warn),
                        ),
                        None => ui.label(
                            egui::RichText::new("迁移完成，旧目录已清理")
                                .size(theme::fs(12.0))
                                .color(p.accent_dark),
                        ),
                    };
                    ui.add_space(8.0);
                    if ui
                        .add(theme::primary("关闭", p).min_size(egui::vec2(88.0, 26.0)))
                        .clicked()
                    {
                        close_now = true;
                    }
                } else {
                    thin_bar(ui, p, frac, p.accent);
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(if total > 0 {
                            format!(
                                "{:.0}% · {} / {}",
                                frac * 100.0,
                                fmt_size(job.done),
                                fmt_size(total)
                            )
                        } else {
                            "正在统计体积…".to_string()
                        })
                        .size(theme::fs(11.0))
                        .color(p.text2),
                    );
                    if !cur.is_empty() {
                        ui.label(
                            egui::RichText::new(&cur)
                                .size(theme::fs(10.5))
                                .color(p.muted),
                        );
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("迁移期间请不要关闭软件，也不要动这两个目录")
                            .size(theme::fs(11.0))
                            .color(p.muted),
                    );
                }
            });
        if finished {
            match err {
                None => {
                    // 成功：改设置 + 切根 + 重扫体积，一次收尾
                    self.prefs.apps_dir = if crate::paths::same_path(&to, &self.root.join("apps")) {
                        String::new()
                    } else {
                        to.display().to_string()
                    };
                    let _ = self.prefs.save(&self.root);
                    crate::paths::set_root(to.clone());
                    let (changed, missing) = rescan_pkg_sizes(&mut self.catalog.packages, &self.root);
                    if changed > 0 {
                        let _ = self.catalog.save(&self.root);
                        self.status = format!(
                            "软件保存目录已迁移到 {}（已同步 {changed} 个包的体积）",
                            to.display()
                        );
                    }
                    if missing > 0 {
                        crate::log::warn(format!("迁移后有 {missing} 个包的目录没找到"));
                    }
                    self.migrate = None;
                }
                Some(_) => {
                    if close_now {
                        self.migrate = None;
                    }
                }
            }
        }
    }
}
