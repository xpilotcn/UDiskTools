//! UDiskTools · U 盘便携软件集合管理器
//! M3：远程源拉取 + 更新比对（T1/T2）。
//!
//! 发布版链成 **GUI 子系统**：双击只出主界面，不再带一个控制台窗口（关了那个窗口
//! 会把整个进程一起杀掉）。`--check-update` 这类命令行模式由启动时的
//! `console::prepare` 把 stdout/stderr 接回父终端，父进程没有终端时再新开一个。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod clip;
mod compare;
mod cred;
mod direct;
mod fetch;
mod ghchan;
mod ghimport;
mod hash;
mod icon;
mod install;
mod log;
mod md;
mod migrate;
mod model;
mod net;
mod netpkg;
mod paths;
mod payload;
mod picker;
mod picks;
mod pinyin;
mod queue;
mod resume;
mod selfup;
mod settings;
mod shell;
mod single;
mod source;
mod stats;
mod sysinfo;
mod theme;
mod tray;
mod unpack;
mod updater;
mod variants;

use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

/// v1.87：构建当天日期（`build.rs` 注入）。顶栏显示 `v1.87.0 · 2026-12-25`，
/// 每个版本都是当天构建当天发，所以它就是发布（Release）日期。
pub const BUILD_DATE: &str = env!("UDT_BUILD_DATE");

/// 当前版本号（`Cargo.toml`），顶栏与「关于」共用同一处来源。
pub const BUILD_DATE_VER: &str = env!("CARGO_PKG_VERSION");

/// 控制台接驳：GUI 子系统下标准句柄默认无效，命令行模式的输出会石沉大海。
/// 这里的策略是——有控制台就附着（从 pwsh/cmd 里跑 `--check-update` 能直接看到结果），
/// 没有就按需新开一个；纯双击（无参数）什么都不做，保持零窗口。
#[cfg(windows)]
mod console {
    use core::ffi::c_void;

    #[link(name = "kernel32")]
    // SAFETY: kernel32 官方导出（控制台接驳），签名照 windows.h。
    unsafe extern "system" {
        fn AttachConsole(dw_process_id: u32) -> i32;
        fn AllocConsole() -> i32;
        fn GetConsoleWindow() -> *mut c_void;
        fn SetStdHandle(n_std_handle: u32, h_handle: *mut c_void) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *const c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut c_void,
        ) -> *mut c_void;
    }

    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    const STD_INPUT_HANDLE: u32 = 0xFFFF_FFF6; // (DWORD)-10
    const STD_OUTPUT_HANDLE: u32 = 0xFFFF_FFF5; // (DWORD)-11
    const STD_ERROR_HANDLE: u32 = 0xFFFF_FFF4; // (DWORD)-12
    const GENERIC_READ: u32 = 0x8000_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;

    /// 打开控制台设备（`CONOUT$` / `CONIN$`），失败返回 `None`。
    fn open(device: &str, access: u32) -> Option<*mut c_void> {
        let mut wide: Vec<u16> = device.encode_utf16().collect();
        wide.push(0);
        // SAFETY: `wide` 已补 NUL；`CreateFileW` 的参数都是本函数本地构造、调用期间存活。
        let h = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                core::ptr::null(),
                OPEN_EXISTING,
                0,
                core::ptr::null_mut(),
            )
        };
        // CreateFileW 失败返回 INVALID_HANDLE_VALUE（-1）
        (!h.is_null() && h != usize::MAX as *mut c_void).then_some(h)
    }

    /// 把进程的标准句柄指向刚接上的控制台。必须在**第一次 println/eprintln 之前**调用，
    /// 因为 Rust 的 stdout 在首次使用时才缓存句柄。
    fn bind_standard_handles() {
        if let Some(h) = open("CONOUT$", GENERIC_WRITE) {
            // SAFETY: `h` 是 `open("CONOUT$")` 刚打开的有效句柄，交给标准输出后不再单独关闭。
            unsafe { SetStdHandle(STD_OUTPUT_HANDLE, h) };
        }
        if let Some(h) = open("CONOUT$", GENERIC_WRITE) {
            // SAFETY: 同上：`open("CONOUT$")` 的有效句柄交给标准错误。
            unsafe { SetStdHandle(STD_ERROR_HANDLE, h) };
        }
        if let Some(h) = open("CONIN$", GENERIC_READ | GENERIC_WRITE) {
            // SAFETY: 同上：`open("CONIN$")` 的有效句柄交给标准输入。
            unsafe { SetStdHandle(STD_INPUT_HANDLE, h) };
        }
    }

    /// `want_output`：本次运行是否需要往控制台写东西（带参数的命令行模式）。
    /// 返回 `true` 表示当前有可用的控制台。
    pub fn prepare(want_output: bool) -> bool {
        // SAFETY: 只在 CLI 模式调用；`AttachConsole`/`AllocConsole` 失败都会回退，不会去碰无效句柄。
        unsafe {
            if !GetConsoleWindow().is_null() {
                return true; // 已有控制台（debug 构建或父进程给了一个）
            }
            if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
                bind_standard_handles();
                return true; // 从 pwsh / cmd 里运行：沿用父终端
            }
            if want_output && AllocConsole() != 0 {
                bind_standard_handles();
                return true; // 双击带参数：给一个独立终端，至少能看到报错
            }
        }
        false
    }
}

