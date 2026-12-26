//! v1.90：软件保存目录迁移的**完整链路**（从 `confirm.rs` 搬出来并加固）。
//!
//! 一次迁移分四步，任何一步断电/崩溃都不会丢软件：
//!
//! 1. **统计**（`ask_migrate` → `poll_mig_check`）：后台线程量体积与文件数，
//!    量完才弹确认窗（大库不会把界面卡住），确认窗里报"体积 / 文件数 / 预计耗时区间"。
//! 2. **拷贝**（`start_migrate`）：先落 `data/migrate.json`（`phase=copying`）再开线程逐文件拷，
//!    期间界面被 [`egui::Modal`] 锁死（点不到别的、也关不了软件），进度窗报百分比、文件数、速度与剩余时间。
//! 3. **切换**（`on_copy_done`）：**先把设置写进磁盘**、再切进程内根目录、再把状态改成 `phase=cleaning`；
//!    设置写不进去就停下、旧目录一个字节都不删。
//! 4. **清理**（`spawn_cleanup`）：后台删旧目录，删不掉只记录不阻塞。
//!
//! 启动时 [`App::resume_migration`] 读状态文件：`copying` 说明源目录还完整 → 弹窗问"继续 / 放弃"；
//! `cleaning`（或设置已经指到新目录）说明数据已在新目录 → 直接接着把旧目录删干净。

use super::confirm::{Confirm, ConfirmAct};
use super::*;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

/// 迁移后台线程发给界面的消息
pub(super) enum MigMsg {
    /// 源目录的 `(总字节, 总文件数)`
    Plan(u64, u64),
    /// 刚拷完的文件（相对路径）+ 累计字节 + 累计文件数
    File(String, u64, u64),
    /// 拷贝阶段结束
    Done(Result<(), String>),
    /// 删旧目录结束
    Cleaned(Result<(), String>),
}

/// 正在跑的迁移任务（进度窗的数据源）
pub(super) struct MigrateJob {
    pub from: PathBuf,
    pub to: PathBuf,
    pub rx: Receiver<MigMsg>,
    pub total: u64,
    pub files: u64,
    pub done: u64,
    pub files_done: u64,
    /// 当前正在拷的文件（相对路径）
    pub cur: String,
    pub err: Option<String>,
    /// 拷贝阶段已结束
    pub copy_done: bool,
    /// 正在删旧目录
    pub cleaning: bool,
    /// 整件事结束（可以关窗）
    pub all_done: bool,
    pub t0: Instant,
    /// 平滑后的拷贝速度（B/s）
    pub speed: f64,
    pub last_sample: (Instant, u64),
    pub last_log: Instant,
    pub last_state: Instant,
}

/// 迁移前的体积统计（后台线程算，避免大库卡界面）
pub(super) struct MigCheck {
    pub to: PathBuf,
    pub rx: Receiver<(u64, u64)>,
}

impl App {
    /// 是否正处在"迁移中"（统计 / 拷贝 / 清理都算）
    pub(super) fn migrating(&self) -> bool {
        self.migrate.is_some() || self.mig_check.is_some()
    }

    /// 用户挑好新目录后：先做便宜的几项体检，再后台量体积，量完才弹确认
    pub(super) fn ask_migrate(&mut self, new_dir: PathBuf) {
        if self.migrating() {
            self.status = "已经在迁移软件保存目录了，等这次跑完再改".to_string();
            return;
        }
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
        // v1.90：还有下载/更新在跑时不许迁移——它们正往 apps 根里写，
        // 迁移拷完就会把旧目录删掉，刚下好的包会跟着一起消失
        if !self.dl.is_empty()
            || !self.var.is_empty()
            || !self.upds.is_empty()
            || matches!(self.apply, ApplyState::Running { .. })
        {
            self.status =
                "还有下载/更新任务在跑，等它们结束（或先取消）再改软件保存目录".to_string();
            return;
        }
        // v1.90：体积与文件数在后台量——几千个文件同步数会让界面无响应
        let (tx, rx) = std::sync::mpsc::channel();
        let f = from.clone();
        std::thread::spawn(move || {
            let _ = tx.send(crate::paths::dir_stats(&f));
        });
        self.mig_check = Some(MigCheck {
            to: new_dir,
            rx,
        });
        self.status = "正在统计要迁移的体积与文件数…".to_string();
        crate::log::info(format!("迁移：开始统计 {} 的体积", from.display()));
    }

