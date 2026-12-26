//! v1.87：二次确认弹窗。v1.90：迁移相关的东西搬去 `migrate_ui.rs`。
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
    /// (catalog 包下标, 只清清单而不删文件)]
    Delete(usize, bool),
    /// 把软件包目录迁移到新路径（`resume` = 这是上次没跑完、现在接着做）
    Migrate { to: PathBuf, resume: bool },
}

/// 通用二次确认弹窗的载荷
pub(super) struct Confirm {
    pub title: String,
    pub body: String,
    /// 确定按钮文案
    pub ok: String,
    /// 危险动作（删除类）：确定按钮走警示色
    pub danger: bool,
    pub act: ConfirmAct,
}

impl App {
    /// 删除 / 仅移出清单前先问一句
    pub(super) fn ask_delete(&mut self, idx: usize, meta_only: bool) {
        // v1.90：迁移期间全库都在被搬动，任何删除/移出都可能踩到正在拷的文件
        if self.migrating() {
            self.status = "正在迁移软件保存目录，先别删/移出软件（迁移完成后自动解锁）".to_string();
            return;
        }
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
            Some(false) => {
                // v1.90：放弃"上次没跑完的迁移"——只清记录，不动任何目录里的文件
                if matches!(c.act, ConfirmAct::Migrate { resume: true, .. }) {
                    crate::migrate::clear(&self.root);
                    crate::log::info("迁移：用户选择放弃上次未完成的迁移（文件未改动）");
                    self.status = "已放弃上次的迁移；两边的目录都没动，目标目录里的残留可手动清理"
                        .to_string();
                }
            }
            Some(true) => match c.act {
                ConfirmAct::Delete(idx, meta_only) => self.delete_package(idx, meta_only),
                ConfirmAct::Migrate { to, resume } => self.start_migrate(ctx, to, resume),
            },
        }
    }
}
