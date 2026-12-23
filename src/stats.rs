//! v1.84：帧率与重绘来源统计（`--stats`）。
//!
//! 只做诊断，不参与业务逻辑；没开 `--stats` 时既不安 observer 也不进 `tick()`，
//! 运行期没有额外开销。
//!
//! 为什么要它：审计时实测「只开主界面、什么都没干」仍占单核 12%，打开详情
//! 抽屉 25%，空库 7.8%——说明界面始终在重绘，但 `request_repaint*` 分散在
//! 58 处且都带条件，光读代码定位不到。这里把「每秒帧数 / 平均帧耗时 / 重绘
//! 请求按 delay 分档」打出来，再看是哪一档在持续请求。
//!
//! 想追到具体调用方时设环境变量 `UDISK_STATS_TRACE=1`（配合 `cargo run` 的
//! debug 构建才有符号），每秒会打一次 delay=0 请求的 backtrace。

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use eframe::egui;

pub struct Stats {
    frames: u64,
    since: Instant,
    /// delay = 0 的请求（"立刻再画一帧"，连续出现就是死循环式重绘）
    req_now: Arc<AtomicU64>,
    /// delay < 100 ms 的请求（动画/进度条之类）
    req_fast: Arc<AtomicU64>,
    /// delay >= 100 ms 的请求（定时器）
    req_later: Arc<AtomicU64>,
}

impl Stats {
    /// 装上 observer，返回每帧要 `tick()` 一次的统计器。
    pub fn install(ctx: &egui::Context) -> Self {
        let req_now = Arc::new(AtomicU64::new(0));
        let req_fast = Arc::new(AtomicU64::new(0));
        let req_later = Arc::new(AtomicU64::new(0));
        let trace = std::env::var("UDISK_STATS_TRACE").is_ok();
        let traced = Arc::new(AtomicBool::new(false));

        {
            let (now, fast, later) = (req_now.clone(), req_fast.clone(), req_later.clone());
            let traced = traced.clone();
            // 启动阶段本身会请求重绘（首帧排版/窗口初始化），抓到的没用；等 3 秒再抓
            let warm = Instant::now();
            ctx.set_repaint_observer(move |info: egui::RequestRepaintInfo| {
                if info.delay.is_zero() {
                    now.fetch_add(1, Ordering::Relaxed);
                    // 只抓一次，够定位就行；backtrace 很贵，别每次请求都抓
                    if trace
                        && warm.elapsed() > Duration::from_secs(3)
                        && !traced.swap(true, Ordering::Relaxed)
                    {
                        let bt = std::backtrace::Backtrace::force_capture();
                        println!("[stats] delay=0 的一次重绘请求来自：\n{bt}");
                    }
                } else if info.delay < Duration::from_millis(100) {
                    fast.fetch_add(1, Ordering::Relaxed);
                } else {
                    later.fetch_add(1, Ordering::Relaxed);
                    if trace
                        && warm.elapsed() > Duration::from_secs(3)
                        && !traced.swap(true, Ordering::Relaxed)
                    {
                        let bt = std::backtrace::Backtrace::force_capture();
                        println!("[stats] delay={:?} 的一次重绘请求来自：\n{bt}", info.delay);
                    }
                }
            });
        }

        println!("[stats] 已开启帧率统计（每秒一行；UDISK_STATS_TRACE=1 可追 delay=0 的调用方）");
        Stats {
            frames: 0,
            since: Instant::now(),
            req_now,
            req_fast,
            req_later,
        }
    }

    /// 每帧调一次；满 1 秒就打印并清零。
    pub fn tick(&mut self) {
        self.frames += 1;
        let dt = self.since.elapsed();
        if dt < Duration::from_secs(1) {
            return;
        }
        let fps = self.frames as f64 / dt.as_secs_f64();
        let per_frame = dt.as_secs_f64() * 1000.0 / self.frames as f64;
        let now = self.req_now.swap(0, Ordering::Relaxed);
        let fast = self.req_fast.swap(0, Ordering::Relaxed);
        let later = self.req_later.swap(0, Ordering::Relaxed);
        let line = format!(
            "[stats] {:.1} 帧/秒 · 平均 {:.1} ms/帧 · 重绘请求 delay=0 {} / <100ms {} / >=100ms {}",
            fps, per_frame, now, fast, later
        );
        println!("{line}");
        crate::log::info(&line);
        self.frames = 0;
        self.since = Instant::now();
    }
}