fn main() -> eframe::Result {
    let t0 = Instant::now();

    let args: Vec<String> = std::env::args().skip(1).collect();

    // 带参数才接控制台；纯双击保持零窗口
    #[cfg(windows)]
    let _console = console::prepare(!args.is_empty());

    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("UDiskTools {}  M3", env!("CARGO_PKG_VERSION"));
        println!("用法：udisktools [选项]");
        println!("  --bench N         生成 N 个压测条目测启动与内存基线（不落盘）");
        println!("  --root DIR        指定数据根目录（默认 = exe 所在目录）");
        println!(
            "  --stats           每秒打印帧率 / 平均帧耗时 / 重绘请求分档（查空闲占用用；UDISK_STATS_TRACE=1 追调用方）"
        );
        println!("  --no-cjk-font      不加载系统中文字体（基线诊断用）");
        println!(
            "  --cjk-font F       界面字体：yahei（默认）| deng | hei；雅黑更好看但常驻内存多约 4 MB"
        );
        println!("  --shot FILE       截图写入 BMP 并退出（文档留档 / DPI 校验用）");
        println!(
            "  --import PATH     把 exe / 文件夹 / zip / 7z 登记进清单（等价于拖入窗口；文件夹按整包复制）"
        );
        println!("  --delete ID       删除一个包（移入 data/.trash/，等长于界面右键删除）");
        println!("  --remove-only     配合 --delete：只清清单，文件原地保留");
        println!(
            "  --compare DIR     与另一块 U 盘的清单对比（DIR = 根目录或它的 data/catalog.json），只读"
        );
        println!("                    配合 --json 输出结构化结果；退出码 0=一致 1=有差异 2=读失败");
        println!("  --view NAME       large | small | detail（本次运行覆盖偏好，不写盘）");
        println!("  --page NAME       home = 启动就在硬件信息页；wall = 全部软件（默认，不写盘）");
        println!("  --icon-size N     大图标视图档位 64 | 48 | 32");
        println!("  --dpi F           强制缩放系数（如 1.25 / 1.5 / 2.0），用于高 DPI 布局校验");
        println!("  --source URL      覆盖远程源地址（默认 GitHub 私有库 appsource.json）");
        println!("  --set-token T     用 DPAPI 加密保存 GitHub PAT 到 data/credentials.bin 后退出");
        println!("  --clear-token     删除已保存的凭据后退出");
        println!("  --check-update    不开窗口：拉源 + 比对，结果打到 stdout 后退出");
        println!(
            "  --check-lib       不开窗口：对本地每个包查一次上游最新版（只读），排查 GitHub 限流用"
        );
        println!(
            "  --self-check      不开窗口：查本程序在 GitHub 上的最新版本，结果打到 stdout 后退出"
        );
        println!("  --apply-update    不开窗口：按比对结果下载并替换（只覆盖 github/bundle 程序）");
        println!(
            "  --only ID         --apply-update 时只处理这一个包（可跳过版本差判断配合 --force）"
        );
        println!("  --force           --apply-update 时忽略版本差，强制重装当前最新版");
        println!("  --update-mode M   auto | manual：写入更新方式到 settings.json 后退出");
        println!("  --max-mb N        --apply-update 时单包下载体积上限（MB，默认 512）");
        println!("  --json            --check-update 时输出完整 JSON");
        println!(
            "  --export          不开窗口：把清单导出成 appsource.json 同构文件（写程序目录）"
        );
        println!(
            "  --fetch-doc ID    探测完整说明能否拉到（ID 也可写成 owner/repo）：打印挑中的 README 文件名与开头几行"
        );
        println!(
            "  --gh-fetch URL    只下载解压不登记：验证 GitHub 一键导入会挑到哪个资产（产物留在 data\\staging\\）"
        );
        println!(
            "  --gh-add URL      一键导入并登记：[--gh-cat ID] 指定分类，默认落 cat_other（与界面同一份落盘逻辑）"
        );
        println!(
            "  --net-add URL     从第三方固定地址拉整包并登记：[--net-cat ID] 指定分类；登记时写入多因子基线，此后只探测不下载"
        );
        println!(
            "  --net-probe URL   只探测第三方直链的多因子判据（版本号/304/首尾采样/大小），不下载、不写文件"
        );
        println!(
            "  --probe-mirrors URL  对一个 GitHub 资产 URL 并行测速全部镜像候选（只读几十 KB），打印此刻排名"
        );
        println!(
            "  --import-list FILE  从本地 json 导入软件包清单（只补缺、不动已有条目；换新电脑的离线路径）"
        );
        println!(
            "  --pull-list       从默认源（GitHub 上的 appsource.json）拉清单并只登记，不下载文件"
        );
        println!("  --probe-source U  只验证 U 能不能当软件源（不写配置、不写缓存）");
        println!(
            "  --gh-assets URL   只列上游 release 的全部资产，按平台/形态归类并标出「← 默认」"
        );
        println!(
            "  --gh-variant URL --asset NAME --pkg ID [--gh-cat X]  下载指定版本原样保存（--pkg 不给则用仓库名）"
        );
        println!("  --fake-dl N       假装一键导入进行到 N%（截图/自测用，不联网）");
        println!("  --fake-done       配合 --fake-dl：摆成\"已完成并登记\"，目检完成态卡片");
        println!("  --fake-ms N       假队列 N 毫秒后自动收尾，验收\"下完自动收起下载中心\"");
        println!("  --show-dl          启动即打开下载中心（截图/自测用）");
        println!("  --show-update     启动即打开更新面板并拉取（文档截图用）");
        println!("  --show-settings   启动即打开设置面板（文档截图用）");
        println!("  --show-editor [ID]  启动即打开包编辑器：不带 ID = 新建，带 ID = 编辑该包");
        println!("  --show-pick URL     启动即打开「下载清单」（会真查一次 GitHub，截图/自测用）");
        println!(
            "  --net-demo URL      启动即跑一次网络孤版拉取并打开下载中心（会真联网下整包，截图/自测用）"
        );
        println!("  --show-detail ID    启动即打开该包的右侧详情抽屉（FR-05.21）");
        println!(
            "  --show-doc ID       同上，并立刻展开完整说明（截图 / 自测用；正常是手动点按钮）"
        );
        println!("  --doc-hidden ID     同上，但把完整说明置为「已收起」（截图核验收起态用）");
        println!(
            "  --set-scroll N     打开设置面板后初始滚动 N 像素（截图用，比如把「界面」区滚进视野）"
        );
        println!("  --show-view V       fav | recent：启动即切到收藏 / 最近使用（截图/自测用）");
        println!("  --fake-apply N      假装更新进行中（N 个包，截图/自测用，不写盘）");
        println!("  --fake-upd N        假装检查出 N 个包可更新（截图/自测用，不联网）");
        println!("  --fake-updjob N     假装一条软件库更新任务下到 N%（截图/自测用，不联网）");
        println!(
            "  --fake-updbatch     假装一批 3 条更新任务（1 在跑 / 1 暂停 / 1 总量未知，截图用）"
        );
        println!("  同一数据目录只允许一个会写盘的实例（重复启动退出码 4，并把已有窗口切到前台）");
        println!("  --shot-frame N    --shot 在第 N 帧截图（默认 6，需要等网络时可调大）");
        return Ok(());
    }

    let mut bench = 0usize;
    let mut no_cjk = false;
    let mut stats_on = false;
    let mut cjk_font: Option<String> = None;
    let mut root_override = None::<PathBuf>;
    let mut migrate_now = None::<PathBuf>;
    let mut migrate_ask = None::<PathBuf>;
    let mut shot = None::<PathBuf>;
    let mut view = None;
    let mut hw_start = false;
    let mut icon_size = None;
    let mut dpi = None::<f32>;
    let mut source_url = None::<String>;
    let mut set_token = None::<String>;
    let mut clear_token = false;
    let mut check_update = false;
    let mut self_check = false;
    let mut json_out = false;
    // FR-09.1：导出清单（与界面里「导出清单 JSON」同一条路）
    let mut export = false;
    // v1.35：`--fetch-doc <包 id 或 owner/repo>`，探测完整说明能否拉到（只读、不写缓存）
    let mut fetch_doc: Option<String> = None;
    let mut show_update = false;
    let mut show_settings = false;
    // v1.32：启动即打开对比面板（截图 / 自测）
    let mut show_compare: Option<String> = None;
    let mut apply_update = false;
    let mut only_pkg: Option<String> = None;
    let mut force = false;
    let mut max_mb = 0u32;
    let mut update_mode: Option<settings::UpdateMode> = None;
    let mut shot_frame = 6u32;
    let mut imports: Vec<PathBuf> = Vec::new();
    // FR-14.5 命令行入口：批量脚本化删除（与 GUI 右键删除同一套语义）
    let mut delete_id: Option<String> = None;
    let mut remove_only = false;
    let mut show_editor: Option<String> = None;
    // v1.55：启动即打开「下载清单」弹窗（截图 / 自测）
    let mut show_pick: Option<String> = None;
    // v1.60：启动即跑一次网络孤版拉取（截图 / 自测，会真联网）
    let mut net_demo: Option<String> = None;
    let mut fake_apply = 0usize;
    let mut fake_upd = 0usize;
    let mut show_lib = false;
    // v1.67：只跑一次"软件库版本检查"并打印每包结果（只读、真联网，排查限流用）
    let mut check_lib = false;
    // v1.68：真更新一个包（真下载、真替换、真写清单），排查"下载成功但版本没变"
    let mut upd_pkg: Option<String> = None;
    let mut fake_queue = 0usize;
    let mut fake_fail = 0usize;
    let mut fake_lib = 0usize;
    let mut show_detail: Option<String> = None;
    // v1.36：`--show-doc` 配合 `--show-detail`，启动即展开完整说明（截图核验用）
    let mut show_doc = false;
    // v1.47：`--doc-hidden` 打开详情后把说明置为已收起（截图核验"只收起说明区"）
    let mut doc_hidden = false;
    let mut set_scroll: Option<f32> = None;
    let mut show_view: Option<String> = None;
    // v1.25：只跑「下载 + 解压」，不登记（自动化验证 / 排查一键导入用）
    let mut gh_fetch: Option<String> = None;
    // v1.25：拉取 + 落盘 + 登记（批量补包 / 回归验证）
    let mut gh_add: Option<String> = None;
    let mut gh_cat = "cat_other".to_string();
    // v1.60：第三方固定地址整包导入（网络孤版）+ 落哪个分类
    let mut net_add: Option<String> = None;
    let mut net_probe: Option<String> = None;
    // v1.63：对某个 GitHub 资产 URL 并行测速全部镜像候选，打印排名
    let mut probe_mirrors: Option<String> = None;
    let mut net_cat = "cat_other".to_string();
    // v1.52 迁移：从本地 json 导入软件包清单（离线搬运整库）
    let mut import_list: Option<String> = None;
    // v1.52 迁移：从云端（默认源）拉清单并只登记
    let mut pull_list = false;
    // v1.54：`--probe-source URL` 只校验软件源格式
    let mut probe_source: Option<String> = None;
    // v1.30：只列 release 的全部资产（平台 / 形态 / 默认项），不下载
    let mut gh_assets: Option<String> = None;
    // v1.30：下载指定资产品种到 apps/<cat>/<pkg>[_平台]/
    let mut gh_variant: Option<String> = None;
    // v1.32 FR-09.4：与另一块 U 盘对比
    let mut cmp_dir: Option<String> = None;
    let mut gh_asset = String::new();
    let mut gh_pkg = String::new();
    // v1.25：假导入进度（截图 / 自测用，不联网不写盘）
    let mut fake_dl = 0u8;
    let mut fake_done = false;
    let mut fake_ms = 0u64;
    // v1.58：假装一条软件库更新任务下到 N%（目检下载中心进度条）
    let mut fake_updjob = 0u8;
    let mut fake_updbatch = false;
    let mut show_dl = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--bench" => {
                bench = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0);
                i += 2;
            }
            "--root" => {
                root_override = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            // v1.90 自测钩子：--migrate-now DIR 免确认直接迁移（模拟崩溃 / 续做用）
            "--migrate-now" => {
                migrate_now = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            // v1.90 自测钩子：--migrate-ask DIR 停在确认弹窗前（截图核验文案 / 耗时用）
            "--migrate-ask" => {
                migrate_ask = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--shot" => {
                shot = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--delete" => {
                delete_id = args.get(i + 1).cloned();
                i += 2;
            }
            "--gh-fetch" => {
                gh_fetch = args.get(i + 1).cloned();
                i += 2;
            }
            "--gh-add" => {
                gh_add = args.get(i + 1).cloned();
                i += 2;
            }
            "--net-add" => {
                net_add = args.get(i + 1).cloned();
                i += 2;
            }
            // v1.61：只探测第三方直链的多因子判据（不下载、不写文件），自测判更新逻辑用
            "--net-probe" => {
                net_probe = args.get(i + 1).cloned();
                i += 2;
            }
            // v1.63：并行测速全部镜像候选，打印此刻的排名
            "--probe-mirrors" => {
                probe_mirrors = args.get(i + 1).cloned();
                i += 2;
            }
            "--net-cat" => {
                net_cat = args
                    .get(i + 1)
                    .cloned()
                    .unwrap_or_else(|| "cat_other".to_string());
                i += 2;
            }
            "--import-list" => {
                import_list = args.get(i + 1).cloned();
                i += 2;
            }
            "--pull-list" => {
                pull_list = true;
                i += 1;
            }
            // v1.54：只验证一个软件源地址，不写任何文件（设置里「验证并保存」同一条代码路径）
            "--probe-source" => {
                probe_source = args.get(i + 1).cloned();
                i += 2;
            }
            "--gh-assets" => {
                gh_assets = args.get(i + 1).cloned();
                i += 2;
            }
            "--gh-variant" => {
                gh_variant = args.get(i + 1).cloned();
                i += 2;
            }
            "--compare" => {
                cmp_dir = args.get(i + 1).cloned();
                i += 2;
            }
            "--asset" => {
                if let Some(v) = args.get(i + 1) {
                    gh_asset = v.clone();
                }
                i += 2;
            }
            "--pkg" => {
                if let Some(v) = args.get(i + 1) {
                    gh_pkg = v.clone();
                }
                i += 2;
            }
            "--gh-cat" => {
                if let Some(v) = args.get(i + 1) {
                    gh_cat = v.clone();
                }
                i += 2;
            }
            "--fake-dl" => {
                fake_dl = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(60);
                i += 2;
            }
            "--show-dl" => {
                show_dl = true;
                i += 1;
            }
            // v1.84：每秒打一行帧率/帧耗时/重绘请求分档，用来查空闲占用
            "--stats" => {
                stats_on = true;
                i += 1;
            }
            // v1.69：把 `--fake-dl` 那条假导入直接摆成"已完成并登记"，用来目检
            // 完成态卡片（以前只有进行中能截，完成态文案没法看）
            "--fake-done" => {
                fake_done = true;
                i += 1;
            }
            // v1.69：假队列在 N 毫秒后自动收尾，用来验收"下完自动收起下载中心"
            "--fake-ms" => {
                fake_ms = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(3000);
                i += 2;
            }
            "--remove-only" => {
                remove_only = true;
                i += 1;
            }
            "--import" => {
                if let Some(p) = args.get(i + 1) {
                    imports.push(PathBuf::from(p));
                }
                i += 2;
            }
            "--view" => {
                view = args.get(i + 1).and_then(|v| settings::View::from_arg(v));
                i += 2;
            }
            // v1.50：没有「首页 / 软件库」两页了；`--page home` 仍保留，
            // 含义变成"启动就停在侧栏的硬件信息页"（截图脚本还在用）。
            "--page" => {
                let v = args.get(i + 1).map(|s| s.to_ascii_lowercase());
                hw_start = matches!(v.as_deref(), Some("home") | Some("首页"));
                i += 2;
            }
            "--icon-size" => {
                icon_size = args.get(i + 1).and_then(|v| v.parse::<u32>().ok());
                i += 2;
            }
            "--dpi" => {
                dpi = args.get(i + 1).and_then(|v| v.parse::<f32>().ok());
                i += 2;
            }
            "--source" => {
                source_url = args.get(i + 1).cloned();
                i += 2;
            }
            "--set-token" => {
                set_token = args.get(i + 1).cloned();
                i += 2;
            }
            "--clear-token" => {
                clear_token = true;
                i += 1;
            }
            "--check-update" => {
                check_update = true;
                i += 1;
            }
            // v1.56：只查程序自己的新版本（只读，不动 exe、不下载）
            "--self-check" => {
                self_check = true;
                i += 1;
            }
            "--json" => {
                json_out = true;
                i += 1;
            }
            "--export" => {
                export = true;
                i += 1;
            }
            // v1.35：探测一个包的"完整说明"能不能拉到（不写缓存、不动清单）
            "--fetch-doc" => {
                fetch_doc = args.get(i + 1).cloned();
                i += 2;
            }
            "--apply-update" => {
                apply_update = true;
                i += 1;
            }
            "--only" => {
                only_pkg = args.get(i + 1).cloned();
                i += 2;
            }
            "--force" => {
                force = true;
                i += 1;
            }
            "--max-mb" => {
                max_mb = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(0);
                i += 2;
            }
            "--update-mode" => {
                update_mode = args
                    .get(i + 1)
                    .and_then(|v| settings::UpdateMode::from_arg(v));
                i += 2;
            }
            "--show-lib" => {
                show_lib = true;
                i += 1;
            }
            "--check-lib" => {
                check_lib = true;
                i += 1;
            }
            "--upd-pkg" => {
                upd_pkg = args.get(i + 1).cloned();
                i += 2;
            }
            "--fake-queue" => {
                fake_queue = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1);
                i += 2;
            }
            "--fake-fail" => {
                fake_fail = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1);
                i += 2;
            }
            "--fake-lib" => {
                fake_lib = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1);
                i += 2;
            }
            "--show-update" => {
                show_update = true;
                i += 1;
            }
            "--show-settings" => {
                show_settings = true;
                i += 1;
            }
            "--show-compare" => {
                show_compare = args.get(i + 1).cloned();
                i += 2;
            }
            // 仅用于截图/自测：假装批量更新进行到第 N 包（不碰磁盘）
            "--fake-apply" => {
                fake_apply = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(7);
                i += 2;
            }
            // 仅用于截图/自测：假装检查完有 N 个包可更新（不联网）
            "--fake-upd" => {
                fake_upd = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(1);
                i += 2;
            }
            // 仅用于截图/自测：假装一条"软件库更新"任务下到 N%（不联网、不写盘）
            "--fake-updjob" => {
                fake_updjob = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(42);
                i += 2;
            }
            // 仅用于截图/自测：假装一批更新任务，用来看批量总进度条与逐项暂停按钮
            "--fake-updbatch" => {
                fake_updbatch = true;
                i += 1;
            }

            "--show-detail" => {
                // 值必填：包 id
                if let Some(v) = args.get(i + 1) {
                    show_detail = Some(v.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // v1.36：截图 / 自测用——打开详情的同时把完整说明展开
            "--show-doc" => {
                if let Some(v) = args.get(i + 1) {
                    show_detail = Some(v.clone());
                    show_doc = true;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // v1.47：截图 / 自测用——打开详情，但说明呈"已收起"态
            "--doc-hidden" => {
                if let Some(v) = args.get(i + 1) {
                    show_detail = Some(v.clone());
                    show_doc = true;
                    doc_hidden = true;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // v1.47b：截图用——设置面板初始滚动位置
            "--set-scroll" => {
                if let Some(v) = args.get(i + 1) {
                    if let Ok(n) = v.parse::<f32>() {
                        set_scroll = Some(n);
                    }
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // 仅用于截图/自测：启动即切到 收藏 / 最近使用 视图
            "--show-view" => {
                if let Some(v) = args.get(i + 1) {
                    show_view = Some(v.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--show-editor" => {
                // 值可选：下一项不是 -- 开头就当包 id
                let val = args
                    .get(i + 1)
                    .filter(|v| !v.starts_with("--"))
                    .cloned()
                    .unwrap_or_default();
                let step = if val.is_empty() { 1 } else { 2 };
                show_editor = Some(val);
                i += step;
            }
            // v1.55：启动即打开「下载清单」弹窗（截图 / 自测用，会真查一次 GitHub）
            "--show-pick" => {
                if let Some(v) = args.get(i + 1) {
                    show_pick = Some(v.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            // v1.60：启动即跑一次网络孤版拉取（截图 / 自测用，会真联网下整包）
            "--net-demo" => {
                if let Some(v) = args.get(i + 1) {
                    net_demo = Some(v.clone());
                    i += 2;
                } else {
                    i += 1;
                }
            }
            "--shot-frame" => {
                shot_frame = args.get(i + 1).and_then(|v| v.parse().ok()).unwrap_or(6);
                i += 2;
            }
            "--no-cjk-font" => {
                no_cjk = true;
                i += 1;
            }
            "--cjk-font" => {
                cjk_font = args.get(i + 1).cloned();
                i += 2;
            }
            _ => i += 1,
        }
    }

    let root = root_override.unwrap_or_else(model::program_root);

    // ---- 单实例：同一套数据目录只允许一个会写盘的进程（见 src/single.rs）
    // 只读用途（--shot 截图 / --bench 压测 / --check-update 只比对 / 凭据与帮助）不拦，
    // 否则自动化与"边看边查"都会被一句"已经在跑"挡死。
    let writes_disk = !imports.is_empty()
        || delete_id.is_some()
        || apply_update
        || gh_add.is_some()
        || net_add.is_some()
        || import_list.is_some()
        || pull_list
        || (bench == 0
            && shot.is_none()
            && !check_update
            && !self_check
            && !json_out
            && fetch_doc.is_none()
            && gh_fetch.is_none()
            && gh_assets.is_none()
            && gh_variant.is_none()
            && cmp_dir.is_none()
            && probe_source.is_none()
            && set_token.is_none()
            && !clear_token);
    let _instance = if writes_disk {
        match single::acquire(&root) {
            single::Acquire::Ok(g) => Some(g),
            single::Acquire::Busy => {
                let shown = single::focus_existing("UDiskTools");
                let msg = if shown {
                    "已经有一个 UDiskTools 在运行（同一数据目录），已把它切到前台".to_string()
                } else {
                    "已经有一个 UDiskTools 在运行（同一数据目录）；请先在那边操作，或关掉它再启动"
                        .to_string()
                };
                if bench == 0 && shot.is_none() {
                    log::warn(format!("启动被拒：{msg}"));
                }
                println!("{msg}");
                std::process::exit(single::EXIT_ALREADY_RUNNING);
            }
            single::Acquire::Failed(e) => {
                // 建不出互斥量不该挡住正常使用，只记一笔
                if bench == 0 && shot.is_none() {
                    log::warn(format!("单实例检查不可用：{e}"));
                }
                None
            }
        }
    } else {
        None
    };

    // FR-11：日志与崩溃钩子（截图/压测不写日志，避免污染）
    if bench == 0 && shot.is_none() {
        log::init(&root);
        log::install_panic_hook();
        // v1.56：清掉自更新上一轮留下的 `UDiskTools.old.exe`。
        // 拿到单实例锁才做——被拒的进程说明已经有 GUI 在跑，别去动同一个目录。
        if _instance.is_some() {
            selfup::sweep_old();
        }
        log::info(format!(
            "启动 v{} root={} args={}",
            env!("CARGO_PKG_VERSION"),
            root.display(),
            args.join(" ")
        ));
    }
    let prefs = settings::Settings::load(&root);
    // v1.54：CLI 没给 `--source` 时优先用设置里配的网络源（验证通过才存），
    // 再退到旧版 `extra.source_url`，最后才是内置默认。GUI 那边同样口径。
    let url = source_url
        .clone()
        .or_else(|| {
            let s = prefs.source_url.trim();
            if s.is_empty() {
                None
            } else {
                Some(s.to_string())
            }
        })
        .or_else(|| {
            prefs
                .extra
                .get("source_url")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
        })
        .unwrap_or_else(|| source::DEFAULT_URL.to_string());

    // ---- 无窗口模式：凭据维护 / 更新比对
    if let Some(t) = set_token {
        match cred::save_token(&root, &t) {
            Ok(()) => {
                println!("已保存凭据（DPAPI 加密）：{}", cred::mask(&t));
                println!(
                    "文件：{}",
                    root.join("data").join("credentials.bin").display()
                );
            }
            Err(e) => {
                println!("保存失败：{e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    if clear_token {
        match cred::clear_token(&root) {
            Ok(()) => println!("已删除凭据"),
            Err(e) => println!("删除失败：{e}"),
        }
        return Ok(());
    }
    if let Some(m) = update_mode {
        let mut s = settings::Settings::load(&root);
        s.update_mode = m;
        match s.save(&root) {
            Ok(()) => println!(
                "更新方式已设为「{}」（{}）",
                m.label(),
                root.join("data").join("settings.json").display()
            ),
            Err(e) => {
                println!("保存失败：{e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }
    // FR-01.4：命令行写操作也走同一道只读门禁（界面侧在 App::write_gate）
    if (delete_id.is_some()
        || apply_update
        || gh_add.is_some()
        || net_add.is_some()
        || import_list.is_some()
        || pull_list)
        && !root_writable(&root)
    {
        log::warn(format!(
            "只读模式：{} 不可写，命令行写操作被拒绝",
            root.display()
        ));
        println!(
            "只读模式：{} 不可写，登记 / 更新 / 删除已禁用",
            root.display()
        );
        std::process::exit(1);
    }
    if let Some(id) = delete_id.as_deref() {
        std::process::exit(run_delete(&root, id, remove_only));
    }
    if export {
        std::process::exit(run_export(&root));
    }
    if let Some(t) = fetch_doc.as_deref() {
        std::process::exit(run_fetch_doc(&root, t));
    }
    // v1.25：一键导入的"只拉不登记"通道。与界面里那条路共用 ghimport::run，
    // 结果留在 data/staging/gh-<id>/，不碰 catalog.json——用来验证挑选与解压是否正常。
    if let Some(url) = gh_assets {
        let code = run_gh_assets(&root, &url, &prefs);
        std::process::exit(code);
    }
    if let Some(url) = gh_variant {
        let code = run_gh_variant(&root, &url, &gh_asset, &gh_cat, &gh_pkg, &prefs);
        std::process::exit(code);
    }
    if let Some(url) = gh_fetch {
        let code = run_gh_fetch(&root, &url, &prefs);
        std::process::exit(code);
    }
    if let Some(url) = gh_add {
        let code = run_gh_add(&root, &url, &gh_cat, &prefs);
        std::process::exit(code);
    }
    // v1.61：只探测第三方直链判据（只读，不下载整包）
    if let Some(url) = net_probe {
        let code = run_net_probe(&url);
        std::process::exit(code);
    }
    // v1.63：并行测速镜像候选（只读，每条最多 64 KB）
    if let Some(url) = probe_mirrors {
        let code = run_probe_mirrors(&url, &prefs);
        std::process::exit(code);
    }
    // v1.60：第三方固定地址整包导入（网络孤版）
    if let Some(url) = net_add {
        let code = run_net_add(&root, &url, &net_cat, &prefs);
        std::process::exit(code);
    }
    // v1.52 迁移：清单搬运（本地文件 / 云端拉取）
    if let Some(file) = import_list {
        let code = run_import_list(&root, &file);
        std::process::exit(code);
    }
    if pull_list {
        let code = run_pull_list(&root, &url);
        std::process::exit(code);
    }
    // v1.54：只校验软件源地址（只读，不写配置、不写缓存）
    if let Some(u) = probe_source {
        let code = run_probe_source(&root, &u);
        std::process::exit(code);
    }
    if let Some(dir) = cmp_dir.as_deref() {
        std::process::exit(run_compare(&root, dir, json_out));
    }
    // v1.56：只查程序自己的新版本（只读）
    if self_check {
        std::process::exit(run_self_check());
    }
    if check_update {
        let code = run_check_update(&root, &url, json_out);
        std::process::exit(code);
    }
    // v1.67：软件库版本检查（只读、真联网）；用来核对 GitHub 限流是否已绕开
    if check_lib {
        std::process::exit(run_check_lib(&root, json_out));
    }
    // v1.68：真更新一个包（写盘）；用来核对"下载成功但版本没变"这类落盘问题
    if let Some(id) = upd_pkg.as_deref() {
        std::process::exit(run_upd_pkg(&root, id));
    }
    if apply_update {
        let code = run_apply_update(&root, &url, only_pkg.as_deref(), force, max_mb);
        std::process::exit(code);
    }

    // 窗口尺寸：有记录就用记录的，否则默认 1200×800（v1.16 起）
    const DEFAULT_W: f32 = 1200.0;
    const DEFAULT_H: f32 = 800.0;
    let mut vp = egui::ViewportBuilder::default()
        .with_min_inner_size([900.0, 560.0])
        .with_title("UDiskTools")
        // 任务栏 / Alt-Tab / 标题栏图标：与 exe 文件图标同一个绿色 U（64 px 够用到 200% 缩放）
        .with_icon(std::sync::Arc::new(icon::app_icon(64)));
    // 旧默认 1152×678 视为"没动过窗口"，直接用新默认，避免用户升级后看不到新尺寸
    let recorded = prefs.window.has_size()
        && !((prefs.window.w - 1152.0).abs() < 0.5 && (prefs.window.h - 678.0).abs() < 0.5);
    vp = if recorded {
        vp.with_inner_size([prefs.window.w, prefs.window.h])
    } else {
        vp.with_inner_size([DEFAULT_W, DEFAULT_H])
    };
    if prefs.window.has_pos() {
        vp = vp.with_position([prefs.window.x, prefs.window.y]);
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: vp,
        ..Default::default()
    };

    eframe::run_native(
        "UDiskTools",
        options,
        Box::new(move |cc| {
            if !no_cjk {
                install_cjk_font(&cc.egui_ctx, &cjk_font);
            }
            // 主题按偏好恢复（v1.10 起默认浅色卡片风）
            // 字号：v1.16 起只缩放字体，不改 pixels_per_point，窗口大小恒定
            let scale = prefs.ui_scale_clamped();
            theme::set_scale(scale);
            if let Some(f) = dpi {
                cc.egui_ctx.set_pixels_per_point(f.clamp(0.5, 4.0));
            }
            cc.egui_ctx.set_theme(if prefs.dark {
                egui::ThemePreference::Dark
            } else {
                egui::ThemePreference::Light
            });
            // 配色/圆角/字号统一由 theme 模块下发（参考 LightC 的卡片风）
            theme::apply(&cc.egui_ctx, prefs.dark);
            let launch = app::LaunchArgs {
                root,
                bench,
                t0,
                shot,
                imports,
                view,
                icon_size,
                hw_start,
                source_url: url,
                show_update,
                show_settings,
                show_editor,
                show_pick,
                net_demo,
                fake_apply,
                fake_upd,
                show_lib,
                fake_lib,
                fake_queue,
                migrate_now,
                migrate_ask,
                fake_fail,
                show_detail,
                show_doc,
                doc_hidden,
                set_scroll,
                show_view,
                show_compare,
                shot_frame,
                dpi,
                fake_dl,
                fake_done,
                fake_ms,
                fake_updbatch,
                fake_updjob,
                show_dl,
                stats: stats_on,
                persist_prefs: bench == 0,
            };
            Ok(Box::new(app::App::new(&cc.egui_ctx, launch)))
        }),
    )
}

/// 与 `app::probe_writable` 同一判据：试写一个临时文件
fn root_writable(root: &Path) -> bool {
    if std::fs::create_dir_all(root).is_err() {
        return false;
    }
    let probe = root.join("data").join(".write-probe");
    if let Some(parent) = probe.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return false;
    }
    let ok = std::fs::write(&probe, b"ok").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// v1.32 FR-09.4：`--compare DIR [--json]`——与另一块 U 盘的清单对比。
///
/// 退出码：0 = 两边一致；1 = 有差异；2 = 读不到 / 解析失败。
/// 只读：两份清单都只 load，不写盘。
fn run_compare(root: &Path, other: &str, json: bool) -> i32 {
    let (local, _, _) = model::Catalog::load(root);
    let (remote, label) = match compare::load_other(std::path::Path::new(other)) {
        Ok(v) => v,
        Err(e) => {
            println!("对比失败：{e}");
            return 2;
        }
    };
    let d = compare::compare(&local, &remote);
    if json {
        match serde_json::to_string_pretty(&d) {
            Ok(s) => println!("{s}"),
            Err(e) => {
                println!("输出 JSON 失败：{e}");
                return 2;
            }
        }
    } else {
        println!("本地：{}（{} 个包）", root.display(), local.packages.len());
        println!("对方：{other} → {label}（{} 个包）", remote.packages.len());
        println!("{}", d.summary());
        let group = |title: &str, rows: &[compare::Row], ver: bool| {
            if rows.is_empty() {
                return;
            }
            println!("\n{title}（{}）", rows.len());
            for r in rows {
                if ver {
                    println!("  {}  {} → {}", r.name, r.ver_local, r.ver_remote);
                } else {
                    let v = if r.ver_local.is_empty() {
                        &r.ver_remote
                    } else {
                        &r.ver_local
                    };
                    println!("  {}  v{}  {}", r.name, v, r.cat);
                }
            }
        };
        group("仅本地有", &d.local_only, false);
        group("仅对方有", &d.remote_only, false);
        group("本地较新", &d.newer_local, true);
        group("对方较新", &d.newer_remote, true);
        if d.is_clean() {
            println!("\n两边完全一致（{} 个包版本相同）", d.same);
        }
    }
    if d.is_clean() { 0 } else { 1 }
}

/// FR-14.5 的命令行删除：与界面右键删除同语义
/// —— 非 `remove_only` 时把包目录 rename 进 `data/.trash/<时间戳>-<id>/`，
/// 清单保存失败则把目录搬回去并保留条目。
fn run_delete(root: &Path, id: &str, remove_only: bool) -> i32 {
    let (mut cat, origin, _w) = model::Catalog::load(root);
    if !matches!(origin, model::Origin::Local) {
        println!("当前没有本地清单（data/catalog.json），无法删除");
        return 1;
    }
    let Some(idx) = cat.packages.iter().position(|p| p.id == id) else {
        println!("清单里没有 id = {id} 的包");
        return 1;
    };
    let pkg = cat.packages[idx].clone();
    let base = if pkg.dir.is_empty() {
        crate::paths::resolve(root, &format!("apps/{}", pkg.id))
    } else {
        crate::paths::resolve(root, &pkg.dir)
    };
    let mut to = PathBuf::new();
    // v1.31：变体目录（`_macos` / `_win-arm64` …）与包目录同一个 stamp，一起进回收站
    let mut extras: Vec<(PathBuf, PathBuf)> = Vec::new();
    if !remove_only && (base.exists() || !variants::sibling_dirs(&base).is_empty()) {
        let trash = root.join("data").join(".trash");
        if let Err(e) = std::fs::create_dir_all(&trash) {
            println!("创建回收站失败：{e}");
            return 1;
        }
        let stamp = model::now_local_iso().replace([':', '+'], "-");
        if base.exists() {
            to = trash.join(format!("{stamp}-{}", pkg.id));
            let mut n = 2;
            while to.exists() {
                to = trash.join(format!("{stamp}-{}-{n}", pkg.id));
                n += 1;
            }
            if let Err(e) = std::fs::rename(&base, &to) {
                println!("目录被占用或不可写，删除中止：{e}");
                return 1;
            }
        }
        for sib in variants::sibling_dirs(&base) {
            let sname = sib
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut sto = trash.join(format!("{stamp}-{sname}"));
            let mut k = 2;
            while sto.exists() {
                sto = trash.join(format!("{stamp}-{sname}-{k}"));
                k += 1;
            }
            match std::fs::rename(&sib, &sto) {
                Ok(()) => extras.push((sib, sto)),
                Err(e) => println!("变体目录移入回收站失败 {}：{e}（原样保留）", sib.display()),
            }
        }
    }
    cat.packages.remove(idx);
    if let Err(e) = cat.save(root) {
        if !remove_only && to.exists() {
            let _ = std::fs::rename(&to, &base);
        }
        for (from, bak) in extras.drain(..) {
            let _ = std::fs::rename(&bak, &from);
        }
        println!("清单保存失败，已回滚：{e}");
        return 1;
    }
    println!(
        "已删除「{}」{}{}",
        pkg.name,
        if remove_only {
            "（仅清清单，文件保留）".to_string()
        } else if to.as_os_str().is_empty() {
            "（目录原本不存在，只清了清单）".to_string()
        } else {
            format!("→ 回收站 {}", to.display())
        },
        if extras.is_empty() {
            String::new()
        } else {
            format!("，另带走 {} 个变体目录", extras.len())
        }
    );
    0
}

/// --check-update：拉源 + 比对，结果打到 stdout。
/// 退出码：0 = 无待办；2 = 有可更新/可新增；1 = 失败。
/// FR-09.1：`--export` 把清单写成 appsource.json 同构文件，打印落盘路径。
/// v1.25：`--gh-fetch URL` —— 一键导入的"只拉不登记"通道。
///
/// 走的是界面里完全同一条 `ghimport::run`（挑资产 → 镜像下载 → 解压 → 选主程序），
/// 只是最后把产物留在 `data/staging/gh-<id>/` 而不写清单，方便验证与人工检查。
fn run_gh_fetch(root: &std::path::Path, input: &str, prefs: &settings::Settings) -> i32 {
    let repo = match ghimport::parse_repo(input) {
        Ok(r) => r,
        Err(e) => {
            println!("{e}");
            return 2;
        }
    };
    let token = cred::load_token(root);
    let live = ghimport::Live::new();
    println!("[gh] {repo}：查询最新 release…");
    match ghimport::run(&repo, root, token.as_deref(), &prefs.mirrors, &live) {
        Ok(imp) => {
            let size: u64 = walk_size(&imp.staging);
            println!("[gh] 成功：{} {}", imp.repo, imp.tag);
            println!("[gh] 资产：{}", imp.asset);
            println!("[gh] 主程序：{}", imp.exe_rel);
            println!("[gh] 版本号：{}", imp.version);
            println!("[gh] 简介：{}", imp.desc);
            println!(
                "[gh] 解压目录（{} 个文件 / {}）：{}",
                walk_count(&imp.staging),
                hsize(size),
                imp.staging.display()
            );
            0
        }
        Err(e) => {
            println!("[gh] 失败：{e}");
            1
        }
    }
}

/// v1.30：`--gh-assets URL` —— 只列 release 的全部资产，按"平台 / 形态"归类并标出默认项。
///
/// 不下载任何东西，用来核对"默认挑哪个"是否符合预期（安装版优先）以及
/// 详情页"其他版本"会显示成什么样。
fn run_gh_assets(root: &std::path::Path, input: &str, prefs: &settings::Settings) -> i32 {
    let repo = match ghimport::parse_repo(input) {
        Ok(r) => r,
        Err(e) => {
            println!("{e}");
            return 2;
        }
    };
    let token = cred::load_token(root);
    let rel = match fetch::latest(&repo, token.as_deref(), 25_000) {
        Ok(r) => r,
        Err(e) => {
            println!("[gh] 失败：{e}");
            return 1;
        }
    };
    let list = variants::list(&rel);
    let default = ghimport::pick_windows(&rel).map(|a| a.name.clone());
    println!(
        "[gh] {repo} {}：共 {} 个资产，可下载 {} 个",
        rel.version,
        rel.assets.len(),
        list.len()
    );
    println!(
        "  {:<44} {:<8} {:<8} {:>9}  落点",
        "资产", "平台", "形态", "体积"
    );
    for v in &list {
        let mark = if Some(&v.asset.name) == default.as_ref() {
            "  ← 默认"
        } else {
            ""
        };
        // v1.31：把落点目录也列出来——arm64 / 32 位 / 其它平台各有自己的子目录，
        // 光看平台列分不清会落到哪儿
        let dest = variants::dir_for(std::path::Path::new("<包目录>"), v.platform, v.arch);
        let dest = dest
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        println!(
            "  {:<44} {:<8} {:<8} {:>9}  {dest}{mark}",
            v.asset.name,
            v.platform.key(),
            v.form.label(),
            variants::human_size(v.asset.size)
        );
    }
    if default.is_none() {
        println!("  （没有可用的 Windows 资产：默认项为空，只能手动挑）");
    }
    let _ = prefs;
    0
}

/// v1.30：`--gh-variant URL --asset NAME --pkg ID [--gh-cat cat_x]`
/// —— 下载指定的"其他版本"到 `apps/<分类>/<包>[ _平台 ]/`，**原样保存不解压**。
///
/// 与详情页里的下载按钮共用 `variants::dir_for` 的落点规则，用于自动化回归。
fn run_gh_variant(
    root: &std::path::Path,
    input: &str,
    asset: &str,
    cat: &str,
    pkg: &str,
    prefs: &settings::Settings,
) -> i32 {
    if asset.trim().is_empty() {
        println!("缺少 --asset（要下载的资产文件名，可先用 --gh-assets 查看）");
        return 2;
    }
    if pkg.trim().is_empty() {
        println!("缺少 --pkg（落点目录名，例如 rustyfiles）");
        return 2;
    }
    let repo = match ghimport::parse_repo(input) {
        Ok(r) => r,
        Err(e) => {
            println!("{e}");
            return 2;
        }
    };
    let token = cred::load_token(root);
    let rel = match fetch::latest(&repo, token.as_deref(), 25_000) {
        Ok(r) => r,
        Err(e) => {
            println!("[gh] 失败：{e}");
            return 1;
        }
    };
    let Some(v) = variants::list(&rel)
        .into_iter()
        .find(|v| v.asset.name == asset)
    else {
        println!(
            "[gh] {} 里没有资产「{asset}」，用 --gh-assets 看清单",
            rel.tag
        );
        return 1;
    };
    let base = crate::paths::resolve(root, &format!("apps/{cat}/{pkg}"));
    let dir = variants::dir_for(&base, v.platform, v.arch);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        println!("建目录失败：{e}");
        return 1;
    }
    let dest = dir.join(&v.asset.name);
    println!(
        "[gh] 下载 {}（{} · {} · {}）→ {}",
        v.asset.name,
        v.platform.label(),
        v.form.label(),
        variants::human_size(v.asset.size),
        dest.display()
    );
    let max = 4u64 << 30;
    match fetch::download_progress(
        &v.asset,
        &dest,
        token.as_deref(),
        max,
        120_000,
        &prefs.mirrors,
        net::Halt::none(),
        &mut |n, hint| {
            if n % (8 * 1024 * 1024) < 64 * 1024 {
                println!("  [{}] {}", hint, variants::human_size(n));
            }
        },
    ) {
        Ok(fetch::Downloaded::Done(bytes)) => {
            println!(
                "[gh] 已保存：{}（{}）{}",
                dest.display(),
                variants::human_size(bytes),
                if v.form.keep_archive() {
                    "· 压缩包原样保留，未解压"
                } else {
                    ""
                }
            );
            0
        }
        // 没传停机开关就不会被暂停；真出现按失败退出，别报成"已保存"
        Ok(fetch::Downloaded::Paused(_)) => {
            println!("[gh] 下载被暂停（CLI 下不该出现）：{}", dest.display());
            1
        }
        Err(e) => {
            println!("[gh] 下载失败：{e}");
            1
        }
    }
}
/// v1.25：`--gh-add URL [--gh-cat ID]` —— 一键导入的完整通道（拉取 + 落盘 + 登记）。
///
/// 与界面上"拉取并新建"共用 `ghimport::run` + `ghimport::add_imported`，
/// 用于批量补包和回归验证；不传 `--gh-cat` 时落到"其他"分类。
fn run_gh_add(root: &std::path::Path, input: &str, cat: &str, prefs: &settings::Settings) -> i32 {
    let repo = match ghimport::parse_repo(input) {
        Ok(r) => r,
        Err(e) => {
            println!("{e}");
            return 2;
        }
    };
    let token = cred::load_token(root);
    let live = ghimport::Live::new();
    println!("[gh] {repo}：查询最新 release…");
    let imp = match ghimport::run(&repo, root, token.as_deref(), &prefs.mirrors, &live) {
        Ok(imp) => imp,
        Err(e) => {
            println!("[gh] 失败：{e}");
            return 1;
        }
    };
    println!("[gh] 资产：{} / 主程序：{}", imp.asset, imp.exe_rel);
    let (mut cat_json, _origin, _warn) = model::Catalog::load(root);
    match ghimport::add_imported(root, &mut cat_json, imp, cat) {
        Ok((id, name)) => {
            println!("[gh] 已登记：{id}（{name}）→ 分类 {cat}");
            0
        }
        Err(e) => {
            println!("[gh] 登记失败：{e}");
            1
        }
    }
}

/// v1.60：`--net-add URL [--net-cat ID]` —— 网络孤版（第三方直链）的完整通道。
///
/// 与界面上的"拉取并新建"共用 `netpkg::fetch` + `netpkg::add_imported`；
/// 登记后会把这次的文件大小写进 `appsource.json` 当更新基线（以后只比大小）。
/// v1.63：`--probe-mirrors URL` —— 对某个 GitHub 资产 URL 并行测速全部镜像候选，
/// 按实测速度打印排名。只读，每条最多读 64 KB，不落盘。
///
/// 用途是排查"现在到底哪条镜像快"：设置里那一串顺序是 2026-12-23 的实测结论，
/// 公益镜像随时会变，隔几天跑一次就知道该把谁挪到前面。
fn run_probe_mirrors(url: &str, prefs: &settings::Settings) -> i32 {
    if !url.starts_with("http") {
        println!("要一个 http(s) 开头的资产地址；示例：");
        println!(
            "  --probe-mirrors https://github.com/Koimsurai/Arke/releases/download/v0.14.2/Arke.exe"
        );
        return 2;
    }
    let t0 = std::time::Instant::now();
    let rows = fetch::probe_report(url, &prefs.mirrors);
    println!("[mirror] 地址：{url}");
    if rows.len() <= 1 {
        println!("[mirror] 没有镜像候选（这个地址不走镜像，或设置里清空了）");
        return 0;
    }
    println!(
        "[mirror] 并行测速 {} 条（总耗时 {} ms，每条只读到够算速度就断）",
        rows.len() - 1,
        t0.elapsed().as_millis()
    );
    for (i, r) in rows.iter().enumerate() {
        let speed = match r.bps {
            Some(b) => format!("{:>8.0} KB/s {:>6} ms", b / 1024.0, r.ms),
            None if r.state == "down" => "—— 不通（报错或预算内没回来）——".to_string(),
            None => "—— 未测（排在兜底顺位）——".to_string(),
        };
        println!("[mirror] {:>2}. {speed}  {}", i + 1, r.url);
    }
    match rows.iter().find(|r| r.bps.is_some()) {
        Some(r) => println!("[mirror] 结论：下次下载会先试 {}", r.url),
        None => println!("[mirror] 结论：一条都不通，下次下载会直接回落原始地址"),
    }
    0
}

/// v1.61：`--net-probe URL` —— 只读探测一个第三方直链的多因子判据，不下载整包、不写文件。
///
/// 连探两次，第二次带上第一次的结果做条件请求，把「304 / 版本号 / 首尾采样 / 大小」
/// 逐项打出来，方便离线核对判更新逻辑的实际效果。
fn run_net_probe(url: &str) -> i32 {
    if !netpkg::looks_like_file(url) {
        println!("这不是软件包地址：要 http(s) 开头、以 .zip / .exe / .7z 等结尾");
        return 2;
    }
    let t0 = std::time::Instant::now();
    let base = match direct::probe(url, 25_000) {
        Ok(p) => p,
        Err(e) => {
            println!("[probe] 失败：{e}");
            return 1;
        }
    };
    println!("[probe] 地址：{url}");
    println!("[probe] 首次探测（{} ms）", t0.elapsed().as_millis());
    println!("[probe]   摘要：{}", base.brief());
    println!("[probe]   大小：{} 字节", base.len);
    println!(
        "[probe]   上游版本：{}",
        if base.version.is_empty() {
            "（地址与附件名里都没有版本号）".to_string()
        } else {
            base.version.clone()
        }
    );
    println!(
        "[probe]   首段采样：{}",
        if base.head.is_empty() {
            "（取不到）"
        } else {
            &base.head
        }
    );
    println!(
        "[probe]   尾段采样：{}",
        if base.tail.is_empty() {
            "（服务器不支持 Range）"
        } else {
            &base.tail
        }
    );
    println!("[probe]   指纹：{}", base.fingerprint());

    // 第二次：把首次结果当基线做条件请求，理论上应命中 304
    let now = match direct::probe_with(url, 25_000, Some(&base)) {
        Ok(p) => p,
        Err(e) => {
            println!("[probe] 二次探测失败：{e}");
            return 1;
        }
    };
    println!("[probe] 二次探测（带 If-None-Match / If-Modified-Since）");
    println!("[probe]   304 命中：{}", now.fresh);
    println!("[probe]   摘要：{}", now.brief());

    let d = direct::Direct {
        url: url.to_string(),
        version: String::new(),
    };
    let mut pkg = model::Package {
        id: "probe".into(),
        name: "probe".into(),
        // 用 0.0.1 当本地版本，好让"上游版本更高"这一条能被观察到
        version: "0.0.1".into(),
        ..Default::default()
    };
    println!(
        "[probe] 判定（无基线）：{:?}",
        direct::verdict(&pkg, &d, &now)
    );
    direct::save_probe(&mut pkg, &base);
    println!(
        "[probe] 判定（有基线）：{:?}",
        direct::verdict(&pkg, &d, &now)
    );
    0
}

fn run_net_add(root: &std::path::Path, url: &str, cat: &str, prefs: &settings::Settings) -> i32 {
    if !netpkg::looks_like_file(url) {
        println!("这不是软件包地址：要 http(s) 开头、以 .zip / .exe / .7z 等结尾");
        return 2;
    }
    println!(
        "[net] {}（{}）：探测大小…",
        netpkg::guess_name(url),
        netpkg::host_of(url)
    );
    // 同一地址已经登记过就别再下一遍（与界面上的查重一致）
    let (mut cat_json, _origin, _warn) = model::Catalog::load(root);
    if let Some(name) = netpkg::existing(&cat_json, url) {
        println!("[net] 已在库：{name}（同一地址不会重复拉取）");
        return 0;
    }
    let live = ghimport::Live::new();
    let imp = match netpkg::fetch(url, root, &prefs.mirrors, &live) {
        Ok(imp) => imp,
        Err(e) => {
            println!("[net] 失败：{e}");
            return 1;
        }
    };
    let size = imp.probe.as_ref().map(|p| p.len).unwrap_or(0);
    println!("[net] 主程序：{}（{} 字节）", imp.exe_rel, size);
    match netpkg::add_imported(root, &mut cat_json, imp, cat, url) {
        Ok((id, name)) => {
            println!("[net] 已登记：{id}（{name}）→ 分类 {cat}，基线大小 {size}");
            0
        }
        Err(e) => {
            println!("[net] 登记失败：{e}");
            1
        }
    }
}

/// v1.52：`--import-list FILE` —— 从本地 json 导入软件包清单（离线换机路径）。
///
/// 与界面上的"导入清单…"共用同一份 `read_list_file` + `merge_catalog_into` 语义：
/// 只补缺，不动已有条目；分类缺则补；写完打印新增/跳过各多少。
fn run_import_list(root: &std::path::Path, file: &str) -> i32 {
    let path = std::path::Path::new(file);
    let remote = match app::read_list_file(path) {
        Ok(c) => c,
        Err(e) => {
            println!("[list] 读取失败：{e}");
            return 2;
        }
    };
    println!(
        "[list] {}：{} 个包 / {} 个分类",
        path.display(),
        remote.packages.len(),
        remote.categories.len()
    );
    let (mut cat, _origin, _warn) = model::Catalog::load(root);
    let before = cat.packages.len();
    let (added, skipped, new_cats) = app::merge_catalog_into(&mut cat, remote, "local");
    if (added > 0 || new_cats > 0)
        && let Err(e) = cat.save(root)
    {
        println!("[list] 写入失败：{e}");
        return 1;
    }
    println!(
        "[list] 完成：新增 {added} 个包 / {new_cats} 个分类，跳过已有 {skipped} 个；本地条目 {} → {}",
        before,
        cat.packages.len()
    );
    log::info(format!("命令行导入清单：+{added} / skip {skipped}"));
    0
}

/// v1.52：`--pull-list` —— 从默认源（GitHub 上的 appsource.json）拉清单并只登记。
///
/// 不下载任何软件文件（那是界面里"全部下载"按钮的活），只把条目落到 `data/catalog.json`。
fn run_pull_list(root: &std::path::Path, url: &str) -> i32 {
    let token = cred::load_token(root);
    println!("[list] 拉取清单：{url}");
    let cat = match source::refresh(root, url, token.as_deref(), 15_000) {
        Ok(r) => r.catalog,
        Err(e) => {
            println!("[list] 拉取失败：{e}");
            return 1;
        }
    };
    println!(
        "[list] 拿到 {} 个包 / {} 个分类",
        cat.packages.len(),
        cat.categories.len()
    );
    let (mut local, _origin, _warn) = model::Catalog::load(root);
    let before = local.packages.len();
    let (added, skipped, new_cats) = app::merge_catalog_into(&mut local, cat, "github");
    if (added > 0 || new_cats > 0)
        && let Err(e) = local.save(root)
    {
        println!("[list] 写入失败：{e}");
        return 1;
    }
    println!(
        "[list] 完成：新增 {added} 个包 / {new_cats} 个分类，跳过已有 {skipped} 个；本地条目 {} → {}",
        before,
        local.packages.len()
    );
    log::info(format!("命令行拉取清单：+{added} / skip {skipped}"));
    0
}

/// v1.54：`--probe-source URL` —— 只验证这个地址能不能当软件源。
///
/// 与设置里「验证并保存」走同一条 `source::probe`（严格校验 appsource.json 格式），
/// 但**不写配置、不写缓存**，纯粹自测/排障用。
fn run_probe_source(root: &std::path::Path, url: &str) -> i32 {
    let token = cred::load_token(root);
    println!("[probe] 验证软件源：{url}");
    match source::probe(url, token.as_deref(), 15_000) {
        Ok((ncat, npkg)) => {
            println!("[probe] 合格：{ncat} 个分类 / {npkg} 个包（未保存、未写缓存）");
            0
        }
        Err(e) => {
            println!("[probe] 不合格：{e}");
            1
        }
    }
}

fn hsize(b: u64) -> String {
    if b >= 1 << 30 {
        format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
    } else if b >= 1 << 20 {
        format!("{:.1} MB", b as f64 / (1u64 << 20) as f64)
    } else {
        format!("{} KB", b / 1024)
    }
}

fn walk_size(dir: &std::path::Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0u64;
    for e in rd.flatten() {
        let p = e.path();
        n += match e.metadata() {
            Ok(m) if m.is_dir() => walk_size(&p),
            Ok(m) => m.len(),
            Err(_) => 0,
        };
    }
    n
}

fn walk_count(dir: &std::path::Path) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut n = 0usize;
    for e in rd.flatten() {
        let p = e.path();
        n += match e.metadata() {
            Ok(m) if m.is_dir() => walk_count(&p),
            Ok(_) => 1,
            Err(_) => 0,
        };
    }
    n
}

fn run_export(root: &std::path::Path) -> i32 {
    let (cat, origin, warn) = model::Catalog::load(root);
    if let Some(w) = warn {
        println!("注意：{w}");
    }
    if matches!(origin, model::Origin::Empty) && cat.packages.is_empty() {
        println!("清单是空的，没有可导出的内容：{}", root.display());
        return 1;
    }
    // v1.54b：直接写程序目录的 appsource.json（与 exe 同目录），不再散到 export\
    let path = root.join("appsource.json");
    let body = match serde_json::to_string_pretty(&cat) {
        Ok(b) => b,
        Err(e) => {
            println!("序列化失败：{e}");
            return 1;
        }
    };
    if let Err(e) = std::fs::write(&path, &body) {
        println!("写入失败：{e}");
        return 1;
    }
    println!(
        "已导出软件源 {} 个分类 / {} 个包 → {}",
        cat.categories.len(),
        cat.packages.len(),
        path.display()
    );
    0
}

/// v1.35：`--fetch-doc <包 id | owner/repo>`——把"获取完整说明"这条链路单独跑一遍。
///
/// 只读：不写 `data/cache/readme/`、不改清单。用来核对某个包到底挑中了哪个
/// README 文件（中文版还是英文兜底），拉不到时也能直接看到失败原因。
fn run_fetch_doc(root: &std::path::Path, target: &str) -> i32 {
    let target = target.trim();
    if target.is_empty() {
        println!("用法：--fetch-doc <包 id 或 owner/repo>");
        return 2;
    }
    // 先按包 id 找；找不到就把它当 owner/repo 直接探测（不落盘、不登记）
    let (cat, _origin, _warn) = model::Catalog::load(root);
    let pkg = cat.packages.iter().find(|p| p.id == target);
    let (readme, repo, label) = match pkg {
        Some(p) => {
            let src = p.extra.get("package_source");
            (
                p.extra
                    .get("readme")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .trim_start_matches('/')
                    .to_string(),
                src.and_then(|v| v.get("repo"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string(),
                format!("包 {}", p.id),
            )
        }
        None => (String::new(), target.to_string(), format!("仓库 {target}")),
    };
    if readme.is_empty() && repo.is_empty() {
        println!("{label}：这个包不是 GitHub 项目（direct 型），没有 README 可拉");
        return 1;
    }
    println!("{label}：readme={readme:?} repo={repo:?}");

    let out = if readme.is_empty() {
        source::fetch_readme_auto(root, &repo)
    } else {
        source::fetch_doc(root, &repo, &readme).map(|t| (t, readme.clone()))
    };
    match out {
        Ok((text, from)) => {
            let lines = text.lines().count();
            let chars = text.chars().count();
            println!("OK 来源：{from}（{lines} 行 / {chars} 字）");
            for l in text.lines().take(12) {
                println!("  | {l}");
            }
            0
        }
        Err(e) => {
            println!("失败：{e}");
            1
        }
    }
}

/// FR-08.11：把直链探测基线写回本地清单（命令行路径直接落盘；界面路径在 UI 线程里做）
fn save_direct_baselines(
    root: &std::path::Path,
    local: &model::Catalog,
    baselines: &[(String, serde_json::Value)],
) {
    if baselines.is_empty() {
        return;
    }
    let mut cat = local.clone();
    let mut n = 0usize;
    for (id, v) in baselines {
        if let Some(p) = cat.packages.iter_mut().find(|p| &p.id == id) {
            p.extra.insert("direct_probe".to_string(), v.clone());
            n += 1;
        }
    }
    if n == 0 {
        return;
    }
    match cat.save(root) {
        Ok(_) => println!("已记录 {n} 个直链包的基线（下次探测就能判断上游有没有变）"),
        Err(e) => println!("直链基线写入清单失败：{e}"),
    }
}

/// --self-check：只查本程序的最新发布，结果打到 stdout。
///
/// 不下载、不动 exe、不写配置，所以自动化脚本可以随时跑。
fn run_self_check() -> i32 {
    let root = model::program_root();
    let token = cred::load_token(&root);
    println!("本机版本：v{}", selfup::VERSION);
    println!("仓库：{}", selfup::REPO);
    match selfup::check(token.as_deref()) {
        Ok(info) => {
            println!(
                "线上最新：{}（{}）",
                info.tag,
                crate::app::human_bytes(info.size)
            );
            println!(
                "资产校验：{}",
                match &info.sha256 {
                    Some(h) => format!("上游带 SHA-256 {h}"),
                    None => "上游没给校验值（只能比体积）".to_string(),
                }
            );
            if !info.notes.is_empty() {
                println!("更新说明：{}", info.notes);
            }
            if info.newer {
                println!("结论：有新版 v{}，可以下载", info.version);
                println!("下载地址：{}", info.url);
                1
            } else {
                println!("结论：已是最新（线上不低于本机）");
                0
            }
        }
        Err(e) => {
            eprintln!("查询失败：{e}");
            2
        }
    }
}

/// v1.68：真更新一个包（真下载、真替换、真写清单），不开窗口。
///
/// 修的是「下载成功但版本没变」：那类问题只在落盘环节，界面上看不出差别，
/// 又没有可脚本化的入口，只能靠人反复点。这个入口把整条链路跑完并把
/// 每一步的判定打出来（替换了哪些文件、最终写到清单的版本是多少）。
fn run_upd_pkg(root: &std::path::Path, pkg_id: &str) -> i32 {
    let (mut cat, _, _) = model::Catalog::load(root);
    let prefs = settings::Settings::load(root);
    let token = cred::load_token(root);
    println!(
        "凭据：{}",
        match &token {
            Some(t) => format!("已加载（{}）", cred::mask(t)),
            None => "未配置".to_string(),
        }
    );
    let Some(p) = cat.packages.iter().find(|p| p.id == pkg_id) else {
        println!("清单里没有「{pkg_id}」");
        return 1;
    };
    println!("包：{}  本地 {}  目录 {}", p.name, p.version, p.dir);
    for prog in &p.programs {
        println!("  · 程序 {}（exe={}）", prog.name, prog.exe);
    }

    let t0 = std::time::Instant::now();
    let mut shown = 0u64;
    let mut progress = |n: u64, total: u64| {
        if total == 0 {
            return;
        }
        let pct = n * 100 / total;
        if pct >= shown + 10 {
            shown = pct;
            println!("  … {pct}%（{n} / {total} 字节）");
        }
    };
    let mut report = |s: &str| println!("  · {s}");

    let r = install::update_package(
        root,
        &mut cat,
        pkg_id,
        token.as_deref(),
        false,
        512 << 20,
        &prefs.mirrors,
        false,
        net::Halt::none(),
        &mut progress,
        true,
        prefs.keep_old,
        &mut report,
    );
    match r {
        Ok(o) => {
            println!(
                "\n结果：{}  {} → {}  用时 {:.1}s",
                o.status.label(),
                o.from,
                o.to,
                t0.elapsed().as_secs_f32()
            );
            println!("说明：{}", o.message);
            if o.replaced.is_empty() {
                println!("替换文件：无");
            } else {
                println!("替换文件：{}", o.replaced.join("、"));
            }
            if !o.kept.is_empty() {
                println!("保留未动：{}", o.kept.join("；"));
            }
            if let Some(b) = &o.backup {
                println!("备份目录：{}", b.display());
            }
            // 回读清单，确认版本真的落盘了
            let (after, _, _) = model::Catalog::load(root);
            if let Some(q) = after.packages.iter().find(|q| q.id == pkg_id) {
                println!("清单回读：{} 版本 {}", q.name, q.version);
            }
            if matches!(o.status, install::OutStat::Updated) {
                0
            } else {
                2
            }
        }
        Err(e) => {
            println!("\n失败：{e}");
            1
        }
    }
}

/// v1.67：只跑一次软件库版本检查（只读、真联网），逐包打印"走哪条通道 / 结果"。
///
/// 为什么要单独做这个入口：GitHub 匿名 REST API 只有 60 次/小时，在界面上点两下
/// 「重新检查」就整面板 403；而那种问题只能在 GUI 里用眼睛看，既没法脚本化复现，
/// 也没法做回归。这里的判定逻辑（[`fetch::latest_tag_any`]）和界面里用的**是同一份**。
fn run_check_lib(root: &std::path::Path, json_out: bool) -> i32 {
    let cat = model::Catalog::load(root).0;
    let token = cred::load_token(root);
    println!(
        "凭据：{}",
        match &token {
            Some(t) => format!("已加载（{}），优先 REST API", cred::mask(t)),
            None => "未配置，优先网页通道（不吃 API 配额）".to_string(),
        }
    );
    println!("本地 {} 包", cat.packages.len());

    let mut ok = 0usize;
    let mut up = 0usize;
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut noasset = 0usize;
    let mut out: Vec<serde_json::Value> = Vec::new();
    let t0 = std::time::Instant::now();

    for pkg in &cat.packages {
        let repos = app::App::pkg_repos(pkg);
        if repos.is_empty() {
            skipped += 1;
            println!(
                "  -  {:<26} {:<10} —            无上游来源（孤版按 URL 大小判断）",
                pkg.name, pkg.version
            );
            out.push(serde_json::json!({
                "name": pkg.name, "local": pkg.version, "state": "skip", "note": "无上游来源"
            }));
            continue;
        }
        let mut best: Option<(String, String)> = None;
        let mut chan = String::new();
        let mut err = String::new();
        for r in &repos {
            match fetch::latest_tag_any(r, token.as_deref(), 15_000) {
                Ok((v, c)) => {
                    let better = match &best {
                        Some((bv, _)) => model::cmp_version(&v, bv) == std::cmp::Ordering::Greater,
                        None => true,
                    };
                    if better {
                        best = Some((v, r.clone()));
                        chan = c.to_string();
                    }
                }
                Err(e) => err = e,
            }
        }
        match best {
            Some((v, r)) => {
                ok += 1;
                let newer = !pkg.version.is_empty() && model::cmp_version(&v, &pkg.version).is_gt();
                // v1.75：与界面同一套判据——有新版还要确认这版真有能装的 Windows 资产
                let rules = app::pkg_asset_rules(pkg);
                let check = if newer {
                    app::verify_assets(&r, &v, &rules, token.as_deref())
                } else {
                    Ok(true)
                };
                let (state, note) = match &check {
                    Ok(true) if newer => {
                        up += 1;
                        ("ok", "  有新版")
                    }
                    Ok(false) => {
                        up += 1;
                        noasset += 1;
                        ("noasset", "  上游这版没有 Windows 资产")
                    }
                    Ok(_) => ("ok", "  最新"),
                    Err(_) => ("ok", "  有新版（资产未核对）"),
                };
                println!(
                    "  ✓  {:<26} {:<10} → {:<12} {:<4} {}{}",
                    pkg.name, pkg.version, v, chan, r, note
                );
                out.push(serde_json::json!({
                    "name": pkg.name, "local": pkg.version, "remote": v,
                    "repo": r, "channel": chan, "newer": newer, "state": state
                }));
            }
            None => {
                failed += 1;
                println!(
                    "  ✗  {:<26} {:<10} —            {err}",
                    pkg.name, pkg.version
                );
                out.push(serde_json::json!({
                    "name": pkg.name, "local": pkg.version, "state": "fail", "error": err
                }));
            }
        }
    }

    let secs = t0.elapsed().as_secs_f32();
    println!(
        "\n汇总：{ok} 个查到（{up} 个有新版，其中 {noasset} 个上游这版没 Windows 包）/ {failed} 个失败 / {skipped} 个无上游来源，耗时 {secs:.1}s"
    );
    if json_out {
        match serde_json::to_string_pretty(&out) {
            Ok(s) => println!("{s}"),
            Err(e) => println!("JSON 序列化失败：{e}"),
        }
    }
    log::info(format!(
        "CLI 软件库检查：{ok} ok / {failed} failed / {skipped} skipped，{secs:.1}s"
    ));
    if failed == 0 && (ok > 0 || skipped > 0) {
        0
    } else if ok == 0 && skipped == 0 {
        1
    } else {
        2
    }
}

/// v1.94.0：打印被「停止升级」跳过的包（CLI 检查 / 应用各入口共用同一口径）
fn print_stopped(stopped: &[(String, String)]) {
    if stopped.is_empty() {
        return;
    }
    let names = stopped
        .iter()
        .map(|(_, n)| n.as_str())
        .collect::<Vec<_>>()
        .join("、");
    println!("停止升级：已跳过 {} 个包（{names}）", stopped.len());
}

fn run_check_update(root: &std::path::Path, url: &str, json_out: bool) -> i32 {
    let extras = settings::Settings::load(root).extra_sources;
    let local = model::Catalog::load(root).0;
    let token = cred::load_token(root);
    if let Some(t) = &token {
        println!("凭据：已加载（{}）", cred::mask(t));
    } else {
        println!("凭据：未配置（私有库会回 404；可用 --set-token 保存）");
    }
    println!("源地址：{url}");

    // 比对结果的统一打印：正常路径与"源失败但直链包可用"路径共用同一份格式
    let print_plan = |plan: &updater::Plan,
                      remote_n: usize,
                      origins: &std::collections::HashMap<String, String>|
     -> i32 {
        println!("本地 {} 包 / 远程 {remote_n} 包", local.packages.len());
        println!("比对结果：{}", plan.summary());
        log::info(format!("CLI 比对结果：{}", plan.summary()));
        if json_out {
            match serde_json::to_string_pretty(plan) {
                Ok(s) => println!("{s}"),
                Err(e) => println!("JSON 序列化失败：{e}"),
            }
        } else {
            for c in &plan.changes {
                if matches!(c.kind, updater::Kind::Same) {
                    continue;
                }
                println!(
                    "  [{}] {}  {} → {}{}",
                    c.kind.label(),
                    c.name,
                    if c.local_version.is_empty() {
                        "—"
                    } else {
                        c.local_version.as_str()
                    },
                    if c.remote_version.is_empty() {
                        "—"
                    } else {
                        c.remote_version.as_str()
                    },
                    // FR-13.12：附加源补进来的包标出出处
                    match origins.get(&c.id) {
                        Some(h) => format!("   〔来源 {h}〕"),
                        None => String::new(),
                    }
                );
                for p in &c.programs {
                    if p.action == updater::ProgAction::Unchanged {
                        continue;
                    }
                    println!(
                        "      · {:<26} {:<12} ({})",
                        p.exe,
                        p.action.label(),
                        p.source
                    );
                }
            }
        }
        if plan.has_work() { 2 } else { 0 }
    };

    match source::refresh_multi(root, url, &extras, token.as_deref(), 20_000) {
        Ok(r) => {
            println!("{}", r.note);
            for s in &r.notes {
                println!("{s}");
            }
            log::info(format!("CLI 检查更新：{}（{url}）", r.note));
            if !r.meta.etag.is_empty() {
                println!("ETag：{}", r.meta.etag);
            }
            let mut plan = updater::diff(&local, &r.catalog);
            // FR-08.11：订阅源覆盖不到的直链包，按官网地址探测后补进同一份计划
            let (added, baselines, skipped) = direct::augment(&mut plan, &local, 12_000);
            let based = baselines.len();
            if added + based + skipped > 0 {
                println!("直链包：{added} 个有更新 / {based} 个记录基线 / {skipped} 个无法探测");
            }
            save_direct_baselines(root, &local, &baselines);
            let stopped = updater::split_stopped_changes(&mut plan, &local.packages);
            print_stopped(&stopped);
            print_plan(&plan, r.catalog.packages.len(), &r.origins)
        }
        Err(e) => {
            // FR-08.11：订阅源挂了不该连累直链包——它们走各自官网地址，与源无关
            let mut plan = updater::Plan::default();
            let (added, baselines, skipped) = direct::augment(&mut plan, &local, 12_000);
            let based = baselines.len();
            let direct_n = local
                .packages
                .iter()
                .filter(|p| direct::source_of(p).is_some())
                .count();
            // 有直链包就照样给结论：源失败不代表这些包没法检查
            if direct_n > 0 && skipped < direct_n {
                println!("源没拉到：{e}");
                println!(
                    "已单独探测直链包：{added} 个有更新 / {based} 个记录基线 / {skipped} 个无法探测"
                );
                save_direct_baselines(root, &local, &baselines);
                log::warn(format!("CLI 检查更新：源失败（{e}），改用直链探测"));
                let stopped = updater::split_stopped_changes(&mut plan, &local.packages);
                print_stopped(&stopped);
                return print_plan(&plan, 0, &std::collections::HashMap::new());
            }
            let _ = (added, based);
            log::warn(format!("CLI 检查更新失败：{e}"));
            println!("失败：{e}");
            // 私有库 + 没配 PAT：GitHub 对无权访问的资源统一回 404（不暴露"存在但无权限"），
            // 单看 404 没法判断该做什么，这里补状态影响面与下一步。
            if e.contains("404") && token.is_none() {
                println!(
                    "说明：这是私有库，未配置 PAT 时 GitHub 一律回 404。当前用的是本地清单：\
                     {} 个包 / {} 个分类 —— 浏览、启动、导入都正常，只有检查更新用不了。",
                    local.packages.len(),
                    local.categories.len()
                );
                println!(
                    "下一步：--set-token <PAT>（Fine-grained，只勾 Contents: Read-only）后重跑，\
                     或者把仓库改成公开。"
                );
            }
            1
        }
    }
}

/// `--apply-update`：拉源 → 比对 → 下载替换 → 回写清单。
///
/// 只处理 `github` / `bundle` 两类来源：`none`、本地孤本、以及"源里新出现但本地还没有"的包
/// 一律不动（Q14「新条目只提示不自动下载」）。
/// 退出码：0 = 全部成功；1 = 有失败；3 = 没有任何可更新的包。
fn run_apply_update(
    root: &std::path::Path,
    url: &str,
    only: Option<&str>,
    force: bool,
    max_mb: u32,
) -> i32 {
    let limit: u64 = if max_mb == 0 {
        512u64 << 20
    } else {
        (max_mb as u64) << 20
    };
    let (mut local, origin, warn) = model::Catalog::load(root);
    // FR-08.4：下载镜像列表来自设置（`--apply-update` 与界面共用同一份配置）
    let mirrors = settings::Settings::load(root).mirrors;
    println!("根目录：{}", root.display());
    println!(
        "本地清单：{} 包（{}）",
        local.packages.len(),
        match origin {
            model::Origin::Local => "data/catalog.json",
            model::Origin::SourcePreview => "源预览（docs 目录里的 appsource.json）",
            model::Origin::Bench(_) => "压测数据",
            model::Origin::Empty => "空",
        }
    );
    if let Some(w) = &warn {
        println!("注意：{w}");
    }
    if matches!(origin, model::Origin::SourcePreview | model::Origin::Empty) {
        println!("失败：还没有落地的清单（data/catalog.json 不存在），先建库再应用更新");
        return 1;
    }

    // v1.94.0：--only 指定的包若勾选「停止升级」，在任何联网拉源 / 直链探测 / 下载
    // 之前直接跳过（--force 也不绕过；即使订阅源拉取失败，这条拦截也照常生效）。
    if let Some(id) = only {
        let stopped_one = local
            .packages
            .iter()
            .find(|p| p.id == id)
            .is_some_and(|p| p.stop_update());
        if stopped_one {
            println!("「{id}」已设置停止升级，已跳过；如需更新请先在编辑软件包中取消勾选。");
            return 3;
        }
    }

    let token = cred::load_token(root);
    if let Some(t) = &token {
        println!("凭据：已加载（{}）", cred::mask(t));
    } else {
        println!("凭据：未配置（私有库会 404；可用 --set-token 保存）");
    }
    println!("源地址：{url}");

    let remote = match source::refresh(root, url, token.as_deref(), 20_000) {
        Ok(r) => {
            println!("{}", r.note);
            r.catalog
        }
        Err(e) => {
            // FR-08.11：指定的包若是直链来源，它本来就与订阅源无关，继续更新
            let direct_only = only
                .and_then(|id| local.packages.iter().find(|p| p.id == id))
                .map(|p| direct::source_of(p).is_some())
                .unwrap_or(false);
            if direct_only {
                println!(
                    "源没拉到：{e}（「{}」是直链来源，与源无关，继续）",
                    only.unwrap_or("")
                );
                model::Catalog::empty_with_categories()
            } else {
                println!("失败：{e}");
                return 1;
            }
        }
    };
    let mut plan = updater::diff(&local, &remote);
    // FR-08.11：直链包不在订阅源里，单独探测后并进同一份计划（`--only` 不受此影响）
    let (_, _, skipped_direct) = direct::augment(&mut plan, &local, 12_000);
    if skipped_direct > 0 {
        println!("直链包：{skipped_direct} 个无法探测（网络或服务器不支持 HEAD）");
    }
    // v1.94.0：批量应用时剔除停止升级的包（--only 已在上面单独拦截，避免无关汇总）
    if only.is_none() {
        let stopped = updater::split_stopped_changes(&mut plan, &local.packages);
        print_stopped(&stopped);
    }
    println!("比对结果：{}", plan.summary());

    // FR-13.6 ③：分类结构随源更新（与界面路径同一套合并规则）
    let cat_notes = model::Catalog::merge_categories(&mut local.categories, &remote.categories);
    for n in &cat_notes {
        println!("分类：{n}");
    }

    // ---- 选目标
    let mut targets: Vec<String> = Vec::new();
    let mut skipped_new: Vec<String> = Vec::new();
    if let Some(id) = only {
        if !local.packages.iter().any(|p| p.id == id) {
            println!("失败：清单里没有「{id}」");
            return 1;
        }
        targets.push(id.to_string());
    } else {
        for c in &plan.changes {
            match c.kind {
                updater::Kind::Update => {
                    if tokio_free(c) {
                        targets.push(c.id.clone());
                    }
                }
                updater::Kind::New => {
                    skipped_new.push(format!("{}（{}）", c.name, c.remote_version))
                }
                _ => {}
            }
        }
    }

    // ---- 先用远程定义刷新本地（上游可能搬迁仓库、改资产规则、改文案）。
    //      必须先于下载：install 读的是本地清单里的 package_source，仓库搬了就会拉错地方。
    //      merge 不动版本号，所以下面 install 的"本地是否旧"判断仍然有效。
    let mut added: std::collections::HashMap<String, Vec<String>> = Default::default();
    for rp in &remote.packages {
        if let Some(lp) = local.packages.iter_mut().find(|p| p.id == rp.id) {
            let a = install::merge_pkg_meta(lp, rp);
            if !a.is_empty() {
                added.insert(rp.id.clone(), a);
            }
        }
    }

    if targets.is_empty() {
        println!("没有可更新的包（Q14：源里新出现的条目只提示、不自动下载）");
        if !skipped_new.is_empty() {
            println!("可新增但未下载：{}", skipped_new.join("；"));
        }
        return 3;
    }
    println!("本次更新 {} 个包：{}", targets.len(), targets.join(", "));
    log::info(format!(
        "CLI 应用更新开始：{} 个包（{}）",
        targets.len(),
        targets.join(", ")
    ));

    // ---- 逐个执行
    let mut ok = 0usize;
    let mut fail = 0usize;
    for id in &targets {
        println!("\n== {id}");
        let mut report = |s: &str| println!("  · {s}");
        // v1.47：命令行更新没指定就按"不保留旧版"，包级 keep_old 优先
        let keep_old = local
            .packages
            .iter()
            .find(|p| &p.id == id)
            .and_then(|p| p.extra.get("keep_old").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        match install::update_package(
            root,
            &mut local,
            id,
            token.as_deref(),
            force,
            limit,
            &mirrors,
            false,
            // CLI 不需要暂停 / 取消，也不画进度条
            net::Halt::none(),
            &mut |_, _| {},
            true,
            keep_old,
            &mut report,
        ) {
            Ok(o) => {
                log::info(format!(
                    "更新 {id}：[{}] {} → {}：{}",
                    o.status.label(),
                    o.from,
                    o.to,
                    o.message
                ));
                println!(
                    "  → [{}] {} → {}：{}",
                    o.status.label(),
                    if o.from.is_empty() { "—" } else { &o.from },
                    if o.to.is_empty() { "—" } else { &o.to },
                    o.message
                );
                if !o.replaced.is_empty() {
                    println!("     已替换：{}", o.replaced.join(", "));
                }
                if !o.kept.is_empty() {
                    println!("     已保留：{}", o.kept.join("；"));
                }
                if let Some(b) = &o.backup {
                    println!("     旧版备份：{}", b.display());
                }
                ok += 1;
            }
            Err(e) => {
                println!("  x {e}");
                fail += 1;
            }
        }
    }

    // ---- 元信息收尾：清掉远程新增但磁盘上没有的幽灵条目，然后回写
    if ok > 0 {
        for (id, list) in &added {
            let ghosts = install::drop_ghost_programs(&mut local, root, id, list);
            if !ghosts.is_empty() {
                println!("清单清理：{id} 移除无文件条目 {}", ghosts.join(", "));
            }
        }
    }
    // 分类合并（FR-13.6 ③）也要落盘：哪怕这次没有任何包被替换
    if ok > 0 || !cat_notes.is_empty() {
        match local.save(root) {
            Ok(p) => println!("\n清单已回写：{}", p.display()),
            Err(e) => {
                println!("\n清单回写失败：{e}");
                fail += 1;
            }
        }
    }

    println!("\n结果：成功 {ok}，失败 {fail}");
    log::info(format!("CLI 应用更新结束：成功 {ok}，失败 {fail}"));
    if fail > 0 { 1 } else { 0 }
}

/// 目标包是否真的要动：没有 github/bundle 程序的包跳过（避免白下载）
fn tokio_free(c: &updater::PkgChange) -> bool {
    c.programs.iter().any(|p| {
        let s = p.source.as_str();
        s != "none" && !s.is_empty()
    })
}

/// 中文字体从系统加载，不内置（见需求文档 NFR-13 / Q9）
///
/// 默认用微软雅黑（最接近参考界面观感，但字体文件 18.8 MB，常驻内存多约 19 MB）；
/// `--cjk-font deng` 可切回等线（4.4 MB，内存多约 15 MB），供内存敏感场景使用。
fn install_cjk_font(ctx: &egui::Context, prefer: &Option<String>) {
    let yahei = [r"C:\Windows\Fonts\msyh.ttc", r"C:\Windows\Fonts\msyhbd.ttc"];
    let deng = [r"C:\Windows\Fonts\Deng.ttf"];
    let hei = [r"C:\Windows\Fonts\simhei.ttf"];
    let tail = [r"C:\Windows\Fonts\simsun.ttc"];

    let mut candidates: Vec<&str> = Vec::new();
    match prefer.as_deref() {
        Some("deng") | Some("等线") => {
            candidates.extend(deng);
            candidates.extend(yahei);
        }
        Some("hei") | Some("黑体") => {
            candidates.extend(hei);
            candidates.extend(yahei);
        }
        _ => {
            candidates.extend(yahei);
            candidates.extend(deng);
            candidates.extend(hei);
        }
    }
    candidates.extend(tail);

    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            let mut fonts = egui::FontDefinitions::default();
            fonts.font_data.insert(
                "cjk".to_owned(),
                Arc::new(egui::FontData::from_owned(bytes)),
            );
            for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
                fonts
                    .families
                    .entry(family)
                    .or_default()
                    .insert(0, "cjk".to_owned());
            }
            ctx.set_fonts(fonts);
            crate::log::info(format!("已加载中文字体：{path}"));
            return;
        }
    }
    crate::log::warn("未找到系统中文字体，界面中文将显示为方块");
}

#[cfg(test)]
mod tests {
    //! 回归：所有输入框的复制/粘贴都由 egui + egui-winit 原生处理（v1.26 起）。
    //! 这里只锁住「框架会接受 Paste 事件」这一环——程序里不再有任何自写的剪贴板代码，
    //! 所以只要 eframe 的 clipboard 特性还在，Ctrl+C/V/X/A 就一直是可用的。
    use eframe::egui;

    fn raw() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn text_edit_pastes_from_framework_event() {
        let ctx = egui::Context::default();
        let id = egui::Id::unique("paste-regression");
        let mut text = String::new();
        // 第 1 帧：建立控件并让它拿到焦点（egui 0.38 的 run_ui 直接给 &mut Ui）
        // 注意：FullOutput 里的 textures_delta 必须显式处理（epaint 0.38 在 Drop 时断言未应用的 delta），
        // 测试里没有真实渲染后端，直接 clear 掉即可。
        let mut out = ctx.run_ui(raw(), |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(id))
                .request_focus();
        });
        out.textures_delta.clear();
        // 第 2 帧：注入框架层的 Paste 事件（egui-winit 把 Ctrl+V 翻成的就是它）
        let mut paste = raw();
        paste.events.push(egui::Event::Paste(
            "https://github.com/owner/repo".to_owned(),
        ));
        let mut out2 = ctx.run_ui(paste, |ui| {
            ui.add(egui::TextEdit::singleline(&mut text).id(id));
        });
        out2.textures_delta.clear();
        assert_eq!(text, "https://github.com/owner/repo");
    }
}