    /// 等后台体积统计的结果（每帧调用）
    pub(super) fn poll_mig_check(&mut self, ctx: &egui::Context) {
        let Some(chk) = self.mig_check.as_ref() else {
            return;
        };
        match chk.rx.try_recv() {
            Ok((bytes, files)) => {
                let to = chk.to.clone();
                self.mig_check = None;
                self.finish_ask_migrate(ctx, to, bytes, files);
            }
            Err(TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
            Err(TryRecvError::Disconnected) => {
                self.mig_check = None;
                self.status = "统计体积失败，迁移已取消".to_string();
                crate::log::warn("迁移：统计体积的线程意外结束，已取消");
            }
        }
    }

    /// 体积量完了：容量预检 → 组装确认文案（体积 / 文件数 / 预计耗时）→ 弹确认
    fn finish_ask_migrate(&mut self, ctx: &egui::Context, to: PathBuf, need: u64, files: u64) {
        let from = crate::paths::apps_root(&self.root);
        let need_gb = need as f64 / 1_073_741_824.0;
        if let Some(d) = crate::sysinfo::disk_of(&to)
            && d.free_gb + 0.05 < need_gb
        {
            self.status = format!(
                "目标盘 {} 剩余 {:.1} GB，装不下这 {:.1} GB 的软件，换一个目录再试",
                d.letter, d.free_gb, need_gb
            );
            crate::log::warn(format!(
                "迁移：目标盘 {} 剩余 {:.1} GB < 需要 {:.1} GB，已拦下",
                d.letter, d.free_gb, need_gb
            ));
            return;
        }
        // 目标目录非空：同名文件会被覆盖，必须提前说清
        let not_empty = std::fs::read_dir(&to)
            .map(|mut it| it.next().is_some())
            .unwrap_or(false);
        let (lo, hi) = crate::migrate::eta_range(need, files);
        let packages = self.catalog.packages.len();
        let mut body = format!(
            "这些软件将从\n{}\n迁移到\n{}\n\n\
             共 {packages} 个软件包、{files} 个文件、约 {}。\n\
             按本机带宽粗估需要 {} ~ {}（估算，实际看盘速和文件大小）。\n\n\
             迁移期间界面会锁住：点不了别的操作，也不能关软件；\n\
             拷贝完成并全部成功后才删除旧目录；中途断电或崩溃不会丢软件，\n\
             下次启动会问你要不要接着迁。",
            from.display(),
            to.display(),
            fmt_size(need),
            crate::migrate::fmt_secs(lo),
            crate::migrate::fmt_secs(hi)
        );
        if not_empty {
            body.push_str("\n\n注意：目标目录不是空的，同名文件会被直接覆盖（不备份）。");
        }
        self.status = "确认后开始迁移".to_string();
        crate::log::info(format!(
            "迁移：待确认 {} → {}，{} 个文件 / {}，预计 {} ~ {}",
            from.display(),
            to.display(),
            files,
            fmt_size(need),
            crate::migrate::fmt_secs(lo),
            crate::migrate::fmt_secs(hi)
        ));
        self.confirm = Some(Confirm {
            title: "迁移软件保存目录？".to_string(),
            body,
            ok: "开始迁移".to_string(),
            danger: false,
            act: ConfirmAct::Migrate {
                to: to.clone(),
                resume: false,
            },
        });
        // 自测钩子（`--migrate-now DIR`）：跳过点击确认，直接开跑
        if self.mig_auto {
            self.confirm = None;
            self.start_migrate(ctx, to, false);
        }
    }

    /// 真正开跑迁移：先落断点状态，再起线程逐文件拷
    pub(super) fn start_migrate(&mut self, ctx: &egui::Context, to: PathBuf, resume: bool) {
        if self.migrate.is_some() {
            self.status = "已经在迁移软件保存目录了，等这次跑完再改".to_string();
            return;
        }
        let from = crate::paths::apps_root(&self.root);
        if crate::paths::same_path(&from, &to) {
            self.status = "新目录和当前目录是同一个，无需迁移".to_string();
            return;
        }
        if !from.is_dir() {
            // 还没有任何软件：不用拷，直接改设置
            let pref = if crate::paths::same_path(&to, &self.root.join("apps")) {
                String::new()
            } else {
                to.display().to_string()
            };
            self.prefs.apps_dir = pref;
            let _ = self.prefs.save(&self.root);
            crate::paths::set_root(to.clone());
            let _ = std::fs::create_dir_all(&to);
            crate::log::info(format!(
                "迁移：还没有软件包，直接把保存目录设为 {}",
                to.display()
            ));
            self.status = format!("软件保存目录已设为 {}", to.display());
            return;
        }
        let st = crate::migrate::State::new(&from, &to);
        if let Err(e) = crate::migrate::save(&self.root, &st) {
            crate::log::warn(format!(
                "迁移：断点状态写不进去（本次照跑，只是崩溃后不能续做）：{e}"
            ));
        }
        crate::log::info(format!(
            "迁移开始{}：{} → {}（包 {} 个）",
            if resume { "（续做上次）" } else { "" },
            from.display(),
            to.display(),
            self.catalog.packages.len()
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let (f, t) = (from.clone(), to.clone());
        std::thread::spawn(move || {
            let (bytes, files) = crate::paths::dir_stats(&f);
            let _ = tx.send(MigMsg::Plan(bytes, files));
            let mut n = 0u64;
            let r = crate::paths::copy_tree(&f, &t, |rel, _sz, acc| {
                n += 1;
                let _ = tx.send(MigMsg::File(rel.to_string(), acc, n));
            });
            let _ = tx.send(MigMsg::Done(r));
        });
        let now = Instant::now();
        self.migrate = Some(MigrateJob {
            from,
            to,
            rx,
            total: 0,
            files: 0,
            done: 0,
            files_done: 0,
            cur: String::new(),
            err: None,
            copy_done: false,
            cleaning: false,
            all_done: false,
            t0: now,
            speed: 0.0,
            last_sample: (now, 0),
            last_log: now,
            last_state: now,
        });
        self.status = "正在迁移软件保存目录…".to_string();
        ctx.request_repaint();
    }

    /// 拷贝全部成功后：先落设置 → 再切根 → 状态改 cleaning → 后台删旧目录
    fn on_copy_done(&mut self, ctx: &egui::Context) {
        let Some(job) = self.migrate.as_ref() else {
            return;
        };
        let (from, to) = (job.from.clone(), job.to.clone());
        // ① 设置先写进磁盘：写不进去就到此为止，旧目录一个字节都不删
        let old = self.prefs.apps_dir.clone();
        self.prefs.apps_dir = if crate::paths::same_path(&to, &self.root.join("apps")) {
            String::new()
        } else {
            to.display().to_string()
        };
        if let Err(e) = self.prefs.save(&self.root) {
            self.prefs.apps_dir = old;
            crate::log::warn(format!(
                "迁移：文件已全部拷完，但设置写不进去（{e}）；旧目录保留未删"
            ));
            if let Some(j) = self.migrate.as_mut() {
                j.copy_done = true;
                j.all_done = true;
                j.err = Some(format!(
                    "文件已全部拷完，但设置写不进去（{e}）。\n\
                     为安全起见旧目录没有删除；新目录里是完整的一套，可稍后重试或手动改设置。"
                ));
            }
            return;
        }
        // ② 断点状态切到"清理旧目录"
        if let Some(mut st) = crate::migrate::load(&self.root) {
            st.phase = crate::migrate::Phase::Cleaning;
            st.done = st.total;
            st.files_done = st.files;
            if let Err(e) = crate::migrate::save(&self.root, &st) {
                crate::log::warn(format!("迁移：断点状态更新失败（不影响数据）：{e}"));
            }
        }
        // ③ 进程内切根
        crate::paths::set_root(to.clone());
        crate::log::info(format!(
            "迁移：{} 已全部拷到 {}，设置已切换，开始清理旧目录",
            from.display(),
            to.display()
        ));
        // ④ 后台删旧目录
        self.spawn_cleanup(ctx, from, to);
    }

    /// 后台删旧目录（删不掉只记录，不阻塞）
    fn spawn_cleanup(&mut self, ctx: &egui::Context, from: PathBuf, to: PathBuf) {
        let (tx, rx) = std::sync::mpsc::channel();
        let f = from.clone();
        std::thread::spawn(move || {
            let r = std::fs::remove_dir_all(&f)
                .map_err(|e| format!("旧目录删不掉（可能被占用）：{e}"));
            let _ = tx.send(MigMsg::Cleaned(r));
        });
        let now = Instant::now();
        self.migrate = Some(MigrateJob {
            from,
            to,
            rx,
            total: 0,
            files: 0,
            done: 0,
            files_done: 0,
            cur: String::new(),
            err: None,
            copy_done: true,
            cleaning: true,
            all_done: false,
            t0: now,
            speed: 0.0,
            last_sample: (now, 0),
            last_log: now,
            last_state: now,
        });
        self.status = "文件已拷完，正在清理旧目录…".to_string();
        ctx.request_repaint();
    }

    /// 清理阶段的收尾
    fn on_clean_done(&mut self, r: Result<(), String>) {
        let from = self
            .migrate
            .as_ref()
            .map(|j| j.from.clone())
            .unwrap_or_default();
        match r {
            Ok(()) => {
                crate::migrate::clear(&self.root);
                crate::log::info("迁移完成：旧目录已清理");
                self.status = "软件保存目录迁移完成".to_string();
                // 换过盘之后每个包的体积按新位置重算一遍（清单里存的是体积，不是路径）
                let (changed, missing) = rescan_pkg_sizes(&mut self.catalog.packages, &self.root);
                if changed > 0 {
                    let _ = self.catalog.save(&self.root);
                }
                if missing > 0 {
                    crate::log::warn(format!("迁移后有 {missing} 个包的目录没找到"));
                }
                if let Some(j) = self.migrate.as_mut() {
                    j.cleaning = false;
                    j.all_done = true;
                    j.err = None;
                }
            }
            Err(e) => {
                crate::migrate::clear(&self.root);
                crate::log::warn(format!("迁移：旧目录没清理干净：{e}"));
                if let Some(j) = self.migrate.as_mut() {
                    j.cleaning = false;
                    j.all_done = true;
                    j.err = Some(format!(
                        "{e}\n数据已在新目录里，旧目录可稍后手动删：{}",
                        from.display()
                    ));
                }
            }
        }
    }

    /// 迁移进度窗（模态：迁移期间界面上其它东西都点不到）
    pub(super) fn migrate_ui(&mut self, ctx: &egui::Context) {
        if self.migrate.is_none() {
            return;
        }
        let root = self.root.clone();
        let mut copy_ok = false;
        let mut clean_result: Option<Result<(), String>> = None;
        {
            let job = self.migrate.as_mut().unwrap();
            loop {
                match job.rx.try_recv() {
                    Ok(MigMsg::Plan(b, n)) => {
                        job.total = b;
                        job.files = n;
                        if let Some(mut st) = crate::migrate::load(&root) {
                            st.total = b;
                            st.files = n;
                            let _ = crate::migrate::save(&root, &st);
                        }
                    }
                    Ok(MigMsg::File(rel, acc, n)) => {
                        job.cur = rel;
                        job.done = acc;
                        job.files_done = n;
                    }
                    Ok(MigMsg::Done(r)) => {
                        job.copy_done = true;
                        match r {
                            Ok(()) => {
                                job.done = job.total;
                                job.files_done = job.files;
                                copy_ok = true;
                            }
                            Err(e) => {
                                job.all_done = true;
                                job.err = Some(e.clone());
                                crate::log::warn(format!("迁移失败（源目录未动）：{e}"));
                            }
                        }
                    }
                    Ok(MigMsg::Cleaned(r)) => clean_result = Some(r),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        if !job.all_done {
                            job.all_done = true;
                            if job.err.is_none() {
                                job.err = Some("迁移的后台任务意外结束了".to_string());
                            }
                        }
                        break;
                    }
                }
            }
            // 速度采样（0.4 秒一次，指数平滑）
            if !job.copy_done {
                let now = Instant::now();
                let dt = now.duration_since(job.last_sample.0).as_secs_f64();
                if dt >= 0.4 {
                    let db = job.done.saturating_sub(job.last_sample.1) as f64;
                    let inst = db / dt;
                    job.speed = if job.speed <= 0.0 {
                        inst
                    } else {
                        job.speed * 0.7 + inst * 0.3
                    };
                    job.last_sample = (now, job.done);
                }
                // 每秒记一次日志 + 刷一次断点进度
                if job.last_log.elapsed() >= Duration::from_secs(1) {
                    job.last_log = Instant::now();
                    let pct = if job.total > 0 {
                        job.done as f64 / job.total as f64 * 100.0
                    } else {
                        0.0
                    };
                    crate::log::info(format!(
                        "迁移进度 {pct:.1}%（{} / {}，{}/{} 个文件）",
                        fmt_size(job.done),
                        fmt_size(job.total),
                        job.files_done,
                        job.files
                    ));
                }
                if job.last_state.elapsed() >= Duration::from_secs(1) {
                    job.last_state = Instant::now();
                    if let Some(mut st) = crate::migrate::load(&root) {
                        st.done = job.done;
                        st.files_done = job.files_done;
                        let _ = crate::migrate::save(&root, &st);
                    }
                }
            }
        }

        // 阶段切换（放在借用之外做）
        if copy_ok {
            self.on_copy_done(ctx);
            return;
        }
        if let Some(r) = clean_result {
            self.on_clean_done(r);
        }
        if self.migrate.is_none() {
            return;
        }

        let (from, to, total, files, done, files_done, cur, err, cleaning, all_done, speed, used) = {
            let j = self.migrate.as_ref().unwrap();
            (
                j.from.clone(),
                j.to.clone(),
                j.total,
                j.files,
                j.done,
                j.files_done,
                j.cur.clone(),
                j.err.clone(),
                j.cleaning,
                j.all_done,
                j.speed,
                j.t0.elapsed().as_secs(),
            )
        };
        let frac = if total > 0 {
            (done as f32 / total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut close_now = false;
        egui::Modal::new(egui::Id::unique("migrate_modal"))
            .backdrop_color(Color32::from_black_alpha(110))
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                ui.set_width(470.0 * theme::scale());
                let title = if cleaning {
                    "正在清理旧目录"
                } else if all_done {
                    "迁移结束"
                } else {
                    "正在迁移软件保存目录"
                };
                ui.label(
                    egui::RichText::new(title)
                        .size(theme::fs(14.0))
                        .strong()
                        .color(p.text),
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(format!("{} → {}", from.display(), to.display()))
                        .size(theme::fs(10.8))
                        .color(p.muted),
                );
                ui.add_space(8.0);

                if cleaning {
                    thin_bar(ui, p, 1.0, p.accent);
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("文件已全部拷完，正在删除旧目录…")
                            .size(theme::fs(11.5))
                            .color(p.text2),
                    );
                } else if !copy_ok && !all_done {
                    thin_bar(ui, p, frac, p.accent);
                    ui.add_space(6.0);
                    let stat = if total > 0 {
                        format!(
                            "{:.0}% · {} / {} · 已拷 {}/{} 个文件 · 已用 {}",
                            frac * 100.0,
                            fmt_size(done),
                            fmt_size(total),
                            files_done,
                            files,
                            crate::migrate::fmt_secs(used)
                        )
                    } else {
                        "正在统计体积…".to_string()
                    };
                    ui.label(
                        egui::RichText::new(stat)
                            .size(theme::fs(11.5))
                            .color(p.text2),
                    );
                    if speed > 1.0 {
                        let remain = total.saturating_sub(done) as f64 / speed;
                        let eta = if remain.is_finite() && remain >= 1.0 {
                            format!("剩余约 {}", crate::migrate::fmt_secs(remain as u64))
                        } else {
                            "即将完成".to_string()
                        };
                        ui.label(
                            egui::RichText::new(format!(
                                "{}/s · {eta}",
                                fmt_size(speed as u64)
                            ))
                            .size(theme::fs(11.0))
                            .color(p.accent_dark),
                        );
                    }
                    if !cur.is_empty() {
                        ui.label(
                            egui::RichText::new(&cur)
                                .size(theme::fs(10.2))
                                .color(p.muted),
                        );
                    }
                }

                if let Some(e) = &err {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(e)
                            .size(theme::fs(11.5))
                            .color(p.warn),
                    );
                } else if all_done {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new("迁移完成，旧目录已清理")
                            .size(theme::fs(12.0))
                            .color(p.accent_dark),
                    );
                }

                ui.add_space(8.0);
                if all_done {
                    if ui
                        .add(theme::primary("关闭", p).min_size(egui::vec2(88.0, 26.0)))
                        .clicked()
                    {
                        close_now = true;
                    }
                } else {
                    ui.label(
                        egui::RichText::new(
                            "迁移期间界面已锁定：点不到别的操作，也关不掉本程序。\n\
                             中途断电或崩溃不会丢软件，下次启动会提示继续。",
                        )
                        .size(theme::fs(10.8))
                        .color(p.muted),
                    );
                }
            });

        if close_now {
            self.migrate = None;
            crate::log::info("迁移：进度窗已关闭");
        } else if self.migrate.as_ref().is_some_and(|j| !j.all_done) {
            timeout_repaint(ctx);
        }
    }

    /// 启动时检查有没有没跑完的迁移
    pub(super) fn resume_migration(&mut self, ctx: &egui::Context) {
        let Some(st) = crate::migrate::load(&self.root) else {
            return;
        };
        let from = PathBuf::from(&st.from);
        let to = PathBuf::from(&st.to);
        let apps = crate::paths::apps_root(&self.root);
        // 已经切换过（状态是 cleaning，或设置已经指到新目录）→ 只剩清理旧目录
        let switched = st.phase == crate::migrate::Phase::Cleaning
            || !crate::paths::same_path(&apps, &from);
        if switched {
            if crate::paths::same_path(&apps, &to) && from.is_dir() {
                crate::log::info(format!(
                    "迁移：上次已切换目录、旧目录还没清完，继续清理 {}",
                    from.display()
                ));
                self.status = "上次迁移已切换完成，正在清理旧目录…".to_string();
                self.spawn_cleanup(ctx, from, to);
            } else {
                crate::migrate::clear(&self.root);
                crate::log::info("迁移：启动检查到过期的迁移记录（目录对不上），已清除");
            }
            return;
        }
        // 还没切换：源目录完整，问用户要不要接着迁
        crate::log::info(format!(
            "迁移：发现未完成的迁移（{} → {}），已提示用户继续或放弃",
            from.display(),
            to.display()
        ));
        // 自测钩子（`--migrate-now`）：不弹确认，直接按"继续迁移"跑
        if self.mig_auto {
            crate::log::info("迁移：自测模式，自动继续上次未完成的迁移");
            self.start_migrate(ctx, to, true);
            return;
        }
        self.confirm = Some(Confirm {
            title: "上次的迁移没跑完".to_string(),
            body: format!(
                "上次要把软件从\n{}\n搬到\n{}\n中途中断了。\n\n\
                 旧目录还是完整的，数据没丢；新目录里可能只拷了一半。\n\
                 选「继续迁移」会重新从旧目录拷一遍（同名文件覆盖，不会重复占地方），\n\
                 选「放弃」只清掉这条记录，两边目录里的文件都不动。",
                from.display(),
                to.display()
            ),
            ok: "继续迁移".to_string(),
            danger: false,
            act: ConfirmAct::Migrate { to, resume: true },
        });
    }
}

/// 迁移还在跑时保持刷新（应用空闲会降帧，进度条就会一顿一顿的）
fn timeout_repaint(ctx: &egui::Context) {
    ctx.request_repaint_after(Duration::from_millis(100));
}
