//! 界面：首页（硬件信息）+ 软件库（左侧分类 + 右侧四视图）。
//! 适配 egui/eframe 0.38 的 ui-first API：面板统一以 `ui` 为根。

use crate::ghimport;
use crate::icon;
use crate::model::{self, Catalog, Extra, Origin, Package, Program};
use crate::resume;
use crate::settings::{Settings, Sort, View};
use crate::sysinfo;
use crate::theme;
use crate::updater::{self, Plan};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Rect, Sense, Stroke, Vec2};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// v1.84：界面按窗口拆文件，这里只留子模块声明。
/// `app/dl.rs`：下载中心面板（`dl_center`，原 1269 行）。
mod confirm;
mod dl;
/// v1.90：软件保存目录迁移（统计 / 拷贝 / 切换 / 清理 + 断点续做）。
mod migrate_ui;
/// `app/settings_window.rs`：设置窗口（`settings_window`，原 1047 行）。
mod settings_window;

/// 图标显示边长（逻辑点），各视图的档位
const ICON_SMALL_VIEW: f32 = 40.0;
const ICON_ROW_DETAIL: f32 = 24.0;

/// FR-14.7：删除后的撤销窗口（秒）
const UNDO_SECS: f32 = 10.0;

/// v1.31：详情页"其他版本"清单的会话内缓存有效期（秒）。
/// GitHub 匿名 API 60 次/小时，来回点几个包就能耗完，缓存把这类请求挡在门外。
const VAR_CACHE_TTL: u64 = 600;

/// v1.43：GitHub star 数的会话内缓存。star 变化很慢，半小时一次足够；
/// 失败（限流 / 断网）只压 5 分钟，别让"刚好限流一下"把一次会话都废掉。
const STARS_TTL_OK: u64 = 1800;
const STARS_TTL_ERR: u64 = 300;

/// v1.43：详情页那枚 ★ 的状态
#[derive(Debug, Clone)]
enum StarsState {
    Loading,
    Ok(u64),
    Err(String),
}

/// FR-05.21 详情面板：右侧抽屉，宽度可拖。
struct Detail {
    pkg_id: String,
    /// L2 源内完整说明
    l2: L2,
    /// v1.84：`l2` 每换一次就 +1。说明区的分页缓存拿它做失效判定——
    /// 比每帧比对全文便宜，也不会漏掉「同样长度、只有中间几行改了」的更新。
    l2_serial: u64,
    /// v1.38：L2 正文当前最多画多少行。默认 `L2_PREVIEW_LINES`，「继续查看」每次补
    /// `L2_MORE_LINES` 行，收起时折回首屏；`usize::MAX` = 不设限（`--show-doc` 截图用）
    l2_shown: usize,
    /// v1.36：包目录里已经存了一份说明（`_udisk-readme.md`）。Idle 态据此提示
    /// "点开秒开"，也让用户知道现在展开不会白等网络。
    l2_local: bool,
    /// v1.36：说明区的一行附注——上游没拉到时写"显示的是本地那份"，就画在正文上方。
    /// 单独存一份而不是只写状态栏：状态栏会被"其他版本"等其它异步结果盖掉。
    l2_note: Option<String>,
    /// v1.47：说明被手动收起（折回折叠态）。正文仍留在 `l2` 里，再展开秒开、不联网；
    /// v1.38 的"收起"只把行数折回首屏，短文档等于没反应，用户报的就是这个。
    l2_hidden: bool,
    /// L3 我的笔记（`_udisk.md`）
    note: Note,
    /// v1.30：其他版本 / 其他平台的可下载清单
    vars: Vars,
    /// v1.49：`Vars::Loading` 的起点。弱网时"读取中…"可能一挂十几秒，
    /// 界面据此显示已等多少秒，并在超过 `vars_slow_hint` 时给出提示与重试入口。
    vars_t0: Option<std::time::Instant>,
}

/// v1.84：换说明正文的唯一入口——顺手把 `l2_serial` 推进一格。
///
/// 说明区的分页缓存（`App::l2_page`）靠这个序号判失效：序号变了必然重建，
/// 不用逐帧比对全文，也不会因为「长度一样、只有中间几行改了」而拿旧正文糊弄用户。
fn set_l2(d: &mut Detail, l2: L2) {
    d.l2_serial = d.l2_serial.wrapping_add(1);
    d.l2 = l2;
}

/// v1.35：README 首屏最多渲染的行数。
///
/// 详情抽屉是 egui 的立即模式，每帧都要重排所有 label；上下行的 README（几千行）
/// 全画出来会让滚动明显掉帧。"先看前 N 行 + 手动展开全文"兼顾首屏速度和完整性，
/// 300 行≈6000 汉字，实测已覆盖普通项目 README 的绝大部分有用内容。
const L2_PREVIEW_LINES: usize = 300;

/// v1.38：说明「继续查看」每次再补的行数。
///
/// v1.35 的做法是"前 300 行 / 一次性全文"两档，README 上几千行时一点就把整份画出来，
/// egui 立即模式每帧重排全部 label，滚动直接掉帧、抽屉像卡死。改成分页补行：
/// 400 行≈8000 汉字，一次点一下就到了，也不会把界面顶爆。
const L2_MORE_LINES: usize = 400;

/// v1.38：说明区的两个动作——继续补行 / 收起回首屏
#[derive(Clone, Copy, PartialEq)]
enum L2Act {
    More,
    Collapse,
}

/// v1.30 其他版本列表的加载状态（FR-08.17）
enum Vars {
    /// 还没点"获取版本列表"
    Idle,
    Loading,
    Ok(Vec<crate::variants::Variant>),
    Err(String),
}

/// v1.35：L2 拉取线程的返回——`(正文, 来源标注)`；标注是挑中的 README 文件名
type DocResult = Result<(String, String), String>;

/// L2 说明的加载状态
enum L2 {
    /// 还没点"加载"
    Idle,
    Loading,
    /// 正文 + 来源标注（"缓存 12-21 09:10" / "上游最新"）
    Ok(String, String),
    Err(String),
}

/// L3 笔记状态
enum Note {
    Missing,
    Ok(String),
    Err(String),
}

/// FR-14.3 / FR-14.1：包编辑器（新建与编辑共用一张表单）
struct Editor {
    /// `Some(id)` = 编辑已有包（用 id 定位，重建分类/排序也不会错位）；`None` = 新建
    id: Option<String>,
    name: String,
    desc: String,
    ver: String,
    tags: String,
    cat: String,
    /// 新建时可选：先把这一个 exe 复制进包目录
    exe: String,
    /// 包内程序（FR-06.2 / FR-06.3 / FR-14.4 都在这里编）
    programs: Vec<ProgDraft>,
    /// FR-04.6 引用模式：勾上后不复制文件，只记下外部目录
    ref_mode: bool,
    /// v1.47：更新这个包时是否保留旧版本（落到 extra.keep_old，优先于全局设置）
    keep_old: bool,
    /// v1.94.0：停止升级（落到 extra.stop_update）：勾选后所有检查更新入口跳过此包
    stop_update: bool,
    /// 引用模式下的外部目录（绝对路径）
    ref_path: String,
    /// v1.25 一键导入：粘在这里的 GitHub 项目地址
    gh_url: String,
    pos: Option<egui::Pos2>,
    err: String,
}

/// 编辑器里的一条程序草稿：exe 路径、启动参数、工作目录、提权、来源
#[derive(Clone)]
struct ProgDraft {
    id: String,
    name: String,
    exe: String,
    args: String,
    workdir: String,
    admin: bool,
    default: bool,
    /// `github` / `bundle` / `manual` / `none`
    src_type: String,
    /// type=github 时的 `owner/name`
    src_repo: String,
    /// type=direct 时的第三方直链地址（source.url）
    src_url: String,
    /// manual/none 时必须写一句来源说明
    src_note: String,
}

impl ProgDraft {
    fn from_program(p: &Program) -> ProgDraft {
        let src = p.extra.get("source");
        let get = |k: &str| {
            src.and_then(|v| v.get(k))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        ProgDraft {
            id: p.id.clone(),
            name: p.name.clone(),
            exe: p.exe.clone(),
            args: p
                .extra
                .get("args")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            workdir: p
                .extra
                .get("workdir")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            admin: p.run_as_admin,
            default: p.default,
            src_type: {
                let t = get("type");
                if t.is_empty() { "none".to_string() } else { t }
            },
            src_repo: get("repo"),
            src_url: get("url"),
            src_note: get("reason"),
        }
    }

    fn blank() -> ProgDraft {
        ProgDraft {
            id: String::new(),
            name: String::new(),
            exe: String::new(),
            args: String::new(),
            workdir: String::new(),
            admin: false,
            default: false,
            src_type: "none".to_string(),
            src_repo: String::new(),
            src_url: String::new(),
            src_note: String::new(),
        }
    }

    fn from_exe(rel: &str) -> ProgDraft {
        let mut d = ProgDraft::blank();
        d.exe = rel.to_string();
        let stem = std::path::Path::new(rel)
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        d.name = stem;
        d.id = format!("prog-{}", norm_exe(rel).replace(['/', ' '], "-"));
        d
    }
}

/// 一次可撤销的删除事务（v1.17）。只活在当前会话里，会话结束仍可从 `data/.trash/` 还原。
struct Undo {
    at: Instant,
    /// 被删掉的包（含它原来的下标，撤销时插回原位）
    pkg: Package,
    idx: usize,
    /// 包目录原始位置
    from: PathBuf,
    /// 回收站里的位置；`meta_only` 为真时无意义
    to: PathBuf,
    /// 只清了元数据，文件原地没动
    meta_only: bool,
    /// v1.31：一起挪走的变体目录（原位置, 回收站位置）
    extras: Vec<(PathBuf, PathBuf)>,
}

/// FR-09.4（v1.32）：与另一块 U 盘清单对比的面板状态
struct CmpPanel {
    /// 对方路径（U 盘根目录，或直接指向 catalog.json）
    path: String,
    state: CmpState,
    /// 对方清单的显示名（目录名）
    label: String,
    /// 拖动后的左上角（记住）
    pos: Option<egui::Pos2>,
}

enum CmpState {
    Idle,
    Ok(crate::compare::Diff),
    Err(String),
}

impl CmpPanel {
    fn new() -> Self {
        CmpPanel {
            path: String::new(),
            state: CmpState::Idle,
            label: String::new(),
            pos: None,
        }
    }
}

// v1.50：没有「首页 / 软件库」两页了。启动恒落在「全部软件」（`cat = None`），
// 硬件信息是侧栏最上面的固定项（`cat = ~hw`），所在位置只由 `cat` 表达，
// 不再另存一个 page 状态——两套状态同步是以前"点了没反应"的根源。

/// 一次性启动参数（命令行 + 偏好）
pub struct LaunchArgs {
    /// v1.90 自测用：--migrate-now DIR 启动即迁移到该目录（跳过确认，验证崩溃续做）
    pub migrate_now: Option<PathBuf>,
    /// v1.90 自测用：--migrate-ask DIR 走到确认弹窗前停住（截图核验耗时/确认文案）
    pub migrate_ask: Option<PathBuf>,
    /// 假装更新进行中：>0 时预置一个 N 包的假进度（截图/自测，不写盘）
    pub fake_apply: usize,
    /// 假装"检查完发现有 N 个包可更新"（截图/自测用，不联网、不写盘）
    pub fake_upd: usize,
    /// v1.45：启动即打开「软件库更新」面板（截图用）
    pub show_lib: bool,
    /// v1.45：假装软件库更新已检查完、有 N 个包可升级（截图/自测用）
    pub fake_lib: usize,
    /// v1.45：假装"同时有 N 条下载在跑"（截图/自测用，不联网、不写盘）
    pub fake_queue: usize,
    /// v1.46：造几条「失败」的下载卡片（截图核验重试按钮用）
    pub fake_fail: usize,
    pub root: PathBuf,
    pub bench: usize,
    pub t0: Instant,
    pub shot: Option<PathBuf>,
    pub imports: Vec<PathBuf>,
    pub view: Option<View>,
    pub icon_size: Option<u32>,
    /// v1.50：启动即停在侧栏的「硬件信息」页（原 `--page home`）
    pub hw_start: bool,
    /// 远程源地址（默认 GitHub 私有库 contents API）
    pub source_url: String,
    /// 启动即打开更新面板（文档截图用）
    pub show_update: bool,
    /// 启动即打开设置面板（文档截图用）
    pub show_settings: bool,
    /// 启动即打开包编辑器：`Some("")` = 新建，`Some(id)` = 编辑该包（文档截图用）
    pub show_editor: Option<String>,
    /// v1.55：启动即打开「下载清单」（截图 / 自测用，会真查一次 GitHub）
    pub show_pick: Option<String>,
    /// v1.60：启动即跑一次网络孤版拉取（截图 / 自测用，会真联网下整包）
    pub net_demo: Option<String>,
    /// 启动即打开详情抽屉（截图 / 命令行用）
    pub show_detail: Option<String>,
    /// v1.36：配合 `show_detail`，启动即把完整说明展开（截图核验渲染与标注用）
    pub show_doc: bool,
    /// v1.47：配合 `show_detail`，启动即把完整说明置为"已收起"（截图核验收起态用）
    pub doc_hidden: bool,
    /// v1.47b：截图用——打开设置面板后把滚动区初始偏移设成这么多像素
    pub set_scroll: Option<f32>,
    /// 启动即切到虚拟视图：`fav` / `recent`（截图 / 自测）
    pub show_view: Option<String>,
    /// v1.32：启动即打开「与另一块 U 盘对比」面板并对比该目录（截图 / 自测）
    pub show_compare: Option<String>,
    /// `--shot` 在第几帧截图（默认 6；等网络结果时可调大）
    pub shot_frame: u32,
    /// `--dpi`：本次运行的缩放覆盖（与设置里的界面字号相乘）
    pub dpi: Option<f32>,
    /// v1.25：假导入进度百分比（截图/自测用，不联网不写盘）
    pub fake_dl: u8,
    /// v1.69：把 `--fake-dl` 那条假导入直接摆成"已完成并登记"，用来目检完成态卡片
    pub fake_done: bool,
    /// v1.69：`--fake-queue` 的假任务在 N 毫秒后自动收尾，用来验收"下完自动收起下载中心"
    pub fake_ms: u64,
    /// v1.58：假"软件库更新"任务进度百分比（截图/自测用，验证下载中心进度条，不联网不写盘）
    pub fake_updjob: u8,
    /// v1.59：假"一批更新任务"（3 条：在跑/暂停/总量未知，截图用来看批量总进度与逐项按钮）
    pub fake_updbatch: bool,
    /// v1.25：启动即打开下载进度窗口（截图/自测用）
    pub show_dl: bool,
    /// v1.84：`--stats` 每秒打帧率/帧耗时/重绘请求分档（查空闲占用用）
    pub stats: bool,
    /// --bench 时不写 settings.json，避免污染真实偏好
    pub persist_prefs: bool,
}

/// v1.84：「刷新」后台重扫的回传包——每包新体积 + 两个计数（改了体积的、目录不见的）。
///
/// 单独起个名字而不是裸元组：通道两头都要写这三个字段，裸 `(Vec<(String,u64)>, usize, usize)`
/// 既难读也过不了 clippy 的 `type_complexity`。
struct RescanMsg {
    sizes: Vec<(String, u64)>,
    resized: usize,
    missing: usize,
}

pub struct App {
    root: PathBuf,
    catalog: Catalog,
    origin: Origin,
    hw: sysinfo::Snapshot,
    /// v1.91：apps 目录总字节（先读 data/apps_size.json 缓存秒显，后台重算后覆盖）
    apps_total: Option<u64>,
    /// v1.91：在途的 apps 总大小扫描结果通道
    apps_total_rx: Option<std::sync::mpsc::Receiver<u64>>,
    /// v1.91：上次扫描完成时刻（调试 / 防抖用）
    apps_total_at: Option<Instant>,
    /// v1.91：下一次自动扫描的最早时刻（启动延迟 / 事件防抖）；None = 不安排
    apps_total_next: Option<Instant>,
    /// v1.91：扫描期间又发生增删改，完成后需补扫一次
    apps_total_dirty: bool,
    /// v1.91：当前识别到的 apps 根路径（变化时重新认盘型、重载缓存、重新排程）
    apps_root_seen: Option<PathBuf>,
    /// v1.91：apps 根所在盘是否可移动（U 盘 / USB 移动硬盘）；None = 尚未识别
    apps_removable: Option<bool>,
    /// v1.91：apps 根盘符（与数据盘不同时状态栏加后缀）
    apps_letter: Option<char>,
    /// v1.84：「刷新」时后台重扫每包体积的结果通道（`(id → 字节), 变化数, 缺目录数`）
    rescan_rx: Option<std::sync::mpsc::Receiver<RescanMsg>>,
    /// v1.90.1：启动后静默核对一次各包体积的最早执行时刻（None = 已完成 / 无需执行）
    startup_rescan_at: Option<Instant>,
    /// v1.90.1：当前这轮 rescan 是否为启动静默核对（true = 不弹 Toast、不覆盖状态栏）
    rescan_silent: bool,
    /// v1.88：批量「把简介刷成 GitHub 仓库 About」的后台任务（见 `start_desc_sync`）
    desc_sync: Option<DescSync>,
    /// v1.88：本会话里已经自动补过简介的包（同一个包别反复联网）
    desc_asked: std::collections::HashSet<String>,
    /// v1.88：本轮要发起的简介同步（`true` = 全部包，`Some(id)` = 只这一个）。
    ///
    /// 走标记而不是就地起线程：触发点多在 `poll_lib` / `detail_body` 的借用区里，
    /// 统一在 `ui()` 收尾前落地，借用关系最简单。
    desc_want_all: bool,
    desc_want_one: Option<String>,
    /// v1.84：详情说明区的分页缓存：`(包 id, 显示行数, 正文指纹, 总行数, 截好的正文)`。
    ///
    /// 以前每帧都在做 `lines().count()` + `collect::<Vec<_>>().join()`，40 KB 的
    /// README 就是每帧一次全文扫描加一次 40 KB 拷贝；现在只在包/行数/正文变化时重建。
    l2_page: Option<(String, usize, u64, usize, String)>,
    /// v1.84：`--stats` 的帧率/重绘统计（None = 没开，零开销）
    stats: Option<crate::stats::Stats>,
    cat: Option<String>,
    search: String,
    visible: Vec<usize>,
    /// 当前选中（`visible` 里的包下标，非 `catalog.packages` 下标）
    sel: Option<usize>,
    status: String,
    /// 详情面板里的短提示（文案 + 出现时刻），3 秒后自动消失。
    /// 打开目录 / 定位程序 / 来源页这类"动作成功但界面无变化"的按钮靠它给反馈。
    toast: Option<(String, Instant)>,
    /// 包序号 + 提取边长 → 图标纹理；`Some(None)` 表示已尝试且失败，不再重试
    icons: HashMap<(usize, u32), Option<egui::TextureHandle>>,
    prefs: Settings,
    persist_prefs: bool,
    /// 上一帧记录的窗口几何，用于变化时落盘
    geom: (f32, f32, f32, f32),
    /// `--shot`：截图落盘后自动退出（文档留档）
    shot: Option<PathBuf>,
    shot_fired: bool,
    t0: Instant,
    frames: u32,
    /// v1.88：标题栏上一次报出去的包数（变了才重发 `ViewportCommand::Title`）
    title_n: Option<usize>,
    printed: bool,
    // ---- M3：远程源 / 检查更新
    /// 远程源地址
    source_url: String,
    /// v1.54：设置里编辑中的网络软件源 URL（必须「验证并保存」通过才写进 `prefs` / 生效值）
    src_draft: String,
    /// v1.54：软件源区的提示（`true`=成功绿字 / `false`=失败红字）
    src_msg: Option<(bool, String)>,
    /// v1.54：「验证并保存」的后台通道（只探测、不写缓存）
    verify_rx: Option<std::sync::mpsc::Receiver<Result<(usize, usize), String>>>,
    /// v1.54：验证通过、待落盘的 URL（`Some` 时 `poll_verify` 会写配置）
    verify_save: Option<String>,
    /// 后台拉取状态
    upd: UpdState,
    /// 后台线程结果通道
    upd_rx: Option<UpdRx>,
    /// v1.52 迁移：从云端拉"软件包清单"（appsource.json）的后台通道。
    /// 与 `upd_rx` 分开——那条路要算 diff 并弹变更面板，这条路只做**登记**
    /// （换新电脑时把清单里的条目一次性搬进来），语义与结果都不同。
    list_rx: Option<std::sync::mpsc::Receiver<Result<(crate::model::Catalog, String), String>>>,
    /// v1.52 迁移：清单里有、本地缺文件的包，按 id 排队补下载（串行，一次一个）。
    fill_q: std::collections::VecDeque<String>,
    /// 当前正在补下载的那一个：(包 id, 结果通道, 进度共享量)
    fill_rx: Option<FillJob>,
    /// 补下载进度（已完成 / 本轮总数），状态栏据此写"3/9"
    fill_done: usize,
    fill_total: usize,
    /// FR-08.2：下一次运行期定时检查的时刻（None = 不做定时检查）
    next_check: Option<Instant>,
    /// 变更面板是否展开
    show_upd: bool,
    /// v1.45：软件库更新面板（顶栏「软件库更新」）
    lib: Option<LibScan>,
    show_lib: bool,
    /// PAT 输入框（不写盘明文；保存时走 DPAPI）
    token_input: String,
    /// T4：应用更新的状态机
    apply: ApplyState,
    /// 应用更新的后台结果通道
    apply_rx: Option<std::sync::mpsc::Receiver<ApplyMsg>>,
    /// FR-08.8：本次更新的进度（暂停 / 取消 / 计数都走这里，跨线程共享）
    apply_prog: Option<std::sync::Arc<ApplyProg>>,
    /// FR-14.10：更新进行中被排队的写操作（更新结束后按序补做）
    queue: std::collections::VecDeque<WriteJob>,
    /// L2 说明的后台拉取：(pkg_id, 结果通道)。UI 线程不再为一次 HTTP 卡住
    /// v1.35：`(正文, 来源标注)`——标注是挑中的 README 文件名
    l2_rx: Option<(String, std::sync::mpsc::Receiver<DocResult>)>,
    /// `--shot` 触发帧号
    shot_frame: u32,
    /// 设置窗口是否打开（FR-10.1）
    show_settings: bool,
    show_editor: Option<String>,
    /// v1.55：启动即打开「下载清单」（一次性，取走即清）
    pick_demo: Option<String>,
    /// v1.60：启动即跑一次网络孤版拉取（一次性）
    net_demo: Option<String>,
    show_detail: Option<String>,
    /// v1.36：`--show-doc` 是否在打开详情后立刻展开完整说明
    show_doc: bool,
    doc_hidden: bool,
    set_scroll: Option<f32>,
    show_view: Option<String>,
    /// 本次运行是否已经尝试过静默更新（Q2/FR-08.14：一次运行只静默一轮，避免反复改写）
    auto_ran: bool,
    /// FR-08.16：失败重试只做一轮（attempts 上限 2，见 `retry_failed`）
    retry_ran: bool,
    /// FR-06.7：启动后最小化自身（一次性，发出后置回 false）
    minimize_pending: bool,
    /// 上一次下发给 egui 的主题（None = 还没同步过）；用于主题切换后重刷样式
    applied_dark: Option<bool>,
    /// 状态条上的"U 盘剩余空间条"：当前数据目录所在盘的容量（取不到为 None）
    disk: Option<sysinfo::DiskInfo>,
    /// 上次刷新盘容量的时刻（低频刷新，不每帧查 API）
    disk_at: Option<Instant>,
    /// FR-08.15：本次运行内刚被替换过的包 id，卡片上打"已更新"角标（重启即消失）
    just_updated: std::collections::HashSet<String>,
    /// 界面字号（整体缩放，1.0 = 设计基线）；设置面板改动即时生效
    zoom: f32,
    /// 设置面板的左上角（自绘 Area 用，拖动后记住）
    settings_pos: Option<egui::Pos2>,
    /// FR-09.4（v1.32）：跟另一块 U 盘做清单对比的面板
    cmp: Option<CmpPanel>,
    /// FR-13.12（v1.33）：附加源补进来的包 → 来源 host（更新面板上标注）
    src_origins: std::collections::HashMap<String, String>,
    /// v1.34：托盘图标（`None` = 没建起来或被关掉，功能自动降级为"没有托盘"）
    tray: Option<crate::tray::Tray>,
    /// v1.34：托盘初始化是否已尝试过（窗口建好后才挂得上，只试一次）
    tray_tried: bool,
    /// FR-14.7 撤销条：10 秒内可一键回滚最近一次删除
    undo: Option<Undo>,
    /// FR-03.1 分类编辑弹窗
    cat_edit: Option<CatEdit>,
    /// FR-14.3 包编辑器（新建 / 编辑）
    editor: Option<Editor>,
    /// FR-05.21 右侧详情抽屉
    detail: Option<Detail>,
    /// 详情抽屉宽度（拖动后记住，落 settings.extra）
    detail_width: f32,
    /// v1.38：点了「收起说明」后，下一帧把详情滚回顶部（说明开头就在那附近）
    doc_scroll_top: bool,
    /// `--dpi` 覆盖值：在时以它当缩放基准，与 zoom 相乘
    dpi_override: Option<f32>,
    /// FR-01.4：数据目录不可写（写保护 U 盘 / 光盘 / 只读挂载）时的只读模式
    readonly: bool,

    /// v1.30 一键导入：正在跑 / 刚跑完的后台任务（v1.45：可以同时跑好几条）
    dl: Vec<DlJob>,
    /// v1.25 下载详情窗口是否展开
    show_dl: bool,
    /// v1.69：下载中心"上一帧还有活干"的标记——只在有活干 → 全干完的边沿上自动关窗，
    /// 免得用户手动打开看历史记录时被立刻关掉
    dl_prev_active: usize,
    /// v1.69：已经排上的自动关窗时刻（`None` = 没排）
    dl_close_at: Option<Instant>,
    /// v1.69：`--fake-ms` 的假任务收尾时刻（调试用）
    fake_finish_at: Option<Instant>,
    /// v1.30：详情页"其他版本"列表的后台拉取（包 id + 结果通道）
    var_list_rx: VarListRx,
    /// v1.31：版本清单的会话内缓存（包 id → 清单 + 拉取时刻）。
    /// GitHub 匿名 API 每小时只给 60 次，来回点几个包就把配额吃完，
    /// 之后详情页只能看到限流错误——缓存 10 分钟能把这类无谓请求挡掉。
    var_cache: std::collections::HashMap<String, (Vec<crate::variants::Variant>, Instant)>,
    /// v1.30：其他版本的下载任务（与一键导入共用下载中心）。
    /// v1.45：这里也是多条并发（共享"同时下载数量"闸门）
    var: Vec<VarJob>,
    /// v1.45：软件库更新的下载任务（每包一条，同样吃并发闸门）
    upds: Vec<UpdJob>,
    /// v1.66：软件库更新的「批次」编号。每当一个更新在"没有任何更新在跑"的
    /// 状态下被提交，就推进一格；`batch_progress` 只统计当前这一批。
    /// 以前不分批，`upds` 里积着的已完成任务也算进分母，只更新 1 个包却显示
    /// 「4/5 包」。
    upd_batch: u64,
    /// v1.45：还没轮到槽位的变体 / 更新任务（导入那类走 `gh_queue`，因为它要落盘）
    pend: std::collections::VecDeque<Pend>,
    /// v1.45：任务自增 id（卡片上的"这一条"就是靠它定位，不靠下标）
    task_seq: u64,
    /// v1.37：顶栏"下载"按钮的位置（下载中心据此贴在它下方；每帧由 top_bar 登记）
    dl_btn_rect: Option<egui::Rect>,
    /// v1.40：任务栏 / 标题栏图标是否已显式装到窗口上（窗口句柄要等首帧才拿得到）
    icon_done: bool,
    /// v1.40：上次装图标时的 pixels_per_point；跨屏拖动改变 DPI 后按新档重画，避免系统缩放发虚
    icon_ppp: f32,
    /// v1.41：排队的 GitHub 一键导入。当前那条在跑时点"拉取并新建"就排这里，
    /// 一条结束自动接着起下一条——以前是直接拒绝，用户点了像"没反应"。
    /// v1.55：带上用户在下载清单里挑定的资产与包名后缀。
    gh_queue: std::collections::VecDeque<GhQueued>,
    /// v1.43：详情页的 GitHub star 数，按 **repo** 缓存（换包看同一个仓库不重复请求）
    stars: std::collections::HashMap<String, (StarsState, Instant)>,
    /// v1.43：正在跑的那一发 star 查询（repo + 结果通道），同一时刻只查一个
    stars_rx: Option<(String, std::sync::mpsc::Receiver<Result<u64, String>>)>,
    /// v1.55：新建软件包时的「下载清单」弹窗（挑版本用）
    pick: Option<PickState>,
    /// v1.55：清单探测的返回通道（查 release + 读说明）
    pick_rx: Option<std::sync::mpsc::Receiver<Result<PickProbe, String>>>,
    /// v1.56：每个仓库上次勾了哪几个版本（`data/picks.json`），下次打开清单先按它预勾
    picks: std::collections::BTreeMap<String, Vec<String>>,
    /// v1.56：Ctrl+F 请求的"把光标跳进查询框"，下一帧绘制到查询框时消费掉
    focus_search: bool,
    /// v1.56：程序自身更新（设置页「本程序」区）
    selfup: Option<SelfUp>,
    /// v1.56：自检／下载的后台通道
    selfup_rx: Option<std::sync::mpsc::Receiver<Result<crate::selfup::Info, String>>>,
    selfup_dl_rx: Option<std::sync::mpsc::Receiver<Result<PathBuf, String>>>,
    /// v1.83：右键「检测更新」锁定的单个包 id。后台检查回来后只对这一个包动手，
    /// 不波及清单里的其它包；一次性字段，取走即清。
    pending_check: Option<String>,
    /// v1.87：通用二次确认弹窗（删除 / 仅移出清单 / 迁移软件保存目录）
    confirm: Option<confirm::Confirm>,
    /// v1.90：软件保存目录迁移任务（进度窗 + 迁移期间锁界面 / 禁止关闭）
    migrate: Option<migrate_ui::MigrateJob>,
    /// v1.90：迁移前的体积与文件数统计（后台线程，量完才弹确认）
    mig_check: Option<migrate_ui::MigCheck>,
    /// v1.90：自测用——`--migrate-now DIR` 免确认直接迁移（正式交互里恒为 false）
    mig_auto: bool,
}

/// v1.56：程序自更新的界面状态。
///
/// 只做"查—下—换"三件事，状态也就三个：检查结论（`info`）、下载进度（`live`）、
/// 下载落点（`staged`）。三者都为空的 `SelfUp` 就是"还没查过"。
#[derive(Default)]
struct SelfUp {
    checking: bool,
    info: Option<crate::selfup::Info>,
    err: String,
    live: Option<std::sync::Arc<crate::selfup::Live>>,
    staged: Option<PathBuf>,
    /// 下载失败的文案（与检查失败分开显示，否则一刷新就互相冲掉）
    dl_err: String,
}

/// v1.56：设置面板「本程序」区的只读快照。
///
/// 面板那一大段是 `&mut self` 上的闭包，直接在里面借 `self.selfup` 会撞借用检查，
/// 所以每帧开头拷一份出来（`Live` 是 `Arc`，拷贝很轻）。
struct SuView {
    checking: bool,
    err: String,
    info: Option<crate::selfup::Info>,
    live: Option<std::sync::Arc<crate::selfup::Live>>,
    staged: Option<PathBuf>,
    dl_err: String,
}

impl SuView {
    fn of(s: &SelfUp) -> Self {
        SuView {
            checking: s.checking,
            err: s.err.clone(),
            info: s.info.clone(),
            live: s.live.clone(),
            staged: s.staged.clone(),
            dl_err: s.dl_err.clone(),
        }
    }
}

/// v1.55：探测到的一批候选（后台线程 → UI 线程的载荷）
struct PickProbe {
    tag: String,
    cands: Vec<ghimport::Cand>,
    rec: usize,
    why: String,
}

/// v1.55：新建软件包时的「下载清单」。
///
/// 需求来自一个具体坑：`komi-store` 同时给了 `.msi` 和 `-portable.zip`，
/// 老逻辑按"安装版优先"静默挑了 186 MB 的 msi，用户想要的却是便携版。
/// 所以这里把全部 Windows 资产摆出来让用户勾，至少一个，默认帮用户猜一个。
struct PickState {
    repo: String,
    cat: String,
    /// 还在查 release / 读说明
    busy: bool,
    err: String,
    tag: String,
    cands: Vec<ghimport::Cand>,
    checked: Vec<bool>,
    /// 默认勾选的那一项（画「推荐」角标用）
    rec: usize,
    /// 这次的勾选是沿用上次的记忆（不画「推荐」角标，改说"沿用上次勾选"）
    from_memo: bool,
    why: String,
}

/// v1.55：排队中的一条 GitHub 导入。
///
/// 与 v1.44 的 `(repo, cat)` 二元组相比多了 `asset`/`suffix`：用户在「下载清单」里
/// 挑的是**具体哪个资产**，排队落盘再读回来必须能还原这个选择，不能又回到自动挑。
#[derive(Debug, Clone, PartialEq, Eq)]
struct GhQueued {
    repo: String,
    cat: String,
    /// `None` = 没弹清单 / 沿用默认挑法
    asset: Option<String>,
    /// 包名后缀：多选时用「（安装版）」这类区分同名包
    suffix: String,
}

impl GhQueued {
    /// 换成 `ghimport` 侧的要求结构（`None` = 让它自己挑）
    fn want(&self) -> Option<ghimport::Want> {
        self.asset.as_ref().map(|a| ghimport::Want {
            asset: a.clone(),
            suffix: self.suffix.clone(),
        })
    }
}

/// v1.25 GitHub 一键导入的 UI 侧任务。
///
/// 只持有"跨线程共享的进度"与"结果通道"，真正的网络/解压都在 worker 线程里；
/// 结果回到主线程后才写 `catalog.json`（清单是单文件，多线程同时写必互相覆盖）。
struct DlJob {
    /// v1.45：任务 id（下载中心里点"暂停 / 取消 / 清除"靠它定位）
    id: u64,
    /// v1.45：仓库全名，查重与"同一 repo 不重复下"都看它
    repo: String,
    /// 窗口标题：`Ray-lea/Argus v0.9.1`
    title: String,
    /// 落到哪个分类（点"提交"时编辑器里选中的那个）
    cat: String,
    /// v1.55：这一条下的是哪个资产（`None` = 自动挑）。查重要看它，
    /// 否则同一仓库的安装版 + 便携版会被当成重复任务。
    asset: Option<String>,
    live: std::sync::Arc<ghimport::Live>,
    rx: std::sync::mpsc::Receiver<Result<ghimport::Imported, String>>,
    t0: Instant,
    /// 上次测速采样点（时刻 + 累计字节）
    prev: (Instant, u64),
    /// 平滑后的速度（B/s）
    speed: f64,
    /// 结束态：`Some(Ok(包名))` / `Some(Err(原因))`，None = 还在跑
    done: Option<Result<String, String>>,
    /// 假的进度（截图/自测）：不轮询、不落地
    fake: bool,
    /// v1.39：`data/resume` 里的断点续传记录。有了它，进程被杀后下次启动能接着下；
    /// 任务一有结果（成功/失败/取消）就删掉，所以"记录还在" == "还没下完"。
    journal: Option<resume::Task>,
    /// v1.42：用户点了暂停——线程已经退出，分片与续传记录都留着，点"继续"重新拉起
    paused: bool,
    /// v1.60：网络孤版任务——存整条第三方地址。`Some` 时这条任务的 worker 是
    /// `netpkg::fetch`，恢复/取消都要按直链处理，不能当 GitHub 仓库看待。
    direct: Option<String>,
    /// v1.89：导入成功后落成的包 id。下载中心的「打开目录」靠它指到
    /// **这个软件自己的目录**（`apps/<分类>/<id>`），而不是整个 apps 根。
    /// 任务还没登记成功时为 None（此时只能退到分类目录 / apps 根）。
    pkg_id: Option<String>,
}

/// v1.30：版本清单的后台通道（包 id + 结果）
type VarListRx = Option<(
    String,
    std::sync::mpsc::Receiver<Result<Vec<crate::variants::Variant>, String>>,
)>;

/// v1.30 其他版本下载任务（详情页"其他版本"区点出来的）。
///
/// 与一键导入的区别：**只下载、不解压、不登记**。产物是一个原封不动的文件
/// 落在 `apps/<分类>/<包>[_平台]/` 下（便携 zip/7z 按需求直接保留压缩包）。
struct VarJob {
    /// v1.45：任务 id（多版本并发后，操作按钮靠它定位）
    id: u64,
    /// 包 id（详情页据此判断结果该回给谁）
    pkg_id: String,
    /// 资产名，进度窗口标题
    name: String,
    /// 落地目录（已按平台加过后缀）
    dir: PathBuf,
    /// 是否压缩包（完成提示里说明"未解压"）
    archive: bool,
    /// v1.31：同名文件已存在时，旧版被挪去的备份路径
    backup: Option<PathBuf>,
    live: std::sync::Arc<ghimport::Live>,
    rx: std::sync::mpsc::Receiver<Result<PathBuf, String>>,
    t0: Instant,
    /// 上次测速采样点
    prev: (Instant, u64),
    speed: f64,
    done: Option<Result<PathBuf, String>>,
    /// v1.39：断点续传记录（同 [`DlJob::journal`]）
    journal: Option<resume::Task>,
    /// v1.42：已暂停（分片留着，点"继续"接着下）
    paused: bool,
    /// v1.42：继续 / 重启这条下载要用的资产地址（不用再从续传记录里反推）
    asset: crate::fetch::Asset,
}

/// v1.45：一条"软件库更新"任务（一个包一条，可与其他下载并行）。
///
/// 线程里跑 `install::update_package(save=false)`，清单的合并与落盘留在 UI 线程：
/// `catalog.json` 是单文件，几个包同时下完也不能让后台线程各写各的。
struct UpdJob {
    id: u64,
    pkg_id: String,
    /// 卡片标题：包名
    name: String,
    /// 上游最新版本（面板上"v1.2 → v1.3"用）
    to_version: String,
    live: std::sync::Arc<ghimport::Live>,
    rx: std::sync::mpsc::Receiver<Result<(crate::install::Outcome, crate::model::Catalog), String>>,
    t0: Instant,
    prev: (Instant, u64),
    speed: f64,
    /// `Some(Ok(文案))` / `Some(Err(原因))`，None = 还在跑
    done: Option<Result<String, String>>,
    journal: Option<resume::Task>,
    /// v1.59：已暂停。线程在下一个数据块处停手退出，分片留在 staging，
    /// 「继续」时按 Range 从断点接着下；暂停期间不占并发槽。
    paused: bool,
    /// v1.66：所属批次（见 `App::upd_batch`）。总进度只统计当前批，
    /// 免得上几批已经下完的任务也被算进分母。
    batch: u64,
}

/// v1.45：还没轮到的任务（等槽位）。
///
/// 导入那类不进这里：它要落盘（`data/queue.json`），继续用 `gh_queue`。
enum Pend {
    /// 其他版本下载：把"起线程需要的一切"原样存着，轮到时再 `spawn_var_dl`
    Var {
        pkg_id: String,
        name: String,
        dir: PathBuf,
        archive: bool,
        backup: Option<PathBuf>,
        asset: crate::fetch::Asset,
    },
    /// 软件库更新：只存包 id，其余在清单里现取
    Upd { pkg_id: String, to: String },
}

/// v1.45：软件库更新的回传消息；v1.75 起用枚举——除了"有新版 / 已最新 / 查不动"，
/// 还要能表达"上游这版根本没有 Windows 资产"（dsh-Go v2.3.2 只发了 arm64 apk 那类情况）。
type LibMsg = (String, String, LibRes);

/// 一条包的上游检查结果
enum LibRes {
    /// 有新版且资产能对上：`(新版本, 仓库)`
    Newer { to: String, repo: String },
    /// 已是上游最新
    Latest,
    /// 上游发了新 tag，但 release 里没有能装的 Windows 资产（不列进可更新，免得点了必失败）
    NoAsset { to: String, repo: String },
    /// 查询失败
    Failed(String),
}

/// 一次扫描里待查的一项：(pkg_id, 包名, 本地版本, 上游仓库)
///
/// v1.75：多带一组"资产规则" `(仓库, include, excludes)`——查 tag 之外还要确认
/// 这个版本真有能装的 Windows 包；规则取自程序/包级来源，与 `install.rs` 的取法一致。
type LibTask = (String, String, String, Vec<String>, Vec<AssetRule>);

/// 资产规则：(仓库, asset_include, asset_excludes)
pub(crate) type AssetRule = (String, String, Vec<String>);

/// v1.88：把「简介」刷成 GitHub 仓库 About（`GET /repos/{repo}` 的 `description`）的后台任务。
///
/// 需求：详情抽屉的「简介」要显示 GitHub 项目「关于」那段话，并且每次「软件库更新」、
/// 单独更新某个软件时都重新读一遍。网络请求不能在界面线程做（19 个包 ≈ 19 次请求），
/// 所以起一条线程逐个取、取一个发一个，界面这边 `poll_desc_sync` 收。
struct DescSync {
    rx: std::sync::mpsc::Receiver<(String, Option<String>)>,
    /// 这一批要取几个包
    total: usize,
    /// 已经收到几个（含失败）
    done: usize,
    /// 简介真的变了的条数（收尾时写状态栏用；没变就静默）
    changed: usize,
}

/// v1.45：软件库更新的一次扫描（逐包查上游 GitHub 最新 release）。
struct LibScan {
    rx: std::sync::mpsc::Receiver<LibMsg>,
    /// 要查的包数（只有"有 GitHub 来源"的包进来）
    total: usize,
    done: usize,
    /// 有新版可升级的
    rows: Vec<LibRow>,
    /// 没有上游来源的孤版（不检查）
    skipped: Vec<String>,
    /// v1.94.0：用户勾选「停止升级」、在构造检查任务前就跳过的包名（不联网、不计入 total）
    stopped: Vec<String>,
    /// v1.75：上游有新 tag 但这版没有 Windows 资产——单独记一处，面板里点开能看是哪些包
    noasset: Vec<(String, String, String)>,
    failed: Vec<(String, String)>,
    t0: Instant,
    /// 收尾（排序 + 写状态栏 + 写日志）只做一次：rx 断连后每帧都会读到 Disconnected
    reported: bool,
}

/// v1.94.1：软件库更新面板进度区在 `total=0`（没有联网任务）时该行该显示什么。
///
/// 停止升级的包与无上游来源的孤版都在构造联网任务前被剔除，`total` 为 0 但本轮并非
/// 「还没检查」：只要二者之一非空，就返回 `(文案, 是否用警示色)`；两者都为 0（从未
/// 检查、或空库）返回 `None`，由调用方保留原「还没检查」。纯函数，便于单测。
fn zero_scan_hint(n_stop: usize, n_skip: usize) -> Option<(String, bool)> {
    if n_stop == 0 && n_skip == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    if n_stop > 0 {
        parts.push(format!("停止升级 {n_stop} 个"));
    }
    if n_skip > 0 {
        parts.push(format!("无来源 {n_skip} 个"));
    }
    // 有停止包时用警示色（与下方「已停止升级」行一致）；仅孤版用中性色。
    let warn = n_stop > 0;
    Some((format!("无需联网检查（{}）", parts.join("、")), warn))
}

#[cfg(test)]
mod zero_scan_hint_tests {
    use super::zero_scan_hint;

    #[test]
    fn no_skipped_keeps_placeholder() {
        assert!(zero_scan_hint(0, 0).is_none());
    }

    #[test]
    fn only_stopped_is_warning() {
        let (hint, warn) = zero_scan_hint(1, 0).expect("应有文案");
        assert!(warn);
        assert!(hint.contains("无需联网检查"));
        assert!(hint.contains("停止升级 1 个"));
        assert!(!hint.contains("无来源"));
    }

    #[test]
    fn only_orphan_is_muted() {
        let (hint, warn) = zero_scan_hint(0, 2).expect("应有文案");
        assert!(!warn);
        assert!(hint.contains("无来源 2 个"));
        assert!(!hint.contains("停止升级"));
    }

    #[test]
    fn mixed_lists_both_and_warns() {
        let (hint, warn) = zero_scan_hint(3, 4).expect("应有文案");
        assert!(warn);
        assert!(hint.contains("停止升级 3 个"));
        assert!(hint.contains("无来源 4 个"));
    }
}

/// 一条"可以升级"的记录
#[derive(Clone)]
struct LibRow {
    pkg_id: String,
    name: String,
    cur: String,
    to: String,
    repo: String,
}

/// v1.75：取一个包的"资产规则"——`(仓库, asset_include, asset_excludes)`。
///
/// 口径与 `install.rs` 分组时一致：bundle 程序的资产跟**包级** `package_source` 走，
/// github 程序跟**程序级** `source` 走；include 空则当 `*`，excludes 空则不排除。
pub(crate) fn pkg_asset_rules(pkg: &crate::model::Package) -> Vec<AssetRule> {
    fn rule(src: &serde_json::Value) -> Option<AssetRule> {
        let repo = src.get("repo").and_then(|v| v.as_str())?.trim().to_string();
        if repo.split('/').count() != 2 {
            return None;
        }
        let inc = src
            .get("asset_include")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let inc = if inc.trim().is_empty() {
            "*".to_string()
        } else {
            inc
        };
        let exc = src
            .get("asset_exclude")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str())
                    .map(|s| s.to_string())
                    .collect()
            })
            .unwrap_or_default();
        Some((repo, inc, exc))
    }

    let mut out: Vec<AssetRule> = Vec::new();
    let pkg_src = pkg
        .extra
        .get("package_source")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    // 包级来源：只有 bundle 程序（或无程序）才用到它
    let has_bundle = pkg.programs.is_empty()
        || pkg.programs.iter().any(|p| {
            p.extra
                .get("source")
                .and_then(|v| v.get("type"))
                .and_then(|v| v.as_str())
                == Some("bundle")
        });
    if has_bundle && let Some(r) = rule(&pkg_src) {
        out.push(r);
    }
    for p in &pkg.programs {
        let src = p
            .extra
            .get("source")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if src.get("type").and_then(|v| v.as_str()) == Some("github")
            && let Some(r) = rule(&src)
        {
            out.push(r);
        }
    }
    out
}

/// v1.83：更新完一个包，顺手把它的简介刷成上游的。
///
/// 只覆盖「有 GitHub 仓库」的包——更新链路本来就在跟这个仓库打交道，多一次
/// `/repos/{repo}` 就能让卡片简介跟着上游改。返回 `true` 表示简介真的变了
/// （调用方据此写进日志/状态栏，不改变则不吭声）。
/// 失败、限流、上游简介为空一律返回 `false`，本地简介保持原样。
fn sync_desc_after_update(
    root: &std::path::Path,
    cat: &mut crate::model::Catalog,
    pkg_id: &str,
) -> bool {
    let Some(idx) = cat.packages.iter().position(|p| p.id == pkg_id) else {
        return false;
    };
    // 仓库取"这个包第一条资产规则"的 repo：bundle 走包级、github 程序走程序级，
    // 与「软件库更新」判定用的是同一份口径
    let Some(repo) = pkg_asset_rules(&cat.packages[idx])
        .first()
        .map(|r| r.0.clone())
    else {
        return false;
    };
    let Some(desc) = crate::source::repo_description(root, &repo) else {
        return false;
    };
    if cat.packages[idx].description.trim() == desc {
        return false;
    }
    cat.packages[idx].description = desc;
    true
}

/// v1.88：这条简介算不算"还不是真简介"，值得去 GitHub 重取一遍。
///
/// 三种都算：① 空；② 一键导入留下的占位（`从 owner/repo 导入（v1.2.3）`）；
/// ③ 导入时拿程序体积凑的那串（`X.exe：8,421,888 B（≈ 8.03 MB）`，用户截图里就是它）。
fn desc_is_placeholder(d: &str) -> bool {
    let t = d.trim();
    t.is_empty()
        || (t.starts_with("从 ") && t.contains(" 导入（"))
        || (t.contains(".exe：") && t.contains(" B（≈ "))
}

/// v1.75：核对"这个 tag 真的有能装的 Windows 资产"，避免面板里给出必失败的「更新」按钮。
///
/// 返回 `Ok(true)` = 有资产可装（或这包没配资产规则，无从核）；`Ok(false)` = 该 release
/// 里按规则一个都挑不出来；`Err` = 核不动（限流 / 网络），调用方按"放行"处理。
pub(crate) fn verify_assets(
    repo: &str,
    tag: &str,
    rules: &[AssetRule],
    token: Option<&str>,
) -> Result<bool, String> {
    // 只认这个仓库自己的规则；一条都没有就无从判断，直接放行
    let mine: Vec<&AssetRule> = rules
        .iter()
        .filter(|r| r.0.eq_ignore_ascii_case(repo))
        .collect();
    if mine.is_empty() {
        return Ok(true);
    }
    let rel = crate::fetch::latest(repo, token, 20_000)?;
    // 网页通道给的 tag 与 API 的 latest 不一致（比如 latest 被指到别的分支）→ 不判，放行
    let same = crate::fetch::normalize_version(&rel.tag) == crate::fetch::normalize_version(tag)
        || crate::fetch::normalize_version(&rel.version) == crate::fetch::normalize_version(tag);
    if !same {
        return Ok(true);
    }
    Ok(mine
        .iter()
        .any(|(_, inc, exc)| crate::fetch::pick(&rel, inc, exc).is_some()))
}

/// FR-08.8：后台更新线程与界面共享的进度。///
/// 读侧每帧取一份快照（不持锁画界面），写侧只在包边界更新，开销可以忽略。
pub struct ApplyProg {
    inner: std::sync::Mutex<ProgSnap>,
    paused: std::sync::atomic::AtomicBool,
    cancel: std::sync::atomic::AtomicBool,
}

#[derive(Default, Clone)]
pub struct ProgSnap {
    pub total: usize,
    pub done: usize,
    pub ok: usize,
    pub fail: usize,
    /// 正在处理的包名（空 = 还没开始）
    pub cur: String,
    /// 每包耗时（秒），用于算平均速度与剩余时间
    pub spent: Vec<f32>,
}

impl ApplyProg {
    pub fn new(total: usize) -> Self {
        ApplyProg {
            inner: std::sync::Mutex::new(ProgSnap {
                total,
                ..Default::default()
            }),
            paused: std::sync::atomic::AtomicBool::new(false),
            cancel: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub fn snap(&self) -> ProgSnap {
        self.inner
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn set_current(&self, name: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.cur = name.to_string();
        }
    }

    pub fn finish_pkg(&self, ok: bool, secs: f32) {
        if let Ok(mut g) = self.inner.lock() {
            g.done += 1;
            if ok {
                g.ok += 1;
            } else {
                g.fail += 1;
            }
            g.spent.push(secs);
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn toggle_pause(&self) {
        let cur = self.is_paused();
        self.paused
            .store(!cur, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        // 取消等价于"别暂停了，赶紧退"
        self.paused
            .store(false, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// 到包边界调一次：暂停时原地等，返回 false 表示已被取消
    fn wait_gate(&self) -> bool {
        while self.is_paused() {
            if self.cancelled() {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
        !self.cancelled()
    }
}

/// FR-14.10：更新进行中被排队的写操作。
///
/// Delete 存包 id 而不是下标：更新会重建清单，下标并不可靠。
enum WriteJob {
    Import(Vec<PathBuf>),
    Delete(String, bool),
    EmptyTrash,
}

/// 应用更新（下载替换）的状态机
pub enum ApplyState {
    Idle,
    Running {
        label: String,
        t: Instant,
    },
    Done {
        ok: usize,
        fail: usize,
        lines: Vec<String>,
    },
    Failed(String),
}

/// 后台线程回传：结果行 + 成功/失败计数 + 更新后的清单 + 本次真正替换过的包 id（FR-08.15 角标用）
type ApplyMsg = Result<(Vec<String>, usize, usize, Catalog, Vec<String>, Vec<String>), String>;

/// v1.45：一次"软件库更新"的回传（结果 + 更新后的清单副本）
type UpdMsg = Result<(crate::install::Outcome, crate::model::Catalog), String>;

/// v1.52：补下载一个缺失包的在跑任务（包 id / 结果通道 / 进度共享量）
type FillJob = (
    String,
    std::sync::mpsc::Receiver<Result<String, String>>,
    std::sync::Arc<crate::ghimport::Live>,
);

/// 后台拉源结果：比对计划 + 说明 + 远程清单
type UpdRx = std::sync::mpsc::Receiver<
    Result<
        (
            Plan,
            String,
            Catalog,
            Vec<(String, serde_json::Value)>,
            std::collections::HashMap<String, String>,
        ),
        String,
    >,
>;

/// 检查更新的状态机
pub enum UpdState {
    /// 从未检查
    Idle,
    /// 正在拉取
    Running(Instant),
    /// 已完成比对
    Done {
        plan: Plan,
        note: String,
        /// 本次拉到的远程清单，应用更新时用它刷新来源定义
        remote: Catalog,
    },
    /// 失败（无缓存可回退）
    Failed(String),
}

/// v1.69：下载中心自动关窗的边沿判定，返回 (新的"上一帧还有活干"标记, 是否该排关闭)。
///
/// - 还有活干（或有人暂停着）→ 记下有活，不关；暂停时窗口得留着让人点「继续」。
/// - 全干完了、且上一帧确实有活干 → 这是收尾的边沿，关（`show_dl` 为假就不必排）。
/// - 全干完但上一帧也没活（用户手动打开看历史记录）→ 不关。
///
/// 抽成自由函数是为了能直接单测：`App` 有一百多个字段，测试里造不出来。
fn autoclose_step(prev_active: usize, act: usize, any_pause: bool, show_dl: bool) -> (usize, bool) {
    if act > 0 || any_pause {
        return (act.max(1), false);
    }
    if prev_active > 0 {
        return (0, show_dl);
    }
    (0, false)
}

/// v1.66：把一批更新折算成 (已结束包数, 总包数, 0..1)。
///
/// 入参是每条任务的关键信息：(所属批次, 是否已结束, 是否暂停, 已下字节, 总字节)。
/// 已经下完的任务会一直留在 `upds` 里（下载中心要显示结果），所以必须按批次筛，
/// 否则单独更新 1 个包也会显示「4/5 包」。
///
/// 单包只有自己的字节进度、彼此体积差异极大（几百 KB 到几百 MB），总进度按"包"
/// 平均：已结束的算 1，正在下的算它自己的字节比例，还没轮到的算 0——总条会随着
/// 每个包推进连续往前走，而不是一格一格跳。
///
/// 抽成自由函数是为了能直接单测：`App` 有一百多个字段，测试里造不出来。
fn tally_upd_batch<I>(jobs: I, batch: u64, queued: usize) -> Option<(usize, usize, f32)>
where
    I: IntoIterator<Item = (u64, bool, bool, u64, u64)>,
{
    let mut total = queued;
    let mut finished = 0usize;
    let mut acc = 0f32;
    for (b, done, paused, got, tot) in jobs {
        if b != batch {
            continue;
        }
        total += 1;
        if done {
            finished += 1;
            acc += 1.0;
        } else if !paused && tot > 0 {
            acc += (got as f32 / tot as f32).clamp(0.0, 1.0);
        }
    }
    if total == 0 {
        return None;
    }
    Some((finished, total, (acc / total as f32).clamp(0.0, 1.0)))
}

impl App {
    pub fn new(ctx: &egui::Context, args: LaunchArgs) -> Self {
        let root = args.root;
        let (catalog, origin, mut warn) = if args.bench > 0 {
            (Catalog::bench(args.bench), Origin::Bench(args.bench), None)
        } else {
            Catalog::load(&root)
        };

        let mut prefs = Settings::load(&root);
        // v1.56：下载清单的选择记忆（`root` 随后会被 move 进结构体，先读出来）
        let picks_memo = crate::picks::load(&root);
        if let Some(v) = args.view {
            prefs.view = v;
        }
        if let Some(s) = args.icon_size
            && matches!(s, 64 | 48 | 32)
        {
            prefs.icon_size = s;
        }
        // 界面字号：main 里已按偏好下发过一次，这里同步一次保证 style 与 zoom 一致
        let prefs_scale = prefs.ui_scale_clamped();

        let detail_w = prefs_detail_width(&prefs);
        // v1.54：软件源草稿初值 = 当前生效值（用户没配过就是本项目 URL，输入框里直接可见）
        let src_draft = prefs.source_url_effective();
        // FR-06.7：只在正常启动时最小化；截图 / bench / 命令行模式别把窗口藏了
        let minimize_on_start = args.bench == 0 && args.shot.is_none() && prefs.minimize_on_start;
        // v1.45：`--fake-lib N` 造一份"检查完发现 N 个可更新"的结果（截图 / 自测，不联网、不写盘）
        let fake_lib = if args.fake_lib > 0 {
            let (tx, rx) = std::sync::mpsc::channel();
            drop(tx);
            let rows: Vec<LibRow> = catalog
                .packages
                .iter()
                .take(args.fake_lib)
                .map(|p| LibRow {
                    pkg_id: p.id.clone(),
                    name: p.name.clone(),
                    cur: if p.version.is_empty() {
                        "1.0.0".to_string()
                    } else {
                        p.version.clone()
                    },
                    to: "9.9.9".to_string(),
                    repo: "example/upstream".to_string(),
                })
                .collect();
            let total = rows.len();
            Some(LibScan {
                rx,
                total,
                done: total,
                rows,
                skipped: vec!["（示例）没有上游来源的孤版".to_string()],
                stopped: Vec::new(),
                noasset: Vec::new(),
                failed: Vec::new(),
                t0: Instant::now(),
                reported: true,
            })
        } else {
            None
        };
        // v1.91：apps 总大小——先读缓存秒显，再按盘型安排首次后台统计（固定盘 5 秒 / U 盘 30 秒）
        let apps_root0 = crate::paths::apps_root(&root);
        let apps_removable0 = sysinfo::is_removable_path(&apps_root0);
        let apps_letter0 = sysinfo::disk_of(&apps_root0).map(|d| d.letter);
        let apps_cache0 = load_apps_size_cache(&root, &apps_root0);
        let apps_delay0 = if apps_removable0 { 30 } else { 5 };
        let mut app = App {
            root,
            catalog,
            origin,
            hw: sysinfo::collect(),
            apps_total: apps_cache0,
            apps_total_rx: None,
            apps_total_at: None,
            apps_total_next: Some(Instant::now() + Duration::from_secs(apps_delay0)),
            apps_total_dirty: false,
            apps_root_seen: Some(apps_root0),
            apps_removable: Some(apps_removable0),
            apps_letter: apps_letter0,
            rescan_rx: None,
            // v1.90.1：首帧后 4 秒做一次静默体积核对（忙时自动顺延，见 poll_startup_rescan）
            startup_rescan_at: Some(Instant::now() + Duration::from_secs(4)),
            rescan_silent: false,
            desc_sync: None,
            desc_asked: std::collections::HashSet::new(),
            desc_want_all: false,
            desc_want_one: None,
            l2_page: None,
            // v1.84：`--stats` 才装 observer，平时是 None，零开销
            stats: if args.stats {
                Some(crate::stats::Stats::install(ctx))
            } else {
                None
            },
            // v1.50：启动恒落在「全部软件」；`--page home` 才直接进硬件信息页
            cat: if args.hw_start {
                Some(VIEW_HW.to_string())
            } else {
                None
            },
            search: String::new(),
            visible: Vec::new(),
            sel: None,
            status: String::new(),
            toast: None,
            icons: HashMap::new(),
            prefs,
            persist_prefs: args.persist_prefs,
            geom: (0.0, 0.0, 0.0, 0.0),
            shot: args.shot,
            shot_fired: false,
            t0: args.t0,
            frames: 0,
            title_n: None,
            printed: false,
            source_url: {
                let a = args.source_url.trim();
                if a.is_empty() {
                    src_draft.clone()
                } else {
                    a.to_string()
                }
            },
            src_draft,
            src_msg: None,
            verify_rx: None,
            verify_save: None,
            upd: UpdState::Idle,
            upd_rx: None,
            list_rx: None,
            fill_q: std::collections::VecDeque::new(),
            fill_rx: None,
            fill_done: 0,
            fill_total: 0,
            next_check: None,
            l2_rx: None,
            apply: ApplyState::Idle,
            apply_rx: None,
            apply_prog: None,
            queue: std::collections::VecDeque::new(),
            show_upd: args.show_update,
            lib: fake_lib,
            show_lib: args.show_lib || args.fake_lib > 0,
            token_input: String::new(),
            shot_frame: args.shot_frame,
            show_settings: args.show_settings,
            show_editor: args.show_editor,
            pick_demo: args.show_pick,
            net_demo: args.net_demo,
            show_detail: args.show_detail,
            show_doc: args.show_doc,
            doc_hidden: args.doc_hidden,
            set_scroll: args.set_scroll,
            show_view: args.show_view,
            auto_ran: false,
            retry_ran: false,
            minimize_pending: minimize_on_start,
            applied_dark: None,
            disk: None,
            disk_at: None,
            just_updated: std::collections::HashSet::new(),
            zoom: prefs_scale,
            settings_pos: None,
            cmp: None,
            src_origins: std::collections::HashMap::new(),
            tray: None,
            tray_tried: false,
            undo: None,
            cat_edit: None,
            editor: None,
            detail: None,
            detail_width: detail_w,
            doc_scroll_top: false,
            dpi_override: args.dpi,
            readonly: false,
            dl: Vec::new(),
            show_dl: false,
            dl_prev_active: 0,
            dl_close_at: None,
            fake_finish_at: None,
            var_list_rx: None,
            var_cache: std::collections::HashMap::new(),
            var: Vec::new(),
            upds: Vec::new(),
            upd_batch: 0,
            pend: std::collections::VecDeque::new(),
            task_seq: 0,
            dl_btn_rect: None,
            icon_done: false,
            icon_ppp: 0.0,
            gh_queue: std::collections::VecDeque::new(),
            stars: std::collections::HashMap::new(),
            stars_rx: None,
            pick: None,
            pick_rx: None,
            picks: picks_memo,
            focus_search: false,
            selfup: None,
            selfup_rx: None,
            selfup_dl_rx: None,
            pending_check: None,
            confirm: None,
            migrate: None,
            mig_check: None,
            mig_auto: false,
        };
        app.rebuild();
        // 截图/自测专用：预置一段假进度，用来目检进度条与按钮排版（不碰磁盘）
        if args.fake_apply > 0 {
            let pr = std::sync::Arc::new(ApplyProg::new(args.fake_apply));
            pr.set_current("LightC 2.19.4");
            pr.finish_pkg(true, 2.4);
            pr.finish_pkg(true, 1.8);
            pr.finish_pkg(true, 3.1);
            pr.set_current("Arke 0.12.3");
            app.apply_prog = Some(pr);
            app.apply = ApplyState::Running {
                label: format!("{} 个包", args.fake_apply),
                t: Instant::now(),
            };
            app.status = "自动静默更新：正在下载并替换…".to_string();
            app.show_upd = true;
        }
        // FR-01.4：写保护介质 → 只读模式（可浏览可启动，禁止一切写入口）
        app.readonly = !probe_writable(&app.root);
        if app.readonly {
            crate::log::warn(format!("只读模式：{} 不可写", app.root.display()));
            warn = Some(match warn {
                Some(w) => format!("只读模式（登记 / 更新 / 删除已禁用）；{w}"),
                None => "只读模式：数据目录不可写，登记 / 更新 / 删除已禁用".to_string(),
            });
        }
        // v1.36a：v1.35 的说明还在全局缓存里，启动时搬进包目录（幂等）
        app.migrate_docs();
        crate::log::info(format!(
            "自检：包 {} / 分类 {} / 来源 {:?} / 只读 {} / 主题 {}",
            app.catalog.packages.len(),
            app.catalog.categories.len(),
            app.origin,
            app.readonly,
            if app.prefs.dark { "dark" } else { "light" }
        ));
        // 字号/主题与偏好对齐（`--dpi` 也在这里落到 ppp）
        app.apply_font_scale(ctx);
        // FR-14.6：启动时清理过期回收站
        app.purge_trash();
        // v1.39：上次被直接关掉时没下完的活儿，启动自动接着下（截图模式不联网）
        if app.shot.is_none() && !app.readonly {
            app.resume_pending(ctx);
        }
        // v1.44：上次排好队但还没开始的那几条也一起接回来
        if app.shot.is_none() {
            app.restore_queue(ctx);
        }
        if let Some(v) = app.show_view.clone() {
            let vid = match v.as_str() {
                "fav" => Some(VIEW_FAV),
                "recent" => Some(VIEW_RECENT),
                _ => None,
            };
            match vid {
                Some(id) => {
                    app.cat = Some(id.to_string());
                    app.rebuild();
                }
                None => app.status = format!("--show-view：只认 fav / recent，收到 {v}"),
            }
        }
        if let Some(id) = app.show_detail.clone()
            && let Some(idx) = app.catalog.packages.iter().position(|p| p.id == id)
        {
            app.cat = None;
            app.sel = None;
            app.open_detail(idx);
            // v1.36：`--show-doc` 直接把完整说明展开，方便截图核验"本地说明 / 上游最新"
            // 的标注与 Markdown 渲染（正常路径是用户手动点「展开完整说明」）
            if app.show_doc {
                app.load_l2();
                if app.doc_hidden
                    && let Some(d) = app.detail.as_mut()
                {
                    d.l2_hidden = true;
                }
                // v1.38：截图要看的是排版本身，不受"首屏 300 行"截断影响
                if let Some(d) = app.detail.as_mut() {
                    d.l2_shown = usize::MAX;
                }
            }
            // `--shot` 截图验收：详情页开着时顺手把"其他版本"清单拉一遍，
            // 否则截出来永远只有那个"获取版本列表"的空按钮
            if app.shot.is_some() {
                app.start_var_list(true);
            }
        }
        // v1.60：`--net-demo URL` 启动即跑一次"网络孤版"拉取（截图 / 回归自测用，会真的联网）
        if let Some(u) = app.net_demo.clone() {
            app.start_net_import(ctx, &u, "cat_other");
        }
        if let Some(id) = app.show_editor.clone() {
            if id.is_empty() {
                app.open_new_editor();
            } else if let Some(idx) = app.catalog.packages.iter().position(|p| p.id == id) {
                app.open_editor(idx);
                app.sel = None;
            } else {
                app.status = format!("--show-editor：清单里没有 id = {id}");
            }
        }
        app.status = match (&app.origin, warn) {
            (_, Some(w)) => w,
            (Origin::Bench(n), _) => format!("基线模式：{n} 个压测条目（不落盘）"),
            (Origin::SourcePreview, _) => {
                "未发现 data/catalog.json，当前是 appsource.json 源预览（尚未落地到本地）"
                    .to_string()
            }
            // v1.50：左侧状态栏已经报了"分类名 + N 个包"，这里不再重复包数
            (Origin::Local, _) => format!("本地清单 · {} 个分类", app.catalog.categories.len()),
            // v1.52：空库不再只是"拖 exe"，换电脑最省事的是把清单 json 拖进来
            (Origin::Empty, _) => {
                "首次运行：拖入软件包清单（json）或 exe / 文件夹都能开始".to_string()
            }
        };
        // 截图/自测：造一个"有 N 个包可更新"的比对结果，用来验侧栏角标
        if args.fake_upd > 0 {
            let changes: Vec<updater::PkgChange> = app
                .catalog
                .packages
                .iter()
                .take(args.fake_upd)
                .map(|p| updater::PkgChange {
                    kind: updater::Kind::Update,
                    id: p.id.clone(),
                    name: p.name.clone(),
                    local_version: p.version.clone(),
                    remote_version: format!("{}+1", p.version),
                    programs: Vec::new(),
                })
                .collect();
            let n = changes.len();
            app.upd = UpdState::Done {
                plan: updater::Plan {
                    changes,
                    n_update: n,
                    n_new: 0,
                    n_same: 0,
                    n_local_newer: 0,
                    n_local_only: 0,
                    n_program_writes: 0,
                    n_program_keeps: 0,
                },
                note: "假比对（--fake-upd）".to_string(),
                remote: app.catalog.clone(),
            };
        }
        if !args.imports.is_empty() {
            app.import_paths(args.imports);
        }
        // v1.25：假的一键导入进度，用来目检状态栏进度条与下载详情窗口（不联网、不写盘）
        if args.fake_dl > 0 {
            let live = std::sync::Arc::new(ghimport::Live::new());
            let total = 60_072_448u64;
            let got = total * args.fake_dl.min(100) as u64 / 100;
            // v1.69：`--fake-done` 复现"已导入但 hint 还挂着已解压"的那张图，
            // 用来验收"完成态不再显示来源 hint"
            let hint = if args.fake_done {
                "已解压，等待登记"
            } else {
                "镜像 ghfast.top"
            };
            live.set(
                if args.fake_done {
                    ghimport::Phase::Unpack
                } else {
                    ghimport::Phase::Download
                },
                if args.fake_done { total } else { got },
                total,
                hint.to_string(),
            );
            let (_tx, rx) = std::sync::mpsc::channel();
            app.dl.push(DlJob {
                id: 1,
                repo: "ray-lea/argus".to_string(),
                title: "Ray-lea/Argus · 最新 release".to_string(),
                cat: String::new(),
                asset: None,
                live,
                rx,
                t0: Instant::now(),
                prev: (Instant::now(), got),
                speed: 5_860_000.0,
                done: if args.fake_done {
                    Some(Ok("ray-lea/argus".to_string()))
                } else {
                    None
                },
                fake: true,
                journal: None,
                paused: false,
                direct: None,
                pkg_id: None,
            });
            app.task_seq = 1;
        }
        if args.show_dl || args.fake_dl > 0 {
            app.show_dl = true;
        }
        // v1.45：假的多条并发下载，用来目检下载中心的队列（不联网、不写盘）
        if args.fake_queue > 0 {
            for i in 0..args.fake_queue {
                let live = std::sync::Arc::new(ghimport::Live::new());
                let total = 60_072_448u64 + i as u64 * 13_000_000;
                let pct = 18 + (i as u64 * 27) % 74;
                let got = total * pct / 100;
                live.set(
                    ghimport::Phase::Download,
                    got,
                    total,
                    format!("镜像 ghfast.top · demo/proj{}", i + 1),
                );
                let (tx, rx) = std::sync::mpsc::channel::<Result<ghimport::Imported, String>>();
                // v1.69：发送端必须活到进程结束。以前 `_tx` 出块即 drop，`rx` 立刻
                // 断开，`poll_dls` 把假任务判成"后台任务意外结束"，`--fake-ms`
                // 想验的"跑完 → 自动收起"根本走不到。
                std::mem::forget(tx);
                app.dl.push(DlJob {
                    id: 10 + i as u64,
                    repo: format!("demo/proj{}", i + 1),
                    title: format!("demo/Proj{} · 最新 release", i + 1),
                    cat: String::new(),
                    asset: None,
                    live,
                    rx,
                    t0: Instant::now(),
                    prev: (Instant::now(), got),
                    speed: 3_200_000.0 + i as f64 * 900_000.0,
                    done: None,
                    // v1.69：配合 `--fake-ms` 时当成真任务参与"进行中"统计，
                    // 这样收尾时 act 才会真的从 >0 掉到 0，才能验收自动收起
                    fake: args.fake_ms == 0,
                    journal: None,
                    paused: false,
                    direct: None,
                    pkg_id: None,
                });
            }
            app.task_seq = 20 + args.fake_queue as u64;
            app.show_dl = true;
            if args.fake_ms > 0 {
                app.fake_finish_at =
                    Some(Instant::now() + std::time::Duration::from_millis(args.fake_ms));
            }
        }
        // v1.58：假的"软件库更新"任务，用来目检「全选更新」那条路径的字节进度条
        // （这条路径以前 total 恒为 0，进度条画不出来；自测时能一眼看出有没有）
        if args.fake_updjob > 0 {
            let live = std::sync::Arc::new(ghimport::Live::new());
            // 传 101 及以上 = 模拟"服务器没给总量"，用来看兜底的流动光带
            let total = if args.fake_updjob > 100 {
                0
            } else {
                42_128_640u64
            };
            let got = if total == 0 {
                12_000_000
            } else {
                total * args.fake_updjob.min(100) as u64 / 100
            };
            live.set(ghimport::Phase::Download, got, total, "下载中");
            let (tx, rx) = std::sync::mpsc::channel();
            // 截图进程不退出前不能把这个发送端丢掉，否则接收侧会判成"线程异常退出"
            std::mem::forget(tx);
            app.upds.push(UpdJob {
                id: 31,
                pkg_id: "demo/updjob".to_string(),
                name: "LightC".to_string(),
                to_version: "2.20.0".to_string(),
                live,
                rx,
                t0: Instant::now(),
                prev: (Instant::now(), got),
                speed: 4_100_000.0,
                done: None,
                journal: None,
                paused: false,
                batch: 0,
            });
            app.task_seq = 31;
            app.show_dl = true;
        }
        // v1.59：假的一批更新任务，用来看"批量总进度条"和逐项的暂停/取消按钮
        if args.fake_updbatch {
            // 用真实包 id（前 3 个），这样配合 --fake-upd 3 能在「软件库更新」面板里
            // 看到这一包自己的进度条与暂停/取消按钮
            let pkg_ids: Vec<String> = app
                .catalog
                .packages
                .iter()
                .take(3)
                .map(|p| p.id.clone())
                .collect();
            let demo = [
                (
                    "demo/updjob",
                    "LightC",
                    "2.20.0",
                    42u64,
                    42_128_640u64,
                    false,
                ),
                ("demo/updjob2", "Arke", "0.12.4", 68u64, 88_000_000u64, true),
                ("demo/updjob3", "RustyFiles", "1.8.2", 0u64, 0u64, false),
            ];
            let mut id = 31u64;
            for (i, (pkg, name, to, pct, total, paused)) in demo.into_iter().enumerate() {
                let pkg = pkg_ids.get(i).cloned().unwrap_or_else(|| pkg.to_string());
                let live = std::sync::Arc::new(ghimport::Live::new());
                let got = if total == 0 {
                    12_000_000
                } else {
                    total * pct / 100
                };
                live.set(ghimport::Phase::Download, got, total, "下载中");
                if paused {
                    live.pause();
                }
                let (tx, rx) = std::sync::mpsc::channel();
                std::mem::forget(tx);
                app.upds.push(UpdJob {
                    id,
                    pkg_id: pkg,
                    name: name.to_string(),
                    to_version: to.to_string(),
                    live,
                    rx,
                    t0: Instant::now(),
                    prev: (Instant::now(), got),
                    speed: 4_100_000.0,
                    done: None,
                    journal: None,
                    paused,
                    batch: 0,
                });
                id += 1;
            }
            app.task_seq = id;
            // 同时要看其它面板时不弹下载中心，免得把面板挡住
            app.show_dl = !(args.show_lib || args.fake_lib > 0 || args.show_update);
        }
        // v1.46：假的失败卡片，用来目检「重试」/「全部重试」（不联网、不写盘）
        if args.fake_fail > 0 {
            let demo = [
                (
                    "margbug01/MyDouyin",
                    "MyDouyin · 软件库更新 v0.3.31 → v0.3.32",
                    "margbug01/MyDouyin 的 release v0.3.32 里没有匹配 mydouyin-setup-0.3.31-amd64.exe 的资产（共 24 个）",
                ),
                (
                    "yuan278501381/Tools3000",
                    "Tools3000 · 软件库更新 v1.7.13 → v1.7.14",
                    "yuan278501381/Tools3000 的 release v1.7.14 里没有匹配 Tools3000-v1.7.13-win-x64-portable.zip 的资产（共 4 个）",
                ),
                (
                    "xpilotcn/RustyFiles",
                    "RustyFiles · 其他版本 Windows x64 便携版",
                    "下载中断：镜像 ghfast.top 连续 3 次低于 120 KB/s",
                ),
            ];
            for (i, (repo, title, note)) in demo.iter().take(args.fake_fail).enumerate() {
                let (_tx, rx) = std::sync::mpsc::channel();
                app.dl.push(DlJob {
                    id: 40 + i as u64,
                    repo: repo.to_string(),
                    title: title.to_string(),
                    cat: String::new(),
                    asset: None,
                    live: std::sync::Arc::new(ghimport::Live::new()),
                    rx,
                    t0: Instant::now(),
                    prev: (Instant::now(), 0),
                    speed: 0.0,
                    done: Some(Err(note.to_string())),
                    fake: true,
                    journal: None,
                    paused: false,
                    direct: None,
                    pkg_id: None,
                });
            }
            if app.task_seq < 40 + args.fake_fail as u64 {
                app.task_seq = 40 + args.fake_fail as u64;
            }
            app.show_dl = true;
        }
        // 记住的窗口几何，用作"未变化"初值，避免首帧误判
        app.geom = app.read_geom(ctx);
        // v1.90：上次迁移如果没跑完，这里接着收尾（或问用户要不要继续）
        // 自测钩子 --migrate-now DIR：置 mig_auto 后照样走续做逻辑，只是不问直接跑
        app.mig_auto = args.migrate_now.is_some();
        app.resume_migration(ctx);
        if let Some(to) = args
            .migrate_now
            .clone()
            .or_else(|| args.migrate_ask.clone())
        {
            app.ask_migrate(to);
        }

        // FR-13：启动后后台静默拉一次源，只提示不下载（Q14）；
        // bench / 一次性截图模式不联网，避免影响基线测时。--show-update 强制拉。
        // FR-13.3：若"启动时检查"关闭，或距上次成功拉取还没到间隔，就跳过（手动点按钮始终能拉）。
        if args.bench == 0
            && (args.show_update || app.shot.is_none())
            && app.should_check_on_start()
        {
            // FR-08.16：若是因为有失败包才提前检查，把原因说出来，别让用户以为只是普通刷新
            let retry = app.failed_retryable();
            if retry > 0 {
                app.status = format!("上次有 {retry} 个包更新失败，本次提前重试…");
                crate::log::info(format!("启动：{retry} 个包上次更新失败，提前重试"));
            }
            app.start_update_check(ctx);
        }
        // FR-08.2：排下一轮运行期检查（刚拉过就按间隔推后）
        if args.bench == 0 {
            app.schedule_next_check(ctx);
        }
        // v1.32：`--show-compare DIR` 启动即打开对比面板并把 DIR 跑一遍（截图 / 自测）
        if let Some(dir) = args.show_compare {
            let mut panel = CmpPanel::new();
            panel.path = dir.trim().to_string();
            match crate::compare::load_other(std::path::Path::new(&panel.path)) {
                Ok((other, label)) => {
                    let diff = crate::compare::compare(&app.catalog, &other);
                    app.status = format!("与「{label}」对比：{}", diff.summary());
                    panel.label = label;
                    panel.state = CmpState::Ok(diff);
                }
                Err(e) => panel.state = CmpState::Err(e),
            }
            app.cmp = Some(panel);
        }
        // v1.34：托盘图标不在这里建——`App::new` 时窗口还没显示、没标题，
        // 拿不到主窗口句柄；改到第一帧 `poll_tray` 里建（见该方法注释）。
        app
    }

    // ------------------------------------------------------------ 远程源（M3）

    /// 界面字号：只缩放字体与随字走的尺寸，**不动 `pixels_per_point`**。
    ///
    /// v1.15 及以前用 `set_zoom_factor`，好处是图标/间距等比放大，坏处是
    /// egui-winit 为了维持逻辑尺寸会去 resize 窗口，拖滑块时窗口跟着忽大忽小。
    /// v1.16 改成纯字号缩放：窗口物理尺寸恒定，只有字在变。
    ///
    /// `--dpi` 仍是"本次运行强制 DPI"，只设一次 ppp，与字号无关。
    fn apply_font_scale(&mut self, ctx: &egui::Context) {
        if let Some(f) = self.dpi_override {
            ctx.set_pixels_per_point(f.clamp(0.5, 4.0));
        }
        crate::theme::set_scale(self.zoom);
        let dark = ctx.theme() == egui::Theme::Dark;
        crate::theme::apply(ctx, dark);
        self.applied_dark = Some(dark);
    }

    /// FR-13.3：启动时是否该自动拉源。
    ///
    /// 用 `data/appsource.meta.json` 的**文件修改时间**当"上次成功拉取时间"——
    /// 零依赖、不用解析 ISO 字符串，文件被删就等于从没拉过。
    fn should_check_on_start(&self) -> bool {
        if !self.prefs.check_on_start {
            return false;
        }
        // FR-08.16（v1.27）：上次运行留下了"还能再试"的失败包 → 不等间隔，启动就重试一轮。
        // 否则用户要等满一个检查周期（默认 6 小时）才可能自愈，等于把失败无限期挂着。
        if self.failed_retryable() > 0 {
            return true;
        }
        if self.prefs.update_interval_hours == 0 {
            return true;
        }
        let meta = self.root.join("data").join("appsource.meta.json");
        let Ok(meta) = std::fs::metadata(&meta) else {
            return true;
        };
        let Ok(at) = meta.modified() else {
            return true;
        };
        match std::time::SystemTime::now().duration_since(at) {
            Ok(d) => d.as_secs() >= self.prefs.update_interval_hours as u64 * 3600,
            Err(_) => true,
        }
    }

    /// FR-08.16：上次运行留下、且**还值得再试**的失败包数量（`attempts < 2`）。
    ///
    /// 与 `silent_targets` 用的是同一个上限：连错两次就停手，留给用户手动点。
    fn failed_retryable(&self) -> usize {
        self.catalog
            .packages
            .iter()
            .filter(|p| {
                p.extra
                    .get("update_fail")
                    .and_then(|v| v.get("attempts"))
                    .and_then(|v| v.as_u64())
                    .map(|n| n < 2)
                    .unwrap_or(false)
            })
            .count()
    }

    /// FR-09.3：为这个包记录 SHA256 聚合摘要（写进 extra，供「扫描损坏文件」比对）
    fn stamp_pkg(&mut self, idx: usize) {
        if let Some(why) = self.write_gate() {
            self.status = why;
            return;
        }
        let dir = self.pkg_dir(idx);
        let name = self.catalog.packages[idx].name.clone();
        match crate::hash::dir_digest(&dir) {
            Ok(d) => {
                {
                    let pkg = &mut self.catalog.packages[idx];
                    pkg.extra
                        .insert("sha256".to_string(), serde_json::json!(d.hex));
                    pkg.extra
                        .insert("sha256_files".to_string(), serde_json::json!(d.files));
                    pkg.extra
                        .insert("sha256_bytes".to_string(), serde_json::json!(d.bytes));
                    pkg.extra.insert(
                        "sha256_at".to_string(),
                        serde_json::json!(model::now_local_iso()),
                    );
                }
                if let Err(e) = self.catalog.save(&self.root) {
                    self.status = format!("校验值已算好但写入清单失败：{e}");
                    crate::log::warn(format!("写 sha256 失败 {name}：{e}"));
                    return;
                }
                let short: String = d.hex.chars().take(12).collect();
                self.status = format!("已记录「{name}」校验值（{} 个文件，{short}…）", d.files);
                self.toast = Some((
                    format!("已记录校验值：{} 个文件", d.files),
                    std::time::Instant::now(),
                ));
                crate::log::info(format!(
                    "记录校验值 {name}：{} 个文件 / {} 字节 / {}",
                    d.files, d.bytes, d.hex
                ));
            }
            Err(e) => {
                crate::log::warn(format!("计算校验值失败 {name}：{e}"));
                self.status = e.clone();
                self.toast = Some((e, std::time::Instant::now()));
            }
        }
    }

    /// FR-09.3「扫描损坏文件」：对所有记过校验值的包重算一遍，列出不一致的
    fn scan_pkgs(&mut self) {
        let todo: Vec<(usize, String, String)> = self
            .catalog
            .packages
            .iter()
            .enumerate()
            .filter_map(|(i, p)| {
                p.extra
                    .get("sha256")
                    .and_then(|v| v.as_str())
                    .map(|h| (i, p.name.clone(), h.to_string()))
            })
            .collect();
        if todo.is_empty() {
            self.status =
                "还没有包记录过校验值：右键包 →「记录校验值（SHA256）」先记一份".to_string();
            return;
        }
        let mut checked = 0usize;
        let mut bad: Vec<String> = Vec::new();
        for (i, name, want) in todo {
            let dir = self.pkg_dir(i);
            if !dir.is_dir() {
                bad.push(format!("{name}（目录不存在）"));
                continue;
            }
            match crate::hash::dir_digest(&dir) {
                Ok(d) => {
                    checked += 1;
                    if d.hex != want {
                        bad.push(name);
                    }
                }
                Err(e) => bad.push(format!("{name}（{e}）")),
            }
        }
        if bad.is_empty() {
            self.status = format!("扫描完成：{checked} 个包全部与记录的校验值一致");
            crate::log::info(format!("完整性扫描：{checked} 个包一致"));
            return;
        }
        self.status = format!(
            "扫描完成：{checked} 个包一致，{} 个不一致（详见日志）",
            bad.len()
        );
        crate::log::warn(format!("完整性扫描不一致：{}", bad.join("；")));
    }

    /// FR-08.2：安排下一次运行期检查。
    ///
    /// 间隔取自设置（小时）。取 0（"每次启动都查"）在运行期没有意义，
    /// 会变成不停拉源，所以兜底按 1 小时算；下限统一 15 分钟。
    fn schedule_next_check(&mut self, ctx: &egui::Context) {
        if !self.prefs.check_on_start {
            self.next_check = None;
            return;
        }
        let hours = if self.prefs.update_interval_hours == 0 {
            1
        } else {
            self.prefs.update_interval_hours
        };
        let secs = (hours as u64 * 3600).max(900);
        let wait = std::time::Duration::from_secs(secs);
        self.next_check = Some(Instant::now() + wait);
        // 空闲时 egui 不重绘，得让它到点醒一次，否则定时器永远不触发
        ctx.request_repaint_after(wait);
    }

    /// FR-08.2：到点就偷偷拉一次源做比对，只提示不下载（Q14）。
    fn tick_schedule_check(&mut self, ctx: &egui::Context) {
        let Some(due) = self.next_check else { return };
        let now = Instant::now();
        if now < due {
            ctx.request_repaint_after(due - now);
            return;
        }
        self.next_check = None;
        if !self.prefs.check_on_start || self.readonly {
            return;
        }
        // 正忙就别抢，5 分钟后再看
        if matches!(self.upd, UpdState::Running(_))
            || matches!(self.apply, ApplyState::Running { .. })
        {
            let wait = std::time::Duration::from_secs(300);
            self.next_check = Some(now + wait);
            ctx.request_repaint_after(wait);
            return;
        }
        crate::log::info("定时检查：到达检查间隔，开始拉取远程源");
        self.start_update_check(ctx);
    }

    /// FR-08.14 闸门在界面层的部分：哪些包可以静默替换。
    ///
    /// 剩余条件（尺寸一致、能定位 exe、空间足够）由 `install` 在替换时强制，
    /// 失败即回滚，所以这里只做"要不要动它"的政治判断：
    /// * 只处理 `Update`，不碰 `New`（Q14 新条目只提示）
    /// * 条目 `update_policy = ignore` 直接跳过
    /// * 必须有可解析的上游（`github` 程序或包级 `bundle` 上游）
    fn silent_targets(&self, plan: &Plan) -> Vec<String> {
        plan.changes
            .iter()
            .filter(|c| matches!(c.kind, updater::Kind::Update))
            .filter(|c| {
                let pkg = self.catalog.packages.iter().find(|p| p.id == c.id);
                let policy = pkg
                    .and_then(|p| p.extra.get("update_policy"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("inherit");
                let tries = pkg
                    .and_then(|p| p.extra.get("update_fail"))
                    .and_then(|v| v.get("attempts"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0);
                policy != "ignore"
                    && policy != "none"
                    && policy != "manual"
                    // FR-08.16：连错两次就不再自动动它，留给用户手动
                    && tries < 2
            })
            .filter(|c| {
                c.programs.iter().any(|p| {
                    let s = p.source.as_str();
                    s == "github" || s == "bundle"
                })
            })
            .map(|c| c.id.clone())
            .collect()
    }

    // ------------------------------------------------- v1.52 迁移：清单搬运
    //
    // 场景：换一台新电脑，只拷走这个 exe（最多再带一个清单 json）。
    // 两条路都能把"有哪些软件、各自的上游在哪"搬过去：
    //   ① 从云端拉：默认源就是项目仓库里的 `appsource.json`（无需配置）；
    //   ② 从本地文件导入：离线也能用（U 盘、邮件、微信传过来的 json）。
    // 两条路最后都落到 `merge_list()`——**只补缺的条目**，已有的一个字都不动
    // （收藏、笔记、分类、目录都是用户的东西，不能被一次"搬运"覆盖）。

    /// 从云端拉一份清单（后台线程），回来后只登记、不算 diff。
    fn pull_list(&mut self, ctx: &egui::Context) {
        if self.list_rx.is_some() {
            return;
        }
        if let Some(why) = self.write_gate() {
            self.status = why.clone();
            crate::log::warn(format!("拉取清单被拒绝：{why}"));
            return;
        }
        let root = self.root.clone();
        let url = self.source_url.clone();
        // v1.54：离线模式下改读本地那份 appsource.json（`Some` 即离线）
        let local = match self.local_source_arg() {
            Ok(v) => v,
            Err(why) => {
                self.status = why;
                return;
            }
        };
        let extras = self.prefs.extra_sources.clone();
        let token = crate::cred::load_token(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        self.list_rx = Some(rx);
        self.status = if local.is_some() {
            "正在读离线本地源…".to_string()
        } else {
            "正在从 GitHub 拉取软件包清单…".to_string()
        };
        crate::log::info(format!("拉取软件包清单：{url}"));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let out = crate::source::load_by_mode(
                &root,
                local.as_deref(),
                &url,
                &extras,
                token.as_deref(),
                15_000,
            )
            .map(|r| {
                let mut note = r.note;
                for s in &r.notes {
                    note.push('；');
                    note.push_str(s);
                }
                (r.catalog, note)
            });
            let _ = tx.send(out);
            ctx.request_repaint();
        });
    }

    /// v1.54：离线本地源模式时返回 `Some(文件)`；网络模式返回 `None`。
    /// 选了离线却没选文件属于配置没配完，直接给一句人话而不是偷偷回退联网。
    fn local_source_arg(&self) -> Result<Option<String>, String> {
        if self.prefs.source_mode != crate::settings::SourceMode::Local {
            return Ok(None);
        }
        let f = self.prefs.source_file.trim();
        if f.is_empty() {
            return Err("离线本地源还没选文件：设置 → 软件源里选一份 appsource.json".to_string());
        }
        Ok(Some(f.to_string()))
    }

    /// v1.54：点「验证并保存」——后台探测该地址，**通过才写配置**。
    /// 放在后台线程里跑：一次 HTTP 可能要几秒，UI 线程不能为此卡住。
    fn verify_source_url(&mut self, ctx: &egui::Context) {
        if self.verify_rx.is_some() {
            return;
        }
        let draft = self.src_draft.trim().to_string();
        // 留空 = 回到内置默认源，不用联网验证，直接存空串
        if draft.is_empty() {
            self.prefs.source_url.clear();
            self.source_url = self.prefs.source_url_effective();
            self.prefs.save(&self.root).ok();
            self.src_msg = Some((true, format!("已恢复默认源：{}", self.source_url)));
            self.src_draft = self.source_url.clone();
            ctx.request_repaint();
            return;
        }
        let root = self.root.clone();
        let token = crate::cred::load_token(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        self.verify_rx = Some(rx);
        self.verify_save = Some(draft.clone());
        self.src_msg = Some((true, "正在验证…".to_string()));
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let out = crate::source::probe(&draft, token.as_deref(), 15_000);
            let _ = tx.send(out);
            ctx2.request_repaint();
        });
    }

    /// v1.54：每帧收一次验证结果。通过则把 URL 落进 settings.json 并立刻生效。
    fn poll_verify(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.verify_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok((ncat, npkg))) => {
                self.verify_rx = None;
                let url = self.verify_save.take().unwrap_or_default();
                self.prefs.source_url = url.clone();
                self.source_url = self.prefs.source_url_effective();
                let saved = self.prefs.save(&self.root);
                self.src_msg = Some(match saved {
                    Ok(()) => (true, format!("通过：{ncat} 个分类 / {npkg} 个包，已保存")),
                    Err(e) => (false, format!("源地址有效，但写配置失败：{e}")),
                });
                self.src_draft = url;
                crate::log::info(format!("软件源已验证并保存：{}", self.prefs.source_url));
                ctx.request_repaint();
            }
            Ok(Err(e)) => {
                self.verify_rx = None;
                self.verify_save = None;
                // 不合格：一个字都不写，草稿也留在输入框里方便改
                self.src_msg = Some((false, format!("不合格，未保存：{e}")));
                crate::log::warn(format!("软件源验证失败：{e}"));
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.verify_rx = None;
                self.verify_save = None;
                self.src_msg = Some((false, "验证线程意外退出，未保存".to_string()));
            }
        }
    }

    /// 每帧收一次"拉清单"的结果。
    fn poll_list(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.list_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(Ok((remote, note))) => {
                self.list_rx = None;
                let (added, skipped) = self.merge_list(remote, "github");
                let msg = if added == 0 {
                    format!("清单里没有新条目（已有 {skipped} 个都在本地）；{note}")
                } else {
                    format!(
                        "已从 GitHub 登记 {added} 个条目{}{note}",
                        if skipped > 0 {
                            format!("（{skipped} 个本地已有，未改动）")
                        } else {
                            String::new()
                        }
                    )
                };
                self.status = msg.clone();
                self.toast = Some((format!("清单已导入：{added} 个新条目"), Instant::now()));
                crate::log::info(format!("拉取清单完成：{msg}"));
                crate::log::info(msg);
                ctx.request_repaint();
            }
            Ok(Err(e)) => {
                self.list_rx = None;
                self.status = format!("拉取清单失败：{}", first_line(&e));
                crate::log::warn(format!("拉取清单失败：{e}"));
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.list_rx = None;
                self.status = "拉取清单失败：后台线程意外退出".to_string();
            }
        }
    }

    /// v1.54e：把外部 json 落到程序目录并登记为离线源。
    ///
    /// 原「选择…」按钮的职责并入「导入清单…」——离线模式下选完文件，
    /// 既要把条目导进本地清单，也要让这份文件成为下次启动读的离线源。
    fn adopt_local_source(&mut self, p: &Path) -> bool {
        let name = p
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_else(|| "appsource.json".into());
        let dst = self.root.join(name);
        let same = dst
            .canonicalize()
            .ok()
            .zip(p.canonicalize().ok())
            .map(|(a, b)| a == b)
            .unwrap_or(false);
        let landed = if same {
            Ok(dst.clone())
        } else {
            std::fs::copy(p, &dst)
                .map(|_| dst.clone())
                .map_err(|e| format!("复制到程序目录失败（{}）：{e}", dst.to_string_lossy()))
        };
        match landed {
            Ok(dst) => {
                let ds = dst.to_string_lossy().to_string();
                // 按源的严格口径再读一遍：当不了离线源就不写进配置
                match crate::source::read_local_source(&self.root, &ds) {
                    Ok(cat) => {
                        self.prefs.source_file = ds;
                        self.src_msg = Some((
                            true,
                            format!(
                                "离线源已设为 {}：{} 个分类 / {} 个包（已放到程序目录）",
                                dst.file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default(),
                                cat.categories.len(),
                                cat.packages.len()
                            ),
                        ));
                        true
                    }
                    Err(e) => {
                        self.src_msg = Some((false, format!("这个文件不能当离线源：{e}")));
                        false
                    }
                }
            }
            Err(e) => {
                self.src_msg = Some((false, e));
                false
            }
        }
    }

    /// 从本地 json 导入清单（离线路径）。返回是否成功。
    fn import_list_file(&mut self, path: &Path) -> bool {
        if let Some(why) = self.write_gate() {
            self.status = why.clone();
            crate::log::warn(format!("导入清单被拒绝：{why}"));
            return false;
        }
        let remote = match read_list_file(path) {
            Ok(c) => c,
            Err(e) => {
                self.status = format!("导入清单失败：{e}");
                crate::log::warn(format!("导入清单失败（{}）：{e}", path.display()));
                return false;
            }
        };
        let n = remote.packages.len();
        let (added, skipped) = self.merge_list(remote, "local");
        let msg = format!(
            "已从 {} 导入清单：新增 {added} 个条目{}（文件里共 {n} 个）",
            path.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string()),
            if skipped > 0 {
                format!("，{skipped} 个本地已有")
            } else {
                String::new()
            }
        );
        self.status = msg.clone();
        self.toast = Some((format!("清单已导入：{added} 个新条目"), Instant::now()));
        crate::log::info(msg);
        true
    }

    /// 把远端清单**只补缺**地并进本地：分类缺则补，包按 id 去重（本地优先）。
    ///
    /// 返回 `(新增条目数, 已有跳过数)`。写盘失败会把新增的那些撤回，保持内存与盘一致。
    fn merge_list(&mut self, remote: crate::model::Catalog, origin: &str) -> (usize, usize) {
        let base_len = self.catalog.packages.len();
        let (added, skipped, new_cats) = merge_catalog_into(&mut self.catalog, remote, origin);
        if (added > 0 || new_cats > 0)
            && let Err(e) = self.catalog.save(&self.root)
        {
            self.catalog.packages.truncate(base_len);
            self.status = format!("清单写入失败：{e}");
            crate::log::warn(format!("清单写入失败：{e}"));
            return (0, 0);
        }
        // 分类顺序按 order 重新排一遍（新补的分类可能插在中间）
        self.catalog.categories.sort_by_key(|c| c.order);
        self.sel = None;
        self.rebuild();
        (added, skipped)
    }

    /// v1.52 迁移（第二步）：把缺文件的包逐个下回来。
    ///
    /// 只处理**有 GitHub 上游**的包（孤版没有可下载地址，只能手工拷）；
    /// 串行跑——这一步通常发生在刚换电脑、网络还没热起来的时候，
    /// 并发抢带宽反而更慢，也不便在一个状态行里讲清楚进度。
    fn fetch_missing(&mut self, ctx: &egui::Context) {
        if self.fill_rx.is_some() || !self.fill_q.is_empty() {
            self.status = "已经在补下载缺失的软件包…".to_string();
            return;
        }
        if let Some(why) = self.write_gate() {
            self.status = why.clone();
            crate::log::warn(format!("补下载被拒绝：{why}"));
            return;
        }
        let mut ids: Vec<String> = Vec::new();
        let mut no_src = 0usize;
        for p in &self.catalog.packages {
            if p.is_reference() {
                continue;
            }
            let missing = match p.programs.first() {
                Some(prog) => !self.root.join(&p.dir).join(&prog.exe).exists(),
                None => true,
            };
            if !missing {
                continue;
            }
            if Self::pkg_repos(p).is_empty() {
                no_src += 1;
                continue;
            }
            ids.push(p.id.clone());
        }
        if ids.is_empty() {
            self.status = if no_src > 0 {
                format!("{no_src} 个包缺文件但没有 GitHub 上游，需手工拷入")
            } else {
                "所有包的文件都在，无需下载".to_string()
            };
            return;
        }
        self.fill_total = ids.len();
        self.fill_done = 0;
        self.fill_q = ids.into();
        crate::log::info(format!(
            "开始补下载 {} 个缺失包{}",
            self.fill_total,
            if no_src > 0 {
                format!("（另有 {no_src} 个无上游已跳过）")
            } else {
                String::new()
            }
        ));
        self.pump_fill(ctx);
    }

    /// 起下一个补下载任务（队列空时收尾）。
    fn pump_fill(&mut self, ctx: &egui::Context) {
        if self.fill_rx.is_some() {
            return;
        }
        let Some(id) = self.fill_q.pop_front() else {
            let n = self.fill_done;
            self.fill_total = 0;
            self.status = format!("清单补全完成：{n} 个包已下回本地");
            self.toast = Some((format!("已补回 {n} 个软件包"), Instant::now()));
            self.rebuild();
            return;
        };
        let Some(pkg) = self.catalog.packages.iter().find(|p| p.id == id) else {
            self.pump_fill(ctx);
            return;
        };
        let Some(repo) = Self::pkg_repos(pkg).into_iter().next() else {
            self.pump_fill(ctx);
            return;
        };
        let name = pkg.name.clone();
        let rel_dir = pkg.dir.clone();
        let root = self.root.clone();
        let token = crate::cred::load_token(&root);
        let mirrors = self.prefs.mirrors.clone();
        let live = std::sync::Arc::new(crate::ghimport::Live::new());
        let (tx, rx) = std::sync::mpsc::channel();
        self.fill_rx = Some((id.clone(), rx, live.clone()));
        self.status = format!(
            "补下载 {}（{}/{}）：{}",
            name,
            self.fill_done + 1,
            self.fill_total,
            repo
        );
        crate::log::info(format!("补下载缺失包：{name} ← {repo}"));
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let out = crate::ghimport::run(&repo, &root, token.as_deref(), &mirrors, &live)
                .and_then(|imp| crate::ghimport::install_into(&root, &rel_dir, imp));
            let _ = tx.send(out);
            ctx2.request_repaint();
        });
    }

    /// 每帧收一次补下载的结果，并接着起下一个。
    fn poll_fill(&mut self, ctx: &egui::Context) {
        let Some((id, rx, live)) = &self.fill_rx else {
            return;
        };
        // 下载中的百分比写进状态栏（这一步没有独立卡片，状态行就是唯一的进度条）
        let snap = live.snap();
        if snap.phase == crate::ghimport::Phase::Download && snap.total > 0 {
            let pct = (snap.got as f64 / snap.total as f64 * 100.0).round() as u32;
            self.status = format!(
                "补下载（{}/{}）{}%",
                self.fill_done + 1,
                self.fill_total,
                pct
            );
        }
        match rx.try_recv() {
            Ok(Ok(exe_rel)) => {
                let id = id.clone();
                self.fill_rx = None;
                self.fill_done += 1;
                if let Some(p) = self.catalog.packages.iter_mut().find(|p| p.id == id) {
                    // 清单里的主程序路径若与上游实际解出的不一致，以实际为准纠正，
                    // 否则包虽然装好了，双击仍然找不到程序。
                    if let Some(prog) = p.programs.first_mut()
                        && prog.exe != exe_rel
                        && !p.dir.is_empty()
                    {
                        crate::log::info(format!(
                            "补下载纠正主程序路径：{} → {}",
                            prog.exe, exe_rel
                        ));
                        prog.exe = exe_rel;
                    }
                    p.extra.insert(
                        "fetched_at".to_string(),
                        serde_json::json!(crate::model::now_local_iso()),
                    );
                }
                if let Err(e) = self.catalog.save(&self.root) {
                    crate::log::warn(format!("补下载后写清单失败：{e}"));
                }
                // v1.90.1：补下载把文件补回 apps 后量一次，大小列不再留空
                self.refresh_pkg_size(&id);
                // v1.91：补下载落盘后刷新 apps 总大小
                self.request_apps_total_refresh();
                self.rebuild();
                self.pump_fill(ctx);
            }
            Ok(Err(e)) => {
                let name = self
                    .catalog
                    .packages
                    .iter()
                    .find(|p| &p.id == id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| id.clone());
                self.fill_rx = None;
                self.fill_done += 1;
                self.status = format!("{} 补下载失败：{}", name, first_line(&e));
                crate::log::warn(format!("补下载失败（{name}）：{e}"));
                self.pump_fill(ctx);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.fill_rx = None;
                self.fill_done += 1;
                self.status = "补下载线程意外退出".to_string();
                self.pump_fill(ctx);
            }
        }
    }

    /// v1.83：右键菜单「检测更新」——只检查当前这一个包，复用「软件库更新」同一套面板与下载队列。
    ///
    /// * 先打开软件库更新面板；若上一轮还在跑，直接拦截，避免多包混进队列。
    /// * 只把选定包送进软件库检查链路，面板只列这一个包的结论；有新版就只把它排进更新队列。
    fn check_one_update(&mut self, ctx: &egui::Context, idx: usize) {
        if self.readonly {
            self.status = "只读模式：不能更新软件包".to_string();
            return;
        }
        // v1.94.0：停止升级包在任何网络检查 / 扫描状态之前直接拦截（1B：右键单包也跳过）
        let stopped_name = self
            .catalog
            .packages
            .get(idx)
            .filter(|p| p.stop_update())
            .map(|p| p.name.clone());
        if let Some(name) = stopped_name {
            let msg =
                format!("「{name}」已设置停止升级，已跳过检测；如需检查请先在编辑软件包中取消勾选");
            self.status = msg.clone();
            self.toast = Some((msg, Instant::now()));
            ctx.request_repaint();
            return;
        }
        let Some(pkg) = self.catalog.packages.get(idx) else {
            return;
        };
        let id = pkg.id.clone();
        let name = pkg.name.clone();
        if matches!(self.apply, ApplyState::Running { .. }) {
            self.status = "正在应用更新，暂不能发起新的更新检查".to_string();
            return;
        }
        if self.lib_row_state(&id).is_some() {
            self.status = format!("「{name}」已经在更新队列里了");
            return;
        }
        if self.lib.as_ref().is_some_and(|l| l.done < l.total) {
            self.status = "软件库更新：上一轮还在检查，请等它完成".to_string();
            return;
        }
        self.show_lib = true;
        let token = crate::cred::load_token(&self.root);
        let repos = Self::pkg_repos(pkg);
        let rules = pkg_asset_rules(pkg);
        if repos.is_empty() {
            self.lib = Some(LibScan {
                rx: std::sync::mpsc::channel().1,
                total: 1,
                done: 1,
                rows: Vec::new(),
                skipped: vec![name.clone()],
                stopped: Vec::new(),
                noasset: Vec::new(),
                failed: Vec::new(),
                t0: Instant::now(),
                reported: true,
            });
            self.status = format!("「{name}」没有可检测的上游来源（孤本 / 手工导入）");
            ctx.request_repaint();
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let task = (id.clone(), name.clone(), pkg.version.clone(), repos, rules);
        let value = tx.clone();
        let thread_ctx = ctx.clone();
        std::thread::spawn(move || {
            let (pkg_id, name, cur, repos, rules) = task;
            let mut best: Option<(String, String)> = None;
            let mut err: Option<String> = None;
            for r in &repos {
                match crate::fetch::latest_tag_any(r, token.as_deref(), 20_000) {
                    Ok((v, _)) => {
                        let better = match &best {
                            Some((bv, _)) => cmp_version(&v, bv) == std::cmp::Ordering::Greater,
                            None => true,
                        };
                        if better {
                            best = Some((v, r.clone()));
                        }
                    }
                    Err(e) => err = Some(e),
                }
            }
            let out = match best {
                Some((v, r)) => {
                    if !cur.is_empty() && cmp_version(&v, &cur) == std::cmp::Ordering::Greater {
                        match verify_assets(&r, &v, &rules, token.as_deref()) {
                            Ok(true) => LibRes::Newer { to: v, repo: r },
                            Ok(false) => LibRes::NoAsset { to: v, repo: r },
                            Err(_) => LibRes::Newer { to: v, repo: r },
                        }
                    } else {
                        LibRes::Latest
                    }
                }
                None => LibRes::Failed(err.unwrap_or_else(|| "上游没有可用 release".to_string())),
            };
            let _ = value.send((pkg_id, name, out));
            thread_ctx.request_repaint();
        });
        drop(tx);
        self.lib = Some(LibScan {
            rx,
            total: 1,
            done: 0,
            rows: Vec::new(),
            skipped: Vec::new(),
            stopped: Vec::new(),
            noasset: Vec::new(),
            failed: Vec::new(),
            t0: Instant::now(),
            reported: false,
        });
        self.pending_check = Some(id);
        self.status = format!("软件库更新：正在检查「{name}」的上游版本…");
        ctx.request_repaint();
    }

    fn apply_one_change(&mut self, ctx: &egui::Context, id: &str, change: &updater::PkgChange) {
        match one_check_outcome(change) {
            Some(status) => self.status = status,
            None => {
                // 与软件库更新面板同一条队列路径：单包任务，带字节进度 / 暂停 / 取消
                self.queue_update(id.to_string(), change.remote_version.clone(), ctx);
            }
        }
    }
}

/// v1.83：单包检查结论。
///
/// 返回 `None` = 有更新、需要动手；返回 `Some(文案)` = 无需更新，文案直接进状态栏。
/// 抽成纯函数方便单测，消息口径与软件库更新面板保持一致。
fn one_check_outcome(change: &updater::PkgChange) -> Option<String> {
    match change.kind {
        updater::Kind::Update => None,
        updater::Kind::Same => Some(format!(
            "「{}」已是最新版本（本地 v{}）",
            change.name, change.local_version
        )),
        updater::Kind::LocalNewer => Some(format!(
            "「{}」本地 v{} 比上游新，未回退",
            change.name, change.local_version
        )),
        updater::Kind::LocalOnly => Some(format!(
            "「{}」没有可检测的上游来源（孤本 / 手工导入）",
            change.name
        )),
        updater::Kind::New => Some(format!("「{}」是源里新增的条目，本地已有记录", change.name)),
    }
}

/// v1.92 B：下载中心失败任务点「重试」时的入口选择。
///
/// 第三方直链（网络孤版，`DlJob.direct = Some(url)`）必须回到直链导入；
/// 只有 GitHub 仓库任务（`direct = None`）才按 owner/name 走仓库解析。
/// 与「继续」`resume_import`、「取消」`discard_import` 的分派口径保持一致。
#[derive(Debug, PartialEq, Eq)]
enum RetryRoute {
    /// 同一条直链 URL 重新走网络孤版导入
    NetImport(String),
    /// 按 GitHub 仓库 owner/name 重新导入
    GhImport,
}

impl App {
    fn start_update_check(&mut self, ctx: &egui::Context) {
        if matches!(self.upd, UpdState::Running(_)) {
            return;
        }
        let root = self.root.clone();
        if let Some(why) = self.write_gate() {
            self.status = why.clone();
            crate::log::warn(format!("应用更新被拒绝：{why}"));
            return;
        }
        let url = self.source_url.clone();
        // v1.54：离线模式下"检查软件源清单"直接对本地那份源做 diff
        let local_src = match self.local_source_arg() {
            Ok(v) => v,
            Err(why) => {
                self.status = why;
                return;
            }
        };
        let extras = self.prefs.extra_sources.clone();
        let local = self.catalog.clone();
        let token = crate::cred::load_token(&root);
        let (tx, rx) = std::sync::mpsc::channel();
        self.upd_rx = Some(rx);
        self.upd = UpdState::Running(Instant::now());
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let out = match crate::source::load_by_mode(
                &root,
                local_src.as_deref(),
                &url,
                &extras,
                token.as_deref(),
                15_000,
            ) {
                Ok(r) => {
                    let mut plan = updater::diff(&local, &r.catalog);
                    // FR-08.11：订阅源里没有的直链包单独探测一次，补进同一份计划
                    let (added, probes, skipped) =
                        crate::direct::augment(&mut plan, &local, 12_000);
                    let based = probes.len();
                    let mut note = r.note;
                    for s in &r.notes {
                        note.push('；');
                        note.push_str(s);
                    }
                    if added + based + skipped > 0 {
                        note.push_str(&format!(
                            "；直链包：{added} 个有更新 / {based} 个记录基线 / {skipped} 个无法探测"
                        ));
                    }
                    Ok((plan, note, r.catalog, probes, r.origins))
                }
                Err(e) => {
                    // 订阅源挂了（私有库没配 PAT 最常见）不该连累直链包：
                    // 它们走的是各自官网地址，与源无关，照样探测出一份计划
                    let mut plan = updater::Plan::default();
                    let (added, probes, skipped) =
                        crate::direct::augment(&mut plan, &local, 12_000);
                    let based = probes.len();
                    let direct_n = local
                        .packages
                        .iter()
                        .filter(|p| crate::direct::source_of(p).is_some())
                        .count();
                    // 有直链包且探测成功过就照常给结论；全失败才把源的错误抛上去
                    if direct_n > 0 && skipped < direct_n {
                        Err(e)
                    } else {
                        Ok((
                            plan,
                            format!(
                                "{e}；源没拉到，已单独探测直链包：{added} 个有更新 / {based} 个基线 / {skipped} 个无法探测"
                            ),
                            Catalog::empty_with_categories(),
                            probes,
                            std::collections::HashMap::new(),
                        ))
                    }
                }
            };
            let _ = tx.send(out);
            ctx.request_repaint();
        });
    }

    /// 后台线程执行下载替换（T4）。只覆盖 github / bundle 程序。
    ///
    /// `max_bytes` = 单次下载体积上限（静默时来自设置，手动时给默认 512 MB）。
    /// `resume` = v1.39 断点续传轮次：staging 里的半截文件保留并接着写。
    fn start_apply(
        &mut self,
        ctx: &egui::Context,
        targets: Vec<String>,
        max_bytes: u64,
        resume: bool,
    ) {
        if targets.is_empty() || matches!(self.apply, ApplyState::Running { .. }) {
            return;
        }
        let root = self.root.clone();
        let token = crate::cred::load_token(&root);
        let mut cat = self.catalog.clone();
        // FR-08.4：镜像列表随本次更新带入后台线程
        let mirrors = self.prefs.mirrors.clone();
        // v1.47：包级 keep_old 优先，没设置就跟全局
        let global_keep = self.prefs.keep_old;
        let remote = match &self.upd {
            UpdState::Done { remote, .. } => remote.clone(),
            _ => Catalog::empty_with_categories(),
        };
        let label = if targets.len() == 1 {
            targets[0].clone()
        } else {
            format!("{} 个包", targets.len())
        };
        let (tx, rx) = std::sync::mpsc::channel();
        self.apply_rx = Some(rx);
        let prog = std::sync::Arc::new(ApplyProg::new(targets.len()));
        self.apply_prog = Some(prog.clone());
        self.apply = ApplyState::Running {
            label: label.clone(),
            t: Instant::now(),
        };
        self.status = format!("开始更新：{label}");
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            // 先用远程定义刷新来源（仓库可能搬迁），再逐个替换
            for rp in &remote.packages {
                if let Some(lp) = cat.packages.iter_mut().find(|p| p.id == rp.id) {
                    crate::install::merge_pkg_meta(lp, rp);
                }
            }
            // FR-13.6 ③：分类结构随源更新（新增分类、改名），本地独有分类保留
            let cat_notes =
                crate::model::Catalog::merge_categories(&mut cat.categories, &remote.categories);
            let mut lines: Vec<String> = cat_notes.iter().map(|n| format!("[分类] {n}")).collect();
            let (mut ok, mut fail) = (0usize, 0usize);
            let mut updated_ids: Vec<String> = Vec::new();
            let mut failed_ids: Vec<String> = Vec::new();
            let mut cancelled = false;
            for id in &targets {
                // FR-08.8：取消与暂停都只在包边界生效（包内替换是原子的，不能半路丢下）
                if !prog.wait_gate() {
                    cancelled = true;
                    lines.push("[取消] 已按你在包边界停止，已完成的部分已落盘".to_string());
                    break;
                }
                let disp = cat
                    .packages
                    .iter()
                    .find(|p| &p.id == id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| id.clone());
                prog.set_current(&disp);
                ctx2.request_repaint();
                let t0 = std::time::Instant::now();
                let mut log: Vec<String> = Vec::new();
                let mut rep = |s: &str| log.push(s.to_string());
                // v1.39：每个包动手前先落一条续传记录，跑完（不论成败）就销掉。
                // 进程被关掉时循环跑不到销记录那一步，下次启动就能认出"这包没做完"。
                let jr = resume::Task::Update {
                    pkg_id: id.clone(),
                    name: disp.clone(),
                };
                if let Err(e) = resume::save(&root, &jr) {
                    crate::log::warn(format!("写续传记录失败（该包不可续传）：{e}"));
                }
                // v1.47：先算好这个包要不要留旧版本（不能让 &mut cat 借出去后再读它）
                let keep_old = cat
                    .packages
                    .iter()
                    .find(|p| &p.id == id)
                    .and_then(|p| p.extra.get("keep_old").and_then(|v| v.as_bool()))
                    .unwrap_or(global_keep);
                let outcome = crate::install::update_package(
                    &root,
                    &mut cat,
                    id,
                    token.as_deref(),
                    false,
                    max_bytes,
                    &mirrors,
                    resume,
                    // 源清单更新是串行老流程：不暂停、不画字节进度、清单自己落盘
                    crate::net::Halt::none(),
                    &mut |_, _| {},
                    true,
                    keep_old,
                    &mut rep,
                );
                resume::clear(&root, &jr);
                prog.finish_pkg(outcome.is_ok(), t0.elapsed().as_secs_f32());
                ctx2.request_repaint();
                match outcome {
                    Ok(o) => {
                        ok += 1;
                        if matches!(o.status, crate::install::OutStat::Updated) {
                            updated_ids.push(id.clone());
                            // v1.83：整批更新也顺手把简介刷成上游的，和单包队列同一条口径；
                            // 失败静默，不影响本次更新结论。
                            if sync_desc_after_update(&root, &mut cat, id) {
                                crate::log::info(format!("更新后简介已同步：{id}"));
                            }
                        }
                        // FR-08.16：成功一次就把失败标记清掉
                        if let Some(p) = cat.packages.iter_mut().find(|p| &p.id == id) {
                            p.extra.remove("update_fail");
                        }
                        lines.push(format!(
                            "[{}] {} {} → {}　{}",
                            o.status.label(),
                            o.name,
                            if o.from.is_empty() { "—" } else { &o.from },
                            if o.to.is_empty() { "—" } else { &o.to },
                            o.message
                        ));
                        if !o.kept.is_empty() {
                            lines.push(format!("      保留：{}", o.kept.join("；")));
                        }
                    }
                    Err(e) => {
                        fail += 1;
                        failed_ids.push(id.clone());
                        lines.push(format!("[失败] {id}：{e}"));
                        // FR-08.16：记下失败次数，下一次启动的自动轮次再试一次
                        if let Some(p) = cat.packages.iter_mut().find(|p| &p.id == id) {
                            let n = p
                                .extra
                                .get("update_fail")
                                .and_then(|v| v.get("attempts"))
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            p.extra.insert(
                                "update_fail".to_string(),
                                serde_json::json!({
                                    "attempts": n + 1,
                                    "at": crate::model::now_local_iso(),
                                    "reason": e,
                                }),
                            );
                        }
                    }
                }
            }
            let _ = cancelled;
            // 分类结构有变化但没有任何包被替换时，也要把分类合并结果落盘；
            // 有过失败也要落盘（失败标记要留下）
            if (!cat_notes.is_empty() && updated_ids.is_empty()) || fail > 0 {
                let _ = cat.save(&root);
            }
            let _ = tx.send(Ok((lines, ok, fail, cat, updated_ids, failed_ids)));
            ctx2.request_repaint();
        });
    }

    /// 收应用更新的结果（每帧调用）
    fn poll_apply(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.apply_rx else { return };
        match rx.try_recv() {
            Ok(Ok((lines, ok, fail, cat, updated_ids, failed_ids))) => {
                self.catalog = cat;
                for id in updated_ids {
                    self.just_updated.insert(id);
                }
                self.rebuild();
                self.status = format!("更新完成：成功 {ok}，失败 {fail}");
                if ok > 0 {
                    // 清单落过盘，重新按磁盘状态拉一次比对更准；这里只标记为待复查
                    self.upd = UpdState::Idle;
                    // v1.83：清单已变，旧的单包检查锁定一并作废
                    self.pending_check = None;
                    // v1.91：批量更新有包落盘，防抖刷新 apps 总大小
                    self.request_apps_total_refresh();
                }
                crate::log::info(format!("应用更新完成：成功 {ok}，失败 {fail}"));
                for l in &lines {
                    crate::log::info(format!("  {l}"));
                }
                self.apply = ApplyState::Done { ok, fail, lines };
                self.apply_rx = None;
                self.apply_prog = None;
                // FR-14.10：更新结束后补做排队的写操作
                self.flush_queue();
                // FR-08.16：失败自动重试一轮（attempts 已由上面的 Err 分支 +1）
                if !failed_ids.is_empty() && !self.retry_ran && self.write_gate().is_none() {
                    let retry: Vec<String> = failed_ids
                        .into_iter()
                        .filter(|id| {
                            self.catalog
                                .packages
                                .iter()
                                .find(|p| &p.id == id)
                                .and_then(|p| p.extra.get("update_fail"))
                                .and_then(|v| v.get("attempts"))
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0)
                                < 2
                        })
                        .collect();
                    if !retry.is_empty() {
                        self.retry_ran = true;
                        let limit = self.prefs.auto_update_limit_bytes();
                        self.status = format!("{} 个包失败，自动重试一次…", retry.len());
                        crate::log::info(format!("失败重试：{} 个包", retry.len()));
                        self.start_apply(ctx, retry, limit, false);
                    }
                }
            }
            Ok(Err(e)) => {
                crate::log::error(format!("应用更新失败：{e}"));
                self.status = format!("更新失败：{e}");
                self.apply = ApplyState::Failed(e);
                self.apply_rx = None;
                self.apply_prog = None;
                self.flush_queue();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.apply_rx = None,
        }
    }

    /// v1.76：worker 线程没回传结果时的提示文案。
    ///
    /// 以前只有一句「后台任务意外结束（线程已退出）」，日志里连刷几条也看不出
    /// 是哪个包出了问题；现在把仓库地址写进去，并指向日志目录。
    fn disconnected_msg(repo: &str) -> String {
        format!("后台任务意外结束：{repo} 没有回传结果（详见 data/logs）")
    }

    /// v1.25 一键导入：每帧收 worker 结果，落地登记，并维护测速。
    ///
    /// worker 只负责"下载 + 解压到 staging"，**清单只在这里改**：
    /// `catalog.json` 是单文件，两个线程各写各的必然互相覆盖。
    ///
    /// v1.45：一次可以收**多条**——并发上限来自设置里的"同时下载数量"，
    /// 每条各占下载中心里的一张卡，互不遮挡。
    fn poll_dls(&mut self, ctx: &egui::Context) {
        if self.dl.is_empty() {
            self.pump_jobs(ctx);
            return;
        }
        let mut ready: Vec<(usize, Result<ghimport::Imported, String>)> = Vec::new();
        for i in 0..self.dl.len() {
            let j = &mut self.dl[i];
            // v1.42：暂停中的任务线程已经退出，再 try_recv 只会拿到 Disconnected
            if j.fake || j.done.is_some() || j.paused {
                continue;
            }
            let sn = j.live.snap();
            // 测速：每 0.4 s 采一次，指数平滑，避免数字乱跳
            let now = Instant::now();
            let dt = now.duration_since(j.prev.0).as_secs_f64();
            if dt >= 0.4 {
                let inst = sn.got.saturating_sub(j.prev.1) as f64 / dt;
                j.speed = if j.speed <= 0.0 {
                    inst
                } else {
                    j.speed * 0.6 + inst * 0.4
                };
                j.prev = (now, sn.got);
            }
            if sn.phase.running() {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
            match j.rx.try_recv() {
                Ok(r) => ready.push((i, r)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    ready.push((i, Err(Self::disconnected_msg(&j.repo))))
                }
            }
        }
        for (i, got) in ready {
            let (cat, title) = (self.dl[i].cat.clone(), self.dl[i].title.clone());
            // v1.89：这条任务最终落成的包 id（失败/暂停时保持 None）
            let mut new_pkg_id: Option<String> = None;
            let res = match got {
                Ok(imp) => match self.commit_import(imp, &cat) {
                    Ok((id, name)) => {
                        new_pkg_id = Some(id);
                        Ok(name)
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            // v1.42：暂停不是失败——保留 staging 分片与续传记录，卡片挂成"已暂停"等用户点继续
            if res
                .as_ref()
                .err()
                .is_some_and(|e| e == crate::fetch::PAUSED)
            {
                if let Some(j) = self.dl.get_mut(i) {
                    j.paused = true;
                    j.speed = 0.0;
                    j.live.set_phase(ghimport::Phase::Paused);
                }
                self.toast = Some((format!("已暂停 {title}"), Instant::now()));
                crate::log::info(format!("GitHub 导入已暂停：{title}"));
                continue;
            }
            let cancelled = res.is_err() && self.dl[i].live.cancelled();
            if let Some(j) = self.dl.get_mut(i) {
                j.live.set_phase(if res.is_ok() {
                    ghimport::Phase::Done
                } else if cancelled {
                    ghimport::Phase::Cancelled
                } else {
                    ghimport::Phase::Failed
                });
                j.done = Some(res.clone());
                j.speed = 0.0;
                // v1.89：记下落成的包 id——下载中心的「打开目录」据此指到这个包的目录
                j.pkg_id = new_pkg_id.take();
                // v1.39：任务有了明确结果（成功 / 失败 / 取消），续传记录就该消失；
                // 只有"进程被直接杀掉"这种代码跑不到的情况才会留下记录
                if let Some(t) = j.journal.clone() {
                    resume::clear(&self.root, &t);
                }
            }
            let is_direct = self.dl[i].direct.is_some();
            match &res {
                Ok(name) if is_direct => {
                    self.status = format!("已从第三方地址拉取：{name}");
                    self.toast = Some((format!("已添加 {name}"), Instant::now()));
                    crate::log::info(format!("网络孤版拉取成功：{name}"));
                }
                Ok(name) => {
                    self.status = format!("已从 GitHub 导入：{name}");
                    self.toast = Some((format!("已导入 {name}"), Instant::now()));
                    crate::log::info(format!("GitHub 一键导入成功：{name}"));
                }
                Err(e) => {
                    if is_direct {
                        self.status = format!("第三方包拉取失败：{}", first_line(e));
                        self.toast = Some((format!("拉取失败：{}", first_line(e)), Instant::now()));
                        crate::log::warn(format!("网络孤版拉取失败：{title}：{e}"));
                    } else {
                        self.status = format!("GitHub 导入失败：{}", first_line(e));
                        self.toast = Some((format!("导入失败：{}", first_line(e)), Instant::now()));
                        crate::log::warn(format!("GitHub 一键导入失败：{title}：{e}"));
                    }
                }
            }
        }
        ctx.request_repaint();
        // v1.45：空出槽位就接着起下一个（导入 / 变体 / 更新共用一个闸门）
        self.pump_jobs(ctx);
    }

    /// v1.45：下载中心里某一条任务上的动作。
    fn apply_job_act(&mut self, ctx: &egui::Context, id: u64, act: JobAct) {
        if let Some(pos) = self.dl.iter().position(|j| j.id == id) {
            match act {
                JobAct::Pause => {
                    if !self.dl[pos].paused {
                        self.dl[pos].live.pause();
                        self.status = "正在暂停 GitHub 导入…".to_string();
                    }
                }
                JobAct::Resume => self.resume_import(ctx, id),
                JobAct::Cancel => {
                    if self.dl[pos].paused {
                        self.discard_import(id);
                    } else {
                        self.dl[pos]
                            .live
                            .cancel
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        self.status = "正在取消 GitHub 导入…".to_string();
                    }
                }
                JobAct::Drop => {
                    if self.dl[pos].done.is_some() {
                        self.dl.remove(pos);
                    }
                }
                JobAct::Retry => self.retry_job(ctx, id),
            }
            return;
        }
        if let Some(pos) = self.var.iter().position(|j| j.id == id) {
            match act {
                JobAct::Pause => {
                    if !self.var[pos].paused {
                        self.var[pos].live.pause();
                        self.status = "正在暂停下载…".to_string();
                    }
                }
                JobAct::Resume => self.resume_var(id),
                JobAct::Cancel => {
                    if self.var[pos].paused {
                        self.discard_var(id);
                    } else {
                        self.var[pos]
                            .live
                            .cancel
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        self.status = "正在取消下载…".to_string();
                    }
                }
                JobAct::Drop => {
                    if self.var[pos].done.is_some() {
                        self.var.remove(pos);
                    }
                }
                JobAct::Retry => self.retry_job(ctx, id),
            }
            return;
        }
        if let Some(pos) = self.upds.iter().position(|j| j.id == id) {
            match act {
                JobAct::Pause => {
                    // v1.59：更新也能暂停了——线程在下一个数据块处停手，分片保留
                    if !self.upds[pos].paused && self.upds[pos].done.is_none() {
                        self.upds[pos].live.pause();
                        self.status = "正在暂停更新…".to_string();
                    }
                }
                JobAct::Resume => self.resume_upd(ctx, id),
                JobAct::Cancel => {
                    if self.upds[pos].paused {
                        self.discard_upd(id);
                    } else if self.upds[pos].done.is_some() {
                        self.upds.remove(pos);
                    } else {
                        self.upds[pos]
                            .live
                            .cancel
                            .store(true, std::sync::atomic::Ordering::Relaxed);
                        self.status = "正在取消更新…".to_string();
                    }
                }
                JobAct::Drop => {
                    if self.upds[pos].done.is_some() {
                        self.upds.remove(pos);
                    }
                }
                JobAct::Retry => self.retry_job(ctx, id),
            }
        }
        // v1.62：动作一落到停机标志上就立刻重画，让"取消中…"这一帧马上出现在
        // 用户眼前——否则要等到下一次事件（鼠标移一下）才刷新，看着像没点上。
        ctx.request_repaint();
    }

    /// v1.92 B：失败任务重试走哪个入口的纯决策（无 UI / 无网络，便于回归）。
    /// 带 direct URL 的网络孤版任务走直链导入，其余按 GitHub 仓库导入。
    fn retry_route(direct: Option<&str>) -> RetryRoute {
        match direct {
            Some(url) => RetryRoute::NetImport(url.to_string()),
            None => RetryRoute::GhImport,
        }
    }

    /// v1.46：把一条**已结束且失败/被取消**的任务原样再提交一次。
    ///
    /// 三种任务的重来方式不同：导入要重跑 `ghimport`（继续用 `gh_queue` 排队），
    /// 其他版本直接重新起下载线程，软件库更新回到 `queue_update` 的统一闸门。
    /// 调不动（还在跑、或者已经成功）就直接返回，不产生重复任务。
    fn retry_job(&mut self, ctx: &egui::Context, id: u64) {
        if self.readonly {
            self.status = "只读模式：不能重试下载".to_string();
            return;
        }
        if let Some(pos) = self.dl.iter().position(|j| j.id == id) {
            let ok = matches!(self.dl[pos].done, Some(Err(_)));
            if !ok {
                return;
            }
            let repo = self.dl[pos].repo.clone();
            let cat = self.dl[pos].cat.clone();
            // v1.92 B：第三方直链（网络孤版）任务失败后，重试必须回到直链导入入口；
            // 以前无条件按 GitHub 仓库解析，整条 URL 被当成 owner/name 报错。
            // 与「继续」resume_import、「取消」discard_import 的分派保持一致。
            let direct = self.dl[pos].direct.clone();
            if let Some(j) = self.dl[pos].journal.clone() {
                resume::clear(&self.root, &j);
            }
            self.dl.remove(pos);
            match Self::retry_route(direct.as_deref()) {
                RetryRoute::NetImport(url) => {
                    crate::log::info(format!("重试网络孤版导入：{url}"));
                    self.start_net_import(ctx, &url, &cat);
                }
                RetryRoute::GhImport => {
                    crate::log::info(format!("重试 GitHub 导入：{repo}"));
                    self.spawn_gh_import(ctx, repo, cat);
                }
            }
            return;
        }
        if let Some(pos) = self.var.iter().position(|j| j.id == id) {
            let ok = matches!(self.var[pos].done, Some(Err(_)));
            if !ok {
                return;
            }
            // 失败时线程已经把半截文件删了；这里再兜一遍，保证从 0 开始
            let j = self.var.remove(pos);
            let dest = j.dir.join(&j.name);
            if let Some(t) = j.journal.clone() {
                resume::clear(&self.root, &t);
            }
            let _ = std::fs::remove_file(&dest);
            crate::log::info(format!("重试下载：{}", j.name));
            self.status = format!("重新下载 {}", j.name);
            self.spawn_var_dl(j.pkg_id, j.name, j.dir, j.archive, j.backup, j.asset, false);
            ctx.request_repaint();
            return;
        }
        if let Some(pos) = self.upds.iter().position(|j| j.id == id) {
            let ok = matches!(self.upds[pos].done, Some(Err(_)));
            if !ok {
                return;
            }
            let pkg_id = self.upds[pos].pkg_id.clone();
            let to = self.upds[pos].to_version.clone();
            if let Some(t) = self.upds[pos].journal.clone() {
                resume::clear(&self.root, &t);
            }
            self.upds.remove(pos);
            crate::log::info(format!("重试更新：{pkg_id} → {to}"));
            self.queue_update(pkg_id, to, ctx);
        }
    }

    /// v1.45：收"软件库更新"任务的结果。
    ///
    /// 后台线程不碰清单：它把改好的 `Catalog` 副本带回来，这里只摘出**这一个包**覆盖回主清单
    /// 再落盘——几个包同时下完也不会互相覆盖（`catalog.json` 是单文件）。
    fn poll_upds(&mut self, ctx: &egui::Context) {
        if self.upds.is_empty() {
            return;
        }
        let mut ready: Vec<(usize, UpdMsg)> = Vec::new();
        for i in 0..self.upds.len() {
            let j = &mut self.upds[i];
            if j.done.is_some() {
                continue;
            }
            // v1.75：暂停中的任务线程**已经退出**（`install` 收到 PAUSED 就收尾），
            // 再 `try_recv` 只会拿到 Disconnected，被下面判成"更新线程异常退出"——
            // 结果就是"点了暂停 → 立刻变成更新失败"，还会顺手把续传记录清掉。
            // `poll_dls` 早就跳过 paused 的，这里补上同一道。
            if j.paused {
                continue;
            }
            let sn = j.live.snap();
            let now = Instant::now();
            let dt = now.duration_since(j.prev.0).as_secs_f64();
            if dt >= 0.4 {
                let inst = sn.got.saturating_sub(j.prev.1) as f64 / dt;
                j.speed = if j.speed <= 0.0 {
                    inst
                } else {
                    j.speed * 0.6 + inst * 0.4
                };
                j.prev = (now, sn.got);
            }
            if sn.phase.running() {
                ctx.request_repaint_after(Duration::from_millis(150));
            }
            match j.rx.try_recv() {
                Ok(r) => ready.push((i, r)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    ready.push((i, Err("更新线程异常退出".to_string())))
                }
            }
        }
        for (i, got) in ready {
            let (pkg_id, name) = (self.upds[i].pkg_id.clone(), self.upds[i].name.clone());
            // v1.59：暂停不是失败——线程收到 `fetch::PAUSED` 就退出了，
            // 这里把任务留在原位标成"已暂停"，分片与续传记录都不动，等「继续」
            if matches!(&got, Err(e) if e == crate::fetch::PAUSED) {
                if let Some(j) = self.upds.get_mut(i) {
                    j.paused = true;
                    j.done = None;
                    j.speed = 0.0;
                    j.live.set_phase(ghimport::Phase::Paused);
                }
                self.status = format!("已暂停：{name}（已下的部分保留）");
                crate::log::info(format!("软件库更新暂停：{name}"));
                continue;
            }
            // v1.62：用户自己点的取消也是 Err("已取消")，别当"更新失败"报红——
            // 改标成"已取消"，顺手把这一包的分片目录清掉（和「取消并清理」同一个效果）
            // v1.75：判据只看错误串。以前还要求 `live.cancelled()` 为真，但「全部取消」
            // 里线程可能先自己收尾（halt 已置位、错误已回传），标志位晚一步才被读到，
            // 于是"用户主动取消"照样写成一行 [WARN] 更新失败。
            let cancelled = matches!(&got, Err(e) if e.contains("已取消"));
            if cancelled {
                let name = self.upds[i].name.clone();
                let pkg_id = self.upds[i].pkg_id.clone();
                if let Some(t) = self.upds[i].journal.clone() {
                    resume::clear(&self.root, &t);
                }
                let _ =
                    std::fs::remove_dir_all(self.root.join("data").join("staging").join(&pkg_id));
                if let Some(j) = self.upds.get_mut(i) {
                    j.done = Some(Err("已取消".to_string()));
                    j.speed = 0.0;
                    j.live.set_phase(ghimport::Phase::Cancelled);
                }
                self.status = format!("已取消：{name}");
                self.toast = Some((format!("已取消 {name}"), Instant::now()));
                crate::log::info(format!("软件库更新取消：{name}"));
                continue;
            }
            let res: Result<String, String> = match got {
                Ok((o, cat)) => match self.absorb_update(&pkg_id, &cat) {
                    Ok(()) => {
                        self.just_updated.insert(pkg_id.clone());
                        self.icons.clear();
                        self.rebuild();
                        // v1.91：单包更新落盘，防抖刷新 apps 总大小
                        self.request_apps_total_refresh();
                        // v1.45：更新完就从"可升级"列表里摘掉，别让它继续标着 old → new
                        if let Some(l) = self.lib.as_mut() {
                            l.rows.retain(|r| r.pkg_id != pkg_id);
                        }
                        Ok(format!(
                            "{} {} → {}（{}）",
                            o.status.label(),
                            if o.from.is_empty() { "—" } else { &o.from },
                            if o.to.is_empty() { "—" } else { &o.to },
                            o.message
                        ))
                    }
                    Err(e) => Err(e),
                },
                Err(e) => Err(e),
            };
            if let Some(j) = self.upds.get_mut(i) {
                j.done = Some(res.clone());
                j.speed = 0.0;
                j.live.set_phase(if res.is_ok() {
                    ghimport::Phase::Done
                } else {
                    ghimport::Phase::Failed
                });
                if let Some(t) = j.journal.clone() {
                    resume::clear(&self.root, &t);
                }
            }
            match &res {
                Ok(n) => {
                    self.status = format!("已更新：{name}　{n}");
                    self.toast = Some((format!("已更新 {name}"), Instant::now()));
                    crate::log::info(format!("软件库更新完成：{name}（{n}）"));
                }
                Err(e) => {
                    self.status = format!("更新失败：{name}：{}", first_line(e));
                    self.toast = Some((format!("更新失败：{name}"), Instant::now()));
                    crate::log::warn(format!("软件库更新失败：{name}：{e}"));
                }
            }
        }
        ctx.request_repaint();
        self.pump_jobs(ctx);
    }
    /// 起一个后台任务拉 GitHub release（点"提交"时调用）。返回是否已启动。
    ///
    /// 之所以用线程而不是真的另起进程：界面不卡、能拿进度、退出时随进程一起结束，
    /// 也不会在 U 盘里留下"用户看不懂的第二个 exe"。网络与解压全在 worker 里做，
    /// 主线程只画进度条。
    ///
    /// v1.41：**正在下时不再拒绝**——校验通过就排进 `gh_queue`，有空槽自动接着起。
    /// v1.45：并发上限来自设置（1..5，默认 3），不是"同时只能一个"。
    /// v1.55：带"下载清单里挑定的资产"的启动入口。
    ///
    /// `asset = None` 时与老行为一致（自动挑一个）；`asset = Some(名字)` 时
    /// 只下这个文件，`suffix` 用来给包名加「（安装版）」这类区分同名包。
    fn start_gh_import_asset(
        &mut self,
        ctx: &egui::Context,
        url: &str,
        cat: String,
        asset: Option<String>,
        suffix: String,
    ) -> bool {
        if self.readonly {
            self.status = "只读模式：不能新建软件包".to_string();
            return false;
        }
        let repo = match ghimport::parse_repo(url) {
            Ok(r) => r,
            Err(e) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.err = e.clone();
                }
                self.status = format!("GitHub 地址有误：{}", first_line(&e));
                return false;
            }
        };
        if ghimport::parse_repo(&repo).is_err() {
            return false;
        }
        let running: Vec<(String, Option<String>)> = self
            .dl
            .iter()
            .filter(|d| d.done.is_none())
            .map(|d| (d.repo.clone(), d.asset.clone()))
            .collect();
        let slot = self.running_n() < self.max_dl();
        let queued = GhQueued {
            repo: repo.clone(),
            cat,
            asset,
            suffix,
        };
        match queue_plan(
            &running,
            &self.gh_queue,
            &repo,
            queued.asset.as_deref(),
            slot,
        ) {
            QueuePlan::Duplicate => {
                self.status = format!("{repo} 已经在下载或排队中，不重复添加");
                self.toast = Some((format!("{repo} 已在队列"), Instant::now()));
                self.show_dl = true;
                true
            }
            QueuePlan::Enqueue => {
                self.gh_queue.push_back(queued);
                let n = self.gh_queue.len();
                self.status = format!("已排队：{repo}（排在 {n} 个之后，有空位就自动开始）");
                self.toast = Some((format!("已排队 {repo}"), Instant::now()));
                self.show_dl = true;
                crate::log::info(format!("GitHub 导入排队：{repo}（队列 {n}）"));
                self.save_queue();
                self.pump_jobs(ctx);
                ctx.request_repaint();
                true
            }
            QueuePlan::Start => self.spawn_gh_import_q(ctx, queued),
        }
    }

    /// v1.42：暂停中的一键导入点「继续」——重新拉起同一个 repo。
    ///
    /// 不另写一套"接着写"的线程：`fetch` 会拿磁盘上的分片长度当起点、带 `Range` 请求，
    /// 所以"从头再跑一遍这个任务"本身就是续传。
    fn resume_import(&mut self, ctx: &egui::Context, id: u64) {
        let Some(pos) = self.dl.iter().position(|j| j.id == id) else {
            return;
        };
        if !self.dl[pos].paused {
            return;
        }
        let direct = self.dl[pos].direct.clone();
        let (repo, cat, asset, suffix, title) = match self.dl[pos].journal.clone() {
            Some(resume::Task::GhImport {
                repo,
                cat,
                asset,
                suffix,
            }) => (repo, cat, asset, suffix, self.dl[pos].title.clone()),
            _ => {
                self.status = "续传信息缺失，已重新排队".to_string();
                self.dl.remove(pos);
                return;
            }
        };
        self.dl.remove(pos);
        // v1.60：网络孤版任务直接按地址重起，不进 GitHub 队列
        if let Some(url) = direct {
            self.start_net_import(ctx, &url, &cat);
            self.status = format!("继续下载：{title}（从断点接着下）");
            crate::log::info(format!("继续已暂停的网络孤版拉取：{title}"));
            return;
        }
        self.spawn_gh_import_q(
            ctx,
            GhQueued {
                repo,
                cat,
                asset,
                suffix,
            },
        );
        self.status = format!("继续下载：{title}（从断点接着下）");
        crate::log::info(format!("继续已暂停的 GitHub 导入：{title}"));
    }

    /// v1.42：放弃一条暂停中的一键导入——续传记录与 staging 分片一起清掉
    fn discard_import(&mut self, id: u64) {
        let Some(pos) = self.dl.iter().position(|j| j.id == id) else {
            return;
        };
        let Some(resume::Task::GhImport { repo, asset, .. }) = self.dl[pos].journal.clone() else {
            self.dl.remove(pos);
            return;
        };
        if let Some(t) = &self.dl[pos].journal {
            resume::clear(&self.root, t);
        }
        // v1.60：网络孤版的分片在 data/staging/net-*，清法不同
        if let Some(url) = self.dl[pos].direct.clone() {
            crate::netpkg::drop_partial(&self.root, &url);
            self.dl.remove(pos);
            self.status = format!("已取消并清理：{url}（分片已删）");
            crate::log::info(format!("取消网络孤版拉取并清分片：{url}"));
            return;
        }
        crate::ghimport::drop_partial_asset(&self.root, &repo, asset.as_deref());
        self.dl.remove(pos);
        self.status = format!("已取消并清理：{repo}（分片已删）");
        crate::log::info(format!("取消暂停中的 GitHub 导入并清分片：{repo}"));
    }

    /// v1.42：暂停中的"其他版本"下载点「继续」
    fn resume_var(&mut self, id: u64) {
        let Some(pos) = self.var.iter().position(|j| j.id == id) else {
            return;
        };
        if !self.var[pos].paused {
            return;
        }
        let j = self.var.remove(pos);
        self.spawn_var_dl(
            j.pkg_id,
            j.name.clone(),
            j.dir,
            j.archive,
            j.backup,
            j.asset,
            true,
        );
        self.status = format!("继续下载：{}（从断点接着下）", j.name);
        crate::log::info(format!("继续已暂停的版本下载：{}", j.name));
    }

    /// v1.42：放弃一条暂停中的"其他版本"下载——删分片、清记录、备份送回原位
    fn discard_var(&mut self, id: u64) {
        let Some(pos) = self.var.iter().position(|j| j.id == id) else {
            return;
        };
        let j = self.var.remove(pos);
        let dest = j.dir.join(&j.name);
        let _ = std::fs::remove_file(&dest);
        if let Some(b) = &j.backup
            && !dest.exists()
        {
            let _ = std::fs::rename(b, &dest);
        }
        if let Some(t) = &j.journal {
            resume::clear(&self.root, t);
        }
        self.status = format!("已取消并清理：{}", j.name);
        crate::log::info(format!("取消暂停中的版本下载并清分片：{}", j.name));
    }

    /// v1.45：同时下载数量的上限（设置里 1..5，默认 3）
    fn max_dl(&self) -> usize {
        (self.prefs.max_dl.clamp(1, 5)) as usize
    }

    /// v1.45：当前占着槽位的任务数（暂停中的不算——它的线程早就退了）
    fn running_n(&self) -> usize {
        let a = self
            .dl
            .iter()
            .filter(|j| j.done.is_none() && !j.paused && !j.fake)
            .count();
        let b = self
            .var
            .iter()
            .filter(|j| j.done.is_none() && !j.paused)
            .count();
        let c = self
            .upds
            .iter()
            .filter(|j| j.done.is_none() && !j.paused)
            .count();
        let d = usize::from(matches!(self.apply, ApplyState::Running { .. }));
        a + b + c + d
    }

    /// v1.45：有空槽就把排队的东西起起来。
    ///
    /// 取用顺序：先是落盘的导入队列（`gh_queue`），再是变体 / 更新的内存待办（`pend`）。
    /// 导入排前面是因为它会写 `data/queue.json`，用户关掉程序也还惦记着。
    fn pump_jobs(&mut self, ctx: &egui::Context) {
        if self.readonly || self.shot.is_some() {
            return;
        }
        let running_before = self.running_n();
        let mut guard = 0usize;
        while self.running_n() < self.max_dl() {
            guard += 1;
            if guard > 32 {
                break;
            }
            if let Some(q) = self.gh_queue.pop_front() {
                // v1.44：出队即落盘——这一条已经转进 `resume/`（或直接失败），
                // 队列文件里就不该再有它，否则下次启动会重复导一遍
                self.save_queue();
                let label = q.repo.clone();
                if !self.spawn_gh_import_q(ctx, q) {
                    crate::log::warn(format!("队列里的 GitHub 导入起不来，已丢弃：{label}"));
                }
                continue;
            }
            let Some(p) = self.pend.pop_front() else {
                break;
            };
            match p {
                Pend::Var {
                    pkg_id,
                    name,
                    dir,
                    archive,
                    backup,
                    asset,
                } => self.spawn_var_dl(pkg_id, name, dir, archive, backup, asset, false),
                Pend::Upd { pkg_id, to } => self.spawn_upd_job(ctx, pkg_id, to),
            }
        }
        // v1.84：只有这一帧真的起了新任务才请求重绘。以前这行是无条件的，
        // 于是「空闲也按刷新率连轴重绘」——实测 120 帧/秒、单核 12%~25%。
        if self.running_n() > running_before {
            ctx.request_repaint();
        }
    }

    /// v1.45：起一条"软件库更新"任务。
    ///
    /// 线程里跑 `install::update_package`，但**不落清单**（`save=false`）：清单回到 UI 线程
    /// 合并后统一保存，这样几个包同时下完也不会互相覆盖 `catalog.json`。
    fn spawn_upd_job(&mut self, ctx: &egui::Context, pkg_id: String, to: String) {
        // v1.66：这一条是不是"新一批"的第一条？判据是此刻一条更新都没在跑。
        // 「全部更新」一次排 5 个时，只有第一条会推进批次号——后面几条入队时
        // `upds` 里已经有活跃任务，于是自然归到同一批。
        if !self.upds.iter().any(|j| j.done.is_none()) {
            self.upd_batch = self.upd_batch.wrapping_add(1);
        }
        let batch = self.upd_batch;
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            self.status = format!("更新排队项失效：清单里没有 {pkg_id}");
            return;
        };
        let name = self.catalog.packages[idx].name.clone();
        let root = self.root.clone();
        let token = crate::cred::load_token(&root);
        let mirrors = self.prefs.mirrors.clone();
        let cat0 = self.catalog.clone();
        // v1.47：这个包更新时留不留旧版本
        let keep_old = self.catalog.packages[idx]
            .extra
            .get("keep_old")
            .and_then(|v| v.as_bool())
            .unwrap_or(self.prefs.keep_old);
        let live = std::sync::Arc::new(ghimport::Live::new());
        live.set(ghimport::Phase::Download, 0, 0, "准备更新");
        let journal = resume::Task::Update {
            pkg_id: pkg_id.clone(),
            name: name.clone(),
        };
        if let Err(e) = resume::save(&root, &journal) {
            crate::log::warn(format!("写续传记录失败（该包不可续传）：{e}"));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let live_w = live.clone();
        let pkg_w = pkg_id.clone();
        std::thread::spawn(move || {
            let mut cat = cat0;
            // `report` 与 `progress` 是两个闭包，共用一个"当前步骤"字符串
            let step = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let step_r = step.clone();
            let mut rep = move |s: &str| {
                if let Ok(mut g) = step_r.lock() {
                    *g = s.to_string();
                }
            };
            let step_p = step.clone();
            let r = crate::install::update_package(
                &root,
                &mut cat,
                &pkg_w,
                token.as_deref(),
                false,
                512 << 20,
                &mirrors,
                // v1.59：更新任务一律按"续传模式"跑——暂停时分片要留着，
                // 「继续」重新起线程时 fetch 会带 Range 从断点接着下
                true,
                crate::net::Halt::new(&live_w.pause, &live_w.cancel),
                &mut |n, total| {
                    let hint = step_p.lock().map(|g| g.clone()).unwrap_or_default();
                    live_w.set(
                        ghimport::Phase::Download,
                        n,
                        total,
                        if hint.is_empty() {
                            "下载中".to_string()
                        } else {
                            hint
                        },
                    );
                },
                false,
                keep_old,
                &mut rep,
            );
            let out = match r {
                Ok(o) => {
                    // v1.83：装完顺手把简介刷成上游的——更新一个包，卡片简介跟着新，
                    // 不用等下一次整包同步。失败静默，不影响这次更新的结论。
                    if sync_desc_after_update(&root, &mut cat, &pkg_w) {
                        crate::log::info(format!("更新后简介已同步：{pkg_w}"));
                    }
                    Ok((o, cat))
                }
                Err(e) => {
                    if e == crate::fetch::PAUSED {
                        live_w.set_phase(ghimport::Phase::Paused);
                    }
                    Err(e)
                }
            };
            let _ = tx.send(out);
        });
        let id = self.next_task_id();
        self.upds.push(UpdJob {
            id,
            pkg_id,
            name: name.clone(),
            to_version: to,
            live,
            rx,
            t0: Instant::now(),
            prev: (Instant::now(), 0),
            speed: 0.0,
            done: None,
            journal: Some(journal),
            paused: false,
            batch,
        });
        self.status = format!("开始更新：{name}");
        crate::log::info(format!("软件库更新开始：{name}"));
        ctx.request_repaint();
    }

    /// v1.59：把一条**已暂停**的更新任务接着跑。
    ///
    /// 不另写"续写"逻辑：`fetch` 拿 staging 里分片的长度当起点、带 `Range` 请求，
    /// 所以"用同一个任务再起一遍线程"本身就是断点续传。任务 id 保持不变，
    /// 下载中心那张卡片、面板那一行都还在原位，只有进度从头继续涨。
    fn resume_upd(&mut self, ctx: &egui::Context, id: u64) {
        let Some(pos) = self.upds.iter().position(|j| j.id == id) else {
            return;
        };
        if !self.upds[pos].paused {
            return;
        }
        let pkg_id = self.upds[pos].pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            self.status = format!("继续失败：清单里没有 {pkg_id}");
            return;
        };
        let keep_old = self.catalog.packages[idx]
            .extra
            .get("keep_old")
            .and_then(|v| v.as_bool())
            .unwrap_or(self.prefs.keep_old);
        let name = self.upds[pos].name.clone();
        let root = self.root.clone();
        let token = crate::cred::load_token(&root);
        let mirrors = self.prefs.mirrors.clone();
        let cat0 = self.catalog.clone();
        // 新开一个 Live：暂停/取消两个开关是原子量，沿用旧的会一上来就被判成"已暂停"
        let live = std::sync::Arc::new(ghimport::Live::new());
        live.set(ghimport::Phase::Download, 0, 0, "继续下载");
        let live_w = live.clone();
        let pkg_w = pkg_id.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cat = cat0;
            let step = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let step_r = step.clone();
            let mut rep = move |s: &str| {
                if let Ok(mut g) = step_r.lock() {
                    *g = s.to_string();
                }
            };
            let step_p = step.clone();
            let r = crate::install::update_package(
                &root,
                &mut cat,
                &pkg_w,
                token.as_deref(),
                false,
                512 << 20,
                &mirrors,
                true,
                crate::net::Halt::new(&live_w.pause, &live_w.cancel),
                &mut |n, total| {
                    let hint = step_p.lock().map(|g| g.clone()).unwrap_or_default();
                    live_w.set(
                        ghimport::Phase::Download,
                        n,
                        total,
                        if hint.is_empty() {
                            "续传中".to_string()
                        } else {
                            hint
                        },
                    );
                },
                false,
                keep_old,
                &mut rep,
            );
            let out = match r {
                Ok(o) => {
                    // v1.83：装完顺手把简介刷成上游的——更新一个包，卡片简介跟着新，
                    // 不用等下一次整包同步。失败静默，不影响这次更新的结论。
                    if sync_desc_after_update(&root, &mut cat, &pkg_w) {
                        crate::log::info(format!("更新后简介已同步：{pkg_w}"));
                    }
                    Ok((o, cat))
                }
                Err(e) => {
                    if e == crate::fetch::PAUSED {
                        live_w.set_phase(ghimport::Phase::Paused);
                    }
                    Err(e)
                }
            };
            let _ = tx.send(out);
        });
        let j = &mut self.upds[pos];
        j.live = live;
        j.rx = rx;
        j.t0 = Instant::now();
        j.prev = (Instant::now(), 0);
        j.speed = 0.0;
        j.paused = false;
        self.status = format!("继续更新：{name}（从已下的部分接着下）");
        crate::log::info(format!("软件库更新继续：{name}"));
        ctx.request_repaint();
    }

    /// v1.59：彻底丢掉一条更新任务（已暂停时点「取消」走这里）。
    ///
    /// 分片和续传记录一起清，避免下次启动被"没做完的更新"自动接着跑。
    fn discard_upd(&mut self, id: u64) {
        let Some(pos) = self.upds.iter().position(|j| j.id == id) else {
            return;
        };
        let j = self.upds.remove(pos);
        if let Some(t) = &j.journal {
            resume::clear(&self.root, t);
        }
        let _ = std::fs::remove_dir_all(self.root.join("data").join("staging").join(&j.pkg_id));
        self.status = format!("已取消更新：{}", j.name);
        crate::log::info(format!("软件库更新取消：{}", j.name));
    }

    /// v1.45：任务 id 自增（卡片操作靠它定位，不靠下标——清掉一条别的不能串号）
    fn next_task_id(&mut self) -> u64 {
        self.task_seq += 1;
        self.task_seq
    }

    /// v1.45：把一条更新任务的清单结果合并回主清单并落盘。
    fn absorb_update(&mut self, pkg_id: &str, cat: &crate::model::Catalog) -> Result<(), String> {
        if let Some(np) = cat.packages.iter().find(|p| p.id == pkg_id)
            && let Some(lp) = self.catalog.packages.iter_mut().find(|p| p.id == pkg_id)
        {
            *lp = np.clone();
        }
        self.catalog
            .save(&self.root)
            .map(|_| ())
            .map_err(|e| format!("清单保存失败：{e}"))
    }

    /// v1.44：把当前队列整体写成 `<root>/data/queue.json`。
    ///
    /// 只在队列真的变了的时候被调用（入队 / 出队 / 移出 / 清空 / 启动恢复后），
    /// 不放在每帧里——一次落盘一次 rename，别让 U 盘跟着空转。
    /// 只读模式与 `--shot` 一律不写：前者写不了，后者不该改动用户的数据。
    fn save_queue(&mut self) {
        if self.readonly || self.shot.is_some() {
            return;
        }
        let items: Vec<crate::queue::Item> = self
            .gh_queue
            .iter()
            .map(|q| crate::queue::Item {
                repo: q.repo.clone(),
                cat: q.cat.clone(),
                asset: q.asset.clone(),
                suffix: q.suffix.clone(),
            })
            .collect();
        let n = items.len();
        match crate::queue::save(&self.root, &items) {
            Ok(()) => {
                if n > 0 {
                    crate::log::info(format!("队列已落盘：{n} 项"));
                }
            }
            Err(e) => crate::log::warn(format!("队列落盘失败（本次退出会丢排队项）：{e}")),
        }
    }

    /// v1.55：清单里是否已经装过这个仓库的这个资产。
    ///
    /// `asset = None` 时只看仓库（老队列文件没有资产字段）；
    /// 有资产时要求 `package_source.asset_include` 对得上，这样同一仓库的
    /// 安装版 + 便携版才能各算一条。
    fn already_installed(&self, repo: &str, asset: Option<&str>) -> bool {
        self.catalog.packages.iter().any(|p| {
            let src = p.extra.get("package_source");
            let same_repo = src
                .and_then(|v| v.get("repo"))
                .and_then(|v| v.as_str())
                .is_some_and(|r| r.eq_ignore_ascii_case(repo));
            if !same_repo {
                return false;
            }
            match asset {
                None => true,
                Some(a) => src
                    .and_then(|v| v.get("asset_include"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case(a)),
            }
        })
    }

    /// v1.44：启动时把上次没开始的排队项接回来，并立刻试着起队头。
    ///
    /// 顺序上排在 [`Self::resume_pending`] 之后：那条"下到一半"的会先占住槽位，
    /// 队列头就自然等到有空位再接力（`pump_jobs` 本来就会看 `running_n`）。
    /// 已经在清单里装好的 repo 直接把排队项丢掉——多半是上次已经装完、只是队列文件没来得及清。
    fn restore_queue(&mut self, ctx: &egui::Context) {
        let items = crate::queue::load(&self.root);
        if items.is_empty() {
            return;
        }
        let mut kept = 0usize;
        let mut skipped = 0usize;
        for it in items {
            // v1.55：判定"已装过"要看资产——同一仓库选了安装版 + 便携版时，
            // 只按 repo 判会把第二条也当已完成跳过。
            let installed = self.already_installed(&it.repo, it.asset.as_deref());
            if installed
                || self
                    .gh_queue
                    .iter()
                    .any(|q| q.repo == it.repo && q.asset == it.asset)
            {
                skipped += 1;
                crate::log::info(format!("排队项已存在，跳过：{}（{skipped}）", it.repo));
                continue;
            }
            self.gh_queue.push_back(GhQueued {
                repo: it.repo,
                cat: it.cat,
                asset: it.asset,
                suffix: it.suffix,
            });
            kept += 1;
        }
        if kept > 0 {
            crate::log::info(format!("恢复排队 {kept} 项（跳过 {skipped} 项）"));
            self.status = format!("已恢复上次的排队 {kept} 项，继续接着拉");
            self.show_dl = true;
        }
        // 跳过项要从文件里清掉，否则每次启动都白扫一遍
        self.save_queue();
        // 只读模式下只把队列"显示"出来，不动手——起任务会被 write_gate 挡回去，
        // 白白把队头弹掉还留在文件里，反而更乱
        if !self.readonly {
            self.pump_jobs(ctx);
        }
    }

    /// 真正起线程：repo 已校验过
    fn spawn_gh_import(&mut self, ctx: &egui::Context, repo: String, cat: String) -> bool {
        self.spawn_gh_import_q(
            ctx,
            GhQueued {
                repo,
                cat,
                asset: None,
                suffix: String::new(),
            },
        )
    }

    /// v1.60：网络孤版——从一个第三方固定地址把整包拉下来并登记。
    ///
    /// 与 GitHub 导入共用同一个下载中心、同一个槽位闸门、同一套暂停/继续/取消；
    /// 区别只有两处：worker 换成 `netpkg::fetch`，登记时写 `direct` 来源 + 大小基线。
    fn start_net_import(&mut self, ctx: &egui::Context, url: &str, cat: &str) -> bool {
        let url = url.trim().to_string();
        if !crate::netpkg::looks_like_file(&url) {
            self.status = "这不是一个软件包地址：要 http(s) 开头、以 .zip / .exe / .7z 结尾".into();
            return false;
        }
        if let Some(name) = crate::netpkg::existing(&self.catalog, &url) {
            self.status = format!("这个地址已经在库里了（{name}），不用再拉一次");
            self.toast = Some((format!("已在库：{name}"), Instant::now()));
            return false;
        }
        let root = self.root.clone();
        let live = std::sync::Arc::new(ghimport::Live::new());
        let live_w = live.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        // 续传记录沿用导入那一套：repo 字段放整条地址，重启后能凭它接着下
        let journal = resume::Task::GhImport {
            repo: url.clone(),
            cat: cat.to_string(),
            asset: None,
            suffix: String::new(),
        };
        if let Err(e) = resume::save(&self.root, &journal) {
            crate::log::warn(format!("写续传记录失败（本次下载不可续传）：{e}"));
        }
        let url_w = url.clone();
        std::thread::spawn(move || {
            let r = crate::netpkg::fetch(&url_w, &root, &[], &live_w);
            let _ = tx.send(r);
        });
        let id = self.next_task_id();
        let title = format!(
            "{} · {}",
            crate::netpkg::guess_name(&url),
            crate::netpkg::host_of(&url)
        );
        self.dl.push(DlJob {
            id,
            repo: url.clone(),
            title,
            cat: cat.to_string(),
            asset: Some(crate::netpkg::file_name(&url)),
            live,
            rx,
            t0: Instant::now(),
            prev: (Instant::now(), 0),
            speed: 0.0,
            done: None,
            fake: false,
            journal: Some(journal),
            paused: false,
            direct: Some(url.clone()),
            pkg_id: None,
        });
        self.show_dl = true;
        self.status = format!("正在从 {} 拉取软件包…", crate::netpkg::host_of(&url));
        crate::log::info(format!("网络孤版导入：{url}"));
        ctx.request_repaint();
        true
    }

    /// v1.55：真正起线程——带上用户挑定的资产（`None` = 自动挑）。
    fn spawn_gh_import_q(&mut self, ctx: &egui::Context, q: GhQueued) -> bool {
        let want = q.want();
        let GhQueued {
            repo,
            cat,
            asset,
            suffix,
        } = q;
        let token = crate::cred::load_token(&self.root);
        let mirrors = self.prefs.mirrors.clone();
        let root = self.root.clone();
        let live = std::sync::Arc::new(ghimport::Live::new());
        let live_w = live.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        // v1.39：先写断点续传记录再起线程——顺序反过来的话，
        // "线程已经在写盘、记录还没落下"这段被关掉就再也补不回来了
        let journal = resume::Task::GhImport {
            repo: repo.clone(),
            cat: cat.clone(),
            asset: asset.clone(),
            suffix: suffix.clone(),
        };
        if let Err(e) = resume::save(&self.root, &journal) {
            crate::log::warn(format!("写续传记录失败（本次下载不可续传）：{e}"));
        }
        let repo_w = repo.clone();
        std::thread::spawn(move || {
            let r = ghimport::run_with(
                &repo_w,
                &root,
                token.as_deref(),
                &mirrors,
                &live_w,
                want.as_ref(),
            );
            let _ = tx.send(r);
        });
        let id = self.next_task_id();
        let title = match &asset {
            Some(a) => format!("{repo} · {a}"),
            None => format!("{repo} · 最新 release"),
        };
        self.dl.push(DlJob {
            id,
            repo: repo.clone(),
            title,
            cat,
            asset,
            live,
            rx,
            t0: Instant::now(),
            prev: (Instant::now(), 0),
            speed: 0.0,
            done: None,
            fake: false,
            journal: Some(journal),
            paused: false,
            direct: None,
            pkg_id: None,
        });
        self.show_dl = true;
        self.status = format!("正在从 GitHub 拉取 {repo} …");
        crate::log::info(format!("GitHub 一键导入：{repo}"));
        ctx.request_repaint();
        true
    }

    /// 把 staging 里的产物搬进 `apps/<分类>/<id>/` 并登记进清单。
    ///
    /// 真正的落盘在 `ghimport::add_imported`（CLI `--gh-add` 走同一份代码），
    /// 这里只补界面侧的状态：来源标记、图标缓存、列表重建。
    /// v1.89：返回 `(包 id, 包名)`——包 id 给下载中心定位「打开目录」用。
    fn commit_import(
        &mut self,
        imp: ghimport::Imported,
        cat_id: &str,
    ) -> Result<(String, String), String> {
        if self.readonly {
            return Err("只读模式，不能写入".to_string());
        }
        // v1.60：网络孤版（第三方直链）带回了上游探测结果，登记成 direct 来源的包，
        // 并把这次的大小当更新基线；GitHub 导入照旧走 add_imported
        let is_net = imp.probe.is_some();
        let url = imp.homepage.clone();
        let (id, name) = if is_net {
            crate::netpkg::add_imported(&self.root, &mut self.catalog, imp, cat_id, &url)?
        } else {
            ghimport::add_imported(&self.root, &mut self.catalog, imp, cat_id)?
        };
        self.origin = Origin::Local;
        self.icons.clear();
        self.rebuild();
        self.just_updated.insert(id.clone());
        // v1.90.1：导入即量一次真实体积，避免大小列新包先显示「—」（与变体下载同一套口径）
        self.refresh_pkg_size(&id);
        // v1.91：新包落盘，固定盘防抖刷新状态栏 apps 总大小（U 盘按策略不自动重扫）
        self.request_apps_total_refresh();
        Ok((id, name))
    }

    /// v1.25：下载详情窗口（点状态栏进度条弹出）。
    ///
    /// v1.37：顶栏下载按钮的角标数据 —— (进行中数, 已结束数, 最靠前那条的进度)
    ///
    /// v1.62：`with_upds=false` 时不统计整包更新。状态栏原来把更新任务同时算进
    /// "下载 N 项"和"更新 N/M 包"两条里，同一批画了两条进度，看着像重复；
    /// 现在状态栏的下载条只管导入/其他版本，更新走自己那条。
    fn dl_summary(&self, with_upds: bool) -> (usize, usize, f32) {
        let mut act = 0usize;
        let mut fin = 0usize;
        // v1.41：排队等着的也算"进行中"，否则角标在排队时一个都不亮，用户以为没点上
        act += self.gh_queue.len() + self.pend.len();
        let mut frac = 0.0f32;
        let mut any = false;
        for j in &self.dl {
            if j.done.is_none() && !j.paused && !j.fake {
                act += 1;
                let sn = j.live.snap();
                let f = if sn.total > 0 && sn.phase != ghimport::Phase::Api {
                    (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                // 几条一起下时，角标那条细线取"跑得最靠前"的，别让最慢的拖成一条不动
                frac = if any { frac.max(f) } else { f };
                any = true;
            } else if !j.fake {
                fin += 1;
            }
        }
        for j in &self.var {
            if j.done.is_none() && !j.paused {
                act += 1;
                let sn = j.live.snap();
                let f = if sn.total > 0 {
                    (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                frac = if any { frac.max(f) } else { f };
                any = true;
            } else {
                fin += 1;
            }
        }
        if with_upds {
            for j in &self.upds {
                if j.done.is_none() && !j.paused {
                    act += 1;
                    let sn = j.live.snap();
                    let f = if sn.total > 0 {
                        (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    frac = if any { frac.max(f) } else { f };
                    any = true;
                } else {
                    fin += 1;
                }
            }
        }
        if matches!(self.apply, ApplyState::Running { .. })
            && let Some(pr) = &self.apply_prog
        {
            act += 1;
            let sn = pr.snap();
            let f = if sn.total > 0 {
                sn.done as f32 / sn.total as f32
            } else {
                0.0
            };
            frac = if any { frac.max(f) } else { f };
        }
        (act, fin, frac)
    }

    /// v1.69：`--fake-ms` 的假任务到点收尾（只服务于"目检自动收起下载中心"）。
    fn poll_fake_finish(&mut self, ctx: &egui::Context) {
        let Some(t) = self.fake_finish_at else {
            return;
        };
        let now = Instant::now();
        if now < t {
            ctx.request_repaint_after(t - now);
            return;
        }
        self.fake_finish_at = None;
        for j in self.dl.iter_mut().filter(|j| j.done.is_none()) {
            let sn = j.live.snap();
            j.live.set(
                ghimport::Phase::Unpack,
                sn.total,
                sn.total,
                "已解压，等待登记".to_string(),
            );
            j.done = Some(Ok(format!("demo/proj{}", j.id)));
        }
        crate::log::info("假任务收尾（--fake-ms）");
    }

    /// v1.69：下载全部结束就自动收起下载中心。
    ///
    /// 只在**边沿**上触发（这一帧从「还有活干」变成「全干完」）：否则用户手动打开
    /// 下载中心看历史记录时会被立刻关掉。未收尾的暂停任务不算"干完"——暂停时
    /// 窗口得留着让人点「继续」。留 1.2 s 缓冲，让「已导入 / 已更新」这行看得见。
    fn poll_dl_autoclose(&mut self, ctx: &egui::Context) {
        let any_pause = self.dl.iter().any(|j| j.paused)
            || self.var.iter().any(|j| j.paused)
            || self.upds.iter().any(|j| j.paused);
        let (act, _, _) = self.dl_summary(true);
        let (prev, arm) = autoclose_step(self.dl_prev_active, act, any_pause, self.show_dl);
        self.dl_prev_active = prev;
        if arm {
            crate::log::info("下载收尾：1.2 s 后自动收起下载中心");
            self.dl_close_at = Some(Instant::now() + std::time::Duration::from_millis(1200));
        } else if act > 0 || any_pause {
            // 又开新活了：撤销还没到点的关闭
            self.dl_close_at = None;
        }
        if let Some(t) = self.dl_close_at {
            let now = Instant::now();
            if now >= t {
                self.show_dl = false;
                self.dl_close_at = None;
                crate::log::info("下载全部结束，自动收起下载中心");
                // v1.87：临时区只用来下载，活干完就清——各任务自己也会清，这里兜底扫一遍
                // 空目录与超过 6 小时的残渣（暂停续传的分片在 6 小时内不会被碰）
                self.sweep_staging();
            } else {
                ctx.request_repaint_after(t - now);
            }
        }
    }

    /// v1.87：清掉下载临时区（`data/staging`）里的空目录与过期残渣。
    ///
    /// 成品搬进 apps 之后，各任务自己的清理逻辑已经会删掉自己的目录；这里只兜底处理
    /// "删漏的"，规则保守：**只删空目录**，以及最后修改超过 6 小时的条目——
    /// 正在下载 / 暂停等续传的分片都在 6 小时内，绝不会被误删。
    fn sweep_staging(&self) {
        let root = self.root.join("data").join("staging");
        let Ok(rd) = std::fs::read_dir(&root) else {
            return;
        };
        let now = std::time::SystemTime::now();
        for e in rd.flatten() {
            let p = e.path();
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|d| d.as_secs() > 6 * 3600);
            let is_dir = p.is_dir();
            let empty_dir = is_dir
                && std::fs::read_dir(&p)
                    .map(|mut i| i.next().is_none())
                    .unwrap_or(false);
            if empty_dir || old {
                let _ = if is_dir {
                    std::fs::remove_dir_all(&p)
                } else {
                    std::fs::remove_file(&p)
                };
            }
        }
    }

    /// v1.46：顶栏下载角标要提示的"失败数"（用户主动取消的不算，免得吓人）。
    ///
    /// 以前角标在没有进行中的任务时会显示"已完成条数"，于是全部下完之后
    /// 数字停在那儿不动，看着像是"还有这么多没下"——改成只统计真失败、可重试的。
    fn dl_bad(&self) -> usize {
        // 三类任务的 Ok 类型不同（导入给名字、变体给落点路径、更新给摘要），只看 Err 就统一
        fn bad<T>(done: &Option<Result<T, String>>) -> bool {
            matches!(done, Some(Err(e)) if e != crate::fetch::PAUSED)
        }
        self.dl.iter().filter(|j| bad(&j.done)).count()
            + self.var.iter().filter(|j| bad(&j.done)).count()
            + self.upds.iter().filter(|j| bad(&j.done)).count()
    }

    /// v1.45：状态栏用的一行汇总（进行中+排队、暂停中、已完成）。
    ///
    /// v1.62：不含整包更新——更新在状态栏有自己那条「更新 N/M 包」，算进来就会
    /// 同一批画两条，用户看到的"重复进度"就是这个。
    fn dl_counts(&self) -> (usize, usize, usize) {
        let (act, fin, _) = self.dl_summary(false);
        let paused = self
            .dl
            .iter()
            .filter(|j| j.paused && j.done.is_none() && !j.fake)
            .count()
            + self
                .var
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .count();
        (act.saturating_sub(paused), paused, fin)
    }

    /// v1.45：状态栏那条进度条取"最靠前的一条"的进度（同样不含整包更新，见 `dl_counts`）。
    fn dl_overall(&self) -> f32 {
        self.dl_summary(false).2
    }

    /// v1.59：软件库更新的整批进度——(已结束包数, 总包数, 0..1)。
    ///
    /// 单包只有自己的字节进度、彼此体积差异极大（几百 KB 到几百 MB），
    /// 所以总进度按"包"平均：已结束的算 1，正在下的算它自己的字节比例，
    /// 还没轮到的算 0。这样总条会随着每个包推进连续往前走，而不是一格一格跳。
    fn batch_progress(&self) -> Option<(usize, usize, f32)> {
        let queued = self
            .pend
            .iter()
            .filter(|p| matches!(p, Pend::Upd { .. }))
            .count();
        tally_upd_batch(
            self.upds.iter().map(|j| {
                let (got, total) = if j.done.is_some() {
                    (0, 0)
                } else {
                    let sn = j.live.snap();
                    (sn.got, sn.total)
                };
                (j.batch, j.done.is_some(), j.paused, got, total)
            }),
            self.upd_batch,
            queued,
        )
    }

    /// v1.59：这一批更新里还有没有在跑的（暂停的不算）
    fn batch_live(&self) -> bool {
        self.upds.iter().any(|j| j.done.is_none() && !j.paused)
    }

    /// v1.59：这一批更新里有没有暂停中的
    fn batch_paused_n(&self) -> usize {
        self.upds
            .iter()
            .filter(|j| j.paused && j.done.is_none())
            .count()
    }

    /// v1.45：一个包的上游 GitHub 仓库（包级 `package_source.repo` + 各 github 程序的 `source.repo`）。
    ///
    /// 没有 GitHub 来源的孤版返回空——软件库更新不去猜它的版本，直接跳过。
    pub(crate) fn pkg_repos(pkg: &crate::model::Package) -> Vec<String> {
        fn push(out: &mut Vec<String>, r: &str) {
            let r = r.trim();
            if r.split('/').count() == 2 && !out.iter().any(|x| x.eq_ignore_ascii_case(r)) {
                out.push(r.to_string());
            }
        }
        let mut out: Vec<String> = Vec::new();
        if let Some(r) = pkg
            .extra
            .get("package_source")
            .and_then(|v| v.get("repo"))
            .and_then(|v| v.as_str())
        {
            push(&mut out, r);
        }
        for p in &pkg.programs {
            let src = p.extra.get("source");
            let ty = src
                .and_then(|v| v.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if ty == "github"
                && let Some(r) = src.and_then(|v| v.get("repo")).and_then(|v| v.as_str())
            {
                push(&mut out, r);
            }
        }
        // 一个包挂 4 个以上上游的情况极少，多查纯属浪费 API 配额
        out.truncate(4);
        out
    }

    /// v1.45：软件库更新——起 4 个线程逐包查上游最新 release（不阻塞界面）。
    ///
    /// 只"看"不"下"：查到有新版就列进面板，用户点了「更新 / 全部更新」才进下载队列。
    fn start_lib_scan(&mut self, ctx: &egui::Context) {
        if self.lib.as_ref().is_some_and(|l| l.done < l.total) {
            self.status = "软件库更新：上一轮还在检查".to_string();
            return;
        }
        let token = crate::cred::load_token(&self.root);
        // (pkg_id, name, 本地版本, 上游仓库)
        let mut tasks: Vec<LibTask> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        // v1.94.0：停止升级的包不联网、不进任务，只在收尾汇总里计数
        let mut stopped: Vec<String> = Vec::new();
        for p in &self.catalog.packages {
            if p.stop_update() {
                stopped.push(p.name.clone());
                continue;
            }
            let repos = Self::pkg_repos(p);
            if repos.is_empty() {
                skipped.push(p.name.clone());
                continue;
            }
            let rules = pkg_asset_rules(p);
            tasks.push((
                p.id.clone(),
                p.name.clone(),
                p.version.clone(),
                repos,
                rules,
            ));
        }
        let total = tasks.len();
        let (tx, rx) = std::sync::mpsc::channel();
        // v1.85：匿名（没配 PAT）时查询走的是镜像网页，不吃配额、单请求 ~1 s，
        // 开到 6 路能把 17 个包的整轮检查压到 3~4 s；配了 PAT 时 API 有二级限流
        //（并发太密会 403 secondary rate limit），维持 4 路。
        let workers = if token.is_some() { 4 } else { 6 }.min(total.max(1));
        let mut chunks: Vec<Vec<LibTask>> = (0..workers).map(|_| Vec::new()).collect();
        for (i, t) in tasks.into_iter().enumerate() {
            chunks[i % workers].push(t);
        }
        for ch in chunks {
            let tx = tx.clone();
            let token = token.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                for (pkg_id, name, cur, repos, rules) in ch {
                    let mut best: Option<(String, String)> = None;
                    let mut err: Option<String> = None;
                    for r in &repos {
                        // v1.67：查询统一走 `latest_tag_any`——匿名（没配 PAT）优先
                        // **网页通道**（`releases/latest` 302 到 tag 页，零 API 配额）；
                        // 配了 PAT 才优先 REST API，另一条通道做兜底。
                        // 以前一律走 API，匿名 60 次/小时，点两下「重新检查」就整面板 403。
                        match crate::fetch::latest_tag_any(r, token.as_deref(), 20_000) {
                            Ok((v, _)) => {
                                let better = match &best {
                                    Some((bv, _)) => {
                                        cmp_version(&v, bv) == std::cmp::Ordering::Greater
                                    }
                                    None => true,
                                };
                                if better {
                                    best = Some((v, r.clone()));
                                }
                            }
                            Err(e) => err = Some(e),
                        }
                    }
                    let out = match best {
                        // 本地版本为空（导入时没填）时不报"有新版"：不知道该跟谁比
                        Some((v, r)) => {
                            if !cur.is_empty()
                                && cmp_version(&v, &cur) == std::cmp::Ordering::Greater
                            {
                                // v1.75：只比 tag 会误报——上游（dsh-Go v2.3.2）有时发的新版本
                                // 根本没有 Windows 资产，只有 arm64 apk。这种"可更新"一点就必失败，
                                // 所以在检查阶段先用 REST 拉一次完整资产清单核对，对不上就单独列出来。
                                match verify_assets(&r, &v, &rules, token.as_deref()) {
                                    Ok(true) => LibRes::Newer { to: v, repo: r },
                                    Ok(false) => LibRes::NoAsset { to: v, repo: r },
                                    // 核不动（限流/网络）就放行，保持以前的行为，下载时再报准确原因
                                    Err(_) => LibRes::Newer { to: v, repo: r },
                                }
                            } else {
                                LibRes::Latest
                            }
                        }
                        None => LibRes::Failed(
                            err.unwrap_or_else(|| "上游没有可用 release".to_string()),
                        ),
                    };
                    let _ = tx.send((pkg_id, name, out));
                }
                ctx.request_repaint();
            });
        }
        drop(tx);
        self.lib = Some(LibScan {
            rx,
            total,
            done: 0,
            rows: Vec::new(),
            skipped,
            stopped,
            noasset: Vec::new(),
            failed: Vec::new(),
            t0: Instant::now(),
            reported: false,
        });
        self.show_lib = true;
        self.status = format!("软件库更新：正在检查 {total} 个包的上游版本…");
        ctx.request_repaint();
    }

    /// v1.45：收软件库更新的检查结果。
    fn poll_lib(&mut self, ctx: &egui::Context) {
        let Some(lib) = self.lib.as_mut() else {
            return;
        };
        let mut got: Vec<LibMsg> = Vec::new();
        let mut closed = false;
        loop {
            match lib.rx.try_recv() {
                Ok(m) => got.push(m),
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        for (pkg_id, name, res) in got {
            lib.done += 1;
            match res {
                LibRes::Newer { to, repo } => {
                    if !lib.rows.iter().any(|r| r.pkg_id == pkg_id) {
                        let cur = self
                            .catalog
                            .packages
                            .iter()
                            .find(|p| p.id == pkg_id)
                            .map(|p| p.version.clone())
                            .unwrap_or_default();
                        lib.rows.push(LibRow {
                            pkg_id,
                            name,
                            cur,
                            to,
                            repo,
                        });
                    }
                }
                LibRes::Latest => {}
                LibRes::NoAsset { to, repo } => {
                    if !lib.noasset.iter().any(|(n, _, _)| *n == name) {
                        lib.noasset.push((name, to, repo));
                    }
                }
                LibRes::Failed(e) => lib.failed.push((name, e)),
            }
        }
        if closed && lib.done >= lib.total && !lib.reported {
            lib.reported = true;
            // v1.83：右键单包检测更新拿到新版后，只把这一个包接进软件库更新队列
            if let Some(id) = self.pending_check.take() {
                let name = self
                    .catalog
                    .packages
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.name.clone())
                    .unwrap_or_else(|| id.clone());
                if let Some(row) = lib.rows.iter().find(|r| r.pkg_id == id).cloned() {
                    self.status = format!("软件库更新：「{}」有新版本 v{}", row.name, row.to);
                    crate::log::info(format!(
                        "单包检测更新可升级：{} {} → {}",
                        row.name, row.cur, row.to
                    ));
                    self.queue_update(row.pkg_id, row.to, ctx);
                    return;
                }
                // 不是新版：按归类给一条明确的单包结论，底部弹反馈条，避免用户以为没反应
                let verdict =
                    if let Some((_, to, _)) = lib.noasset.iter().find(|(n, _, _)| *n == name) {
                        format!("「{name}」上游最新 {to} 没有可装的 Windows 包")
                    } else if let Some((_, e)) = lib.failed.iter().find(|(n, _)| *n == name) {
                        format!("「{name}」检查更新失败：{e}")
                    } else if lib.skipped.contains(&name) {
                        format!("「{name}」没有可检测的上游来源（孤本 / 手工导入）")
                    } else {
                        format!("「{name}」已是最新版本，无需更新")
                    };
                self.status = verdict.clone();
                self.toast = Some((verdict, Instant::now()));
                crate::log::info(format!("单包检测更新结论：{name}"));
                return;
            }
            self.pending_check = None;
            // v1.88：软件库更新查完，顺手把每个有 GitHub 仓库的包的简介刷成上游「关于」，
            // 用户要求"每次更新软件库都读取这段 GitHub 信息更新到简介"。
            self.desc_want_all = true;
            lib.rows.sort_by(|a, b| a.name.cmp(&b.name));
            lib.noasset.sort_by(|a, b| a.0.cmp(&b.0));
            let n = lib.rows.len();
            let f = lib.failed.len();
            let na = lib.noasset.len();
            self.status = if n == 0 {
                if na > 0 {
                    format!(
                        "软件库更新：{} 个包没有可装的新版（{na} 个上游只发了非 Windows 包、{} 个无上游来源、{f} 个查询失败）",
                        lib.total,
                        lib.skipped.len()
                    )
                } else {
                    format!(
                        "软件库更新：{} 个包都是最新（{} 个无上游来源、{f} 个查询失败）",
                        lib.total,
                        lib.skipped.len()
                    )
                }
            } else {
                format!("软件库更新：{n} 个包有新版本（{f} 个查询失败）")
            };
            // v1.94.0：停止升级的包在构造任务前已剔除，这里单独汇总，避免和"无上游孤版"混淆
            let ns = lib.stopped.len();
            if ns > 0 {
                self.status
                    .push_str(&format!("；已跳过 {ns} 个停止升级的软件"));
                crate::log::info(format!("停止升级跳过 {ns} 个：{}", lib.stopped.join("、")));
            }
            crate::log::info(format!(
                "软件库更新检查完成：{} 个待更新 / {} 个已最新 / {} 个无上游 / {} 个上游这版无 Windows 资产 / {f} 个失败，用时 {:.1}s",
                n,
                lib.total.saturating_sub(n).saturating_sub(na),
                lib.skipped.len(),
                na,
                lib.t0.elapsed().as_secs_f32()
            ));
            for (nm, to, repo) in &lib.noasset {
                crate::log::info(format!("跳过（上游 {repo} 的 {to} 无 Windows 资产）：{nm}"));
            }
            ctx.request_repaint();
        } else if lib.done < lib.total {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }
    }

    /// 这条包是否已经在更新队列 / 更新中
    fn lib_row_state(&self, pkg_id: &str) -> Option<&'static str> {
        if self
            .upds
            .iter()
            .any(|j| j.pkg_id == pkg_id && j.done.is_none())
        {
            return Some("更新中");
        }
        if self
            .pend
            .iter()
            .any(|p| matches!(p, Pend::Upd { pkg_id: id, .. } if id == pkg_id))
        {
            return Some("排队中");
        }
        None
    }

    /// v1.45：软件库更新面板（顶栏按钮打开）。
    fn lib_window(&mut self, ctx: &egui::Context) {
        if !self.show_lib {
            return;
        }
        // 第一次打开就顺手查一遍：面板空白时用户不用再点一次「重新检查」
        if self.lib.is_none() && !self.readonly {
            self.start_lib_scan(ctx);
        }
        let mut open = self.show_lib;
        let screen = ctx.content_rect();
        // 高度跟着条目数走：只有两三条时别留一大片空白
        let n_rows = self.lib.as_ref().map(|l| l.rows.len()).unwrap_or(0);
        let extra = if self
            .lib
            .as_ref()
            .is_some_and(|l| !l.skipped.is_empty() || !l.failed.is_empty())
        {
            22.0
        } else {
            0.0
        };
        let want_h = 150.0 + (n_rows as f32 * 74.0).clamp(74.0, 5.0 * 74.0) + extra;
        let size = egui::vec2(
            (640.0f32).min((screen.width() - 40.0).max(420.0)),
            want_h.clamp(260.0, (560.0f32).min(screen.height() - 40.0)),
        );
        let pos = (screen.center() - size * 0.5).max(screen.min + egui::vec2(12.0, 12.0));
        let mut rescan = false;
        let mut update_all = false;
        let mut pick: Option<(String, String)> = None;
        // v1.59：批量进行中时的三个整体动作 + 单行动作
        let mut pause_all_upd = false;
        let mut resume_all_upd = false;
        let mut cancel_all_upd = false;
        let mut row_act: Option<(u64, JobAct)> = None;
        // 每行自己的更新任务：(包 id, 任务 id, 0..1, 在跑, 已暂停, 正在取消)
        //
        // v1.62：最后那个"正在取消"是给按钮用的。用户点了取消之后，线程要等一个接收
        // 超时（最多 1.5 s）才真停手，这段时间如果按钮还照常可点、进度条还照常涨，
        // 用户就会以为没点上而连点。所以点下之后立刻把这一行切成"取消中…"。
        let job_rows: Vec<(String, u64, f32, bool, bool, bool)> = self
            .upds
            .iter()
            .map(|j| {
                let sn = j.live.snap();
                let cancelling = j.done.is_none() && j.live.cancelled();
                let frac = match &j.done {
                    Some(r) => {
                        if r.is_ok() {
                            1.0
                        } else {
                            0.0
                        }
                    }
                    None => {
                        if sn.total > 0 {
                            (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        }
                    }
                };
                (
                    j.pkg_id.clone(),
                    j.id,
                    frac,
                    j.done.is_none() && !j.paused && !cancelling,
                    j.paused,
                    cancelling,
                )
            })
            .collect();
        let area = egui::Area::new(egui::Id::unique("lib_upd_area"))
            .fixed_pos(pos)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.line))
                    .corner_radius(egui::CornerRadius::same(15))
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 10],
                        blur: 24,
                        spread: 0,
                        color: egui::Color32::from_black_alpha(if p.dark { 96 } else { 28 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(size.x - 32.0);
                        ui.set_height(size.y - 24.0);
                        // ---- 标题行
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("软件库更新")
                                    .size(theme::fs(14.5))
                                    .strong()
                                    .color(p.text),
                            );
                            let scanning = self
                                .lib
                                .as_ref()
                                .is_some_and(|l| l.done < l.total);
                            ui.label(
                                egui::RichText::new(if scanning {
                                    "正在逐个包查上游最新版…".to_string()
                                } else {
                                    "多线程查每个软件的官方最新版".to_string()
                                })
                                .size(theme::fs(10.5))
                                .color(p.muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(8.0);
                                    if close_x(ui, p, "关闭").clicked()
                                    {
                                        open = false;
                                    }
                                },
                            );
                        });
                        ui.separator();

                        let scanning = self.lib.as_ref().is_some_and(|l| l.done < l.total);
                        let (total, done, n_rows, n_skip, n_none, n_fail, n_stop) = match &self.lib {
                            Some(l) => (
                                l.total,
                                l.done,
                                l.rows.len(),
                                l.skipped.len(),
                                l.noasset.len(),
                                l.failed.len(),
                                l.stopped.len(),
                            ),
                            None => (0, 0, 0, 0, 0, 0, 0),
                        };

                        // ---- 工具行：扫描进度 + 全部更新 / 重新检查
                        // v1.86：进度条换成"浅绿轨道 + 深绿填充"，并从行首一路铺到「全部更新」
                        // 左边（以前固定 180 px，右侧留一大片空白）。实现上把整行交给
                        // right_to_left：先摆右边的按钮，再摆条子，剩下的宽度自动全归条子；
                        // 条上的数字自己画——未走过的底色是浅绿，用深绿字，走过的深绿段里
                        // 换成白字（按填充宽度裁一刀），两头都清楚。
                        ui.horizontal(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui
                                        .button("重新检查")
                                        .on_hover_text("再跑一遍（GitHub 匿名限流 60 次/小时，包多时先配 PAT）")
                                        .clicked()
                                    {
                                        rescan = true;
                                    }
                                    if scanning {
                                        ui.spinner();
                                    } else {
                                        // v1.59：批量在跑时，「全部更新」让位给「全部暂停/全部继续 + 全部取消」
                                        let batch_running = self.batch_live();
                                        let batch_paused = self.batch_paused_n();
                                        if batch_paused > 0
                                            && ui
                                                .add(
                                                    theme::primary(
                                                        format!("全部继续（{batch_paused}）"),
                                                        p,
                                                    )
                                                    .min_size(egui::vec2(0.0, 26.0)),
                                                )
                                                .on_hover_text("所有暂停中的更新一起接着下（断点续传）")
                                                .clicked()
                                        {
                                            resume_all_upd = true;
                                        }
                                        if batch_running
                                            && ui
                                                .add(
                                                    theme::primary("全部暂停", p)
                                                        .min_size(egui::vec2(0.0, 26.0)),
                                                )
                                                .on_hover_text("正在下的全部停在当前数据块，已下的部分保留")
                                                .clicked()
                                        {
                                            pause_all_upd = true;
                                        }
                                        if (batch_running || batch_paused > 0)
                                            && ui
                                                .button("全部取消")
                                                .on_hover_text("放弃这一批的全部更新，清掉已下的分片（已替换的包不回滚）")
                                                .clicked()
                                        {
                                            cancel_all_upd = true;
                                        }
                                        if !batch_running
                                            && batch_paused == 0
                                            && ui
                                                .add(theme::primary("全部更新", p).min_size(egui::vec2(0.0, 26.0)))
                                                .on_hover_text("把所有可升级的包一次性排进下载队列，按并发上限依次下")
                                                .clicked()
                                            && n_rows > 0
                                        {
                                            update_all = true;
                                        }
                                    }

                                    // 进度条：按钮摆完后剩下的宽度全是它的。
                                    // 不用 egui 的 ProgressBar——它在 0% 时会留一截
                                    // min_width 的填充色（一个小方块），"浅绿空槽"就不干净了；
                                    // 这里四层自己画：轨道 → 填充 → 描边 → 数字。
                                    if total > 0 {
                                        let frac = (done as f32 / total as f32).clamp(0.0, 1.0);
                                        let h = ui.spacing().interact_size.y;
                                        let (r, bar_resp) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), h),
                                            egui::Sense::hover(),
                                        );
                                        let cr = egui::CornerRadius::same(4);
                                        let pnt = ui.painter();
                                        pnt.rect_filled(r, cr, p.accent_weak);
                                        let filled = r.width() * frac;
                                        if filled > 0.5 {
                                            pnt.rect_filled(
                                                egui::Rect::from_min_size(
                                                    r.min,
                                                    egui::vec2(filled, r.height()),
                                                ),
                                                cr,
                                                p.accent_dark,
                                            );
                                        }
                                        pnt.rect_stroke(
                                            r,
                                            cr,
                                            egui::Stroke::new(1.0, p.accent_light),
                                            egui::StrokeKind::Inside,
                                        );
                                        let label = format!("{done}/{total}");
                                        let font = egui::FontId::proportional(theme::fs(10.0));
                                        let dim = if p.dark { p.text } else { p.on_accent_light };
                                        pnt.text(
                                            r.center(),
                                            egui::Align2::CENTER_CENTER,
                                            &label,
                                            font.clone(),
                                            dim,
                                        );
                                        // 已走过的那一段把同一个字裁出来重画成白色
                                        if filled > 1.0 {
                                            let clip = egui::Rect::from_min_max(
                                                r.min,
                                                egui::pos2(r.min.x + filled, r.max.y),
                                            );
                                            pnt.with_clip_rect(clip).text(
                                                r.center(),
                                                egui::Align2::CENTER_CENTER,
                                                &label,
                                                font,
                                                egui::Color32::WHITE,
                                            );
                                        }
                                        bar_resp.on_hover_text(format!("已检查 {done} / 共 {total} 个包"));
                                    } else {
                                        // v1.94.1：total=0 且有停止升级 / 无来源孤版时，本轮在构造
                                        // 联网任务前就已全部剔除，不能再固定显示「还没检查」，否则与
                                        // 下方跳过汇总、状态栏结论矛盾；两者都为 0（从未检查 / 空库）
                                        // 时保留原文案。
                                        match zero_scan_hint(n_stop, n_skip) {
                                            Some((hint, warn)) => {
                                                let color = if warn { p.warn } else { p.muted };
                                                let hover = if warn {
                                                    "这些包在检查前就被跳过：勾选「停止升级」的包不联网、不参与更新检查；没有官方/GitHub 来源的孤版也无法检查。取消「停止升级」并保存后即可恢复检查。"
                                                } else {
                                                    "这些包没有官方/GitHub 来源（孤版或手工导入），无法联网检查；可在编辑软件包中补全更新来源。"
                                                };
                                                ui.label(
                                                    egui::RichText::new(hint)
                                                        .size(theme::fs(10.5))
                                                        .color(color),
                                                )
                                                .on_hover_text(hover);
                                            }
                                            None => {
                                                ui.label(
                                                    egui::RichText::new("还没检查")
                                                        .size(theme::fs(10.5))
                                                        .color(p.muted),
                                                );
                                            }
                                        }
                                    }
                                },
                            );
                        });
                        ui.add_space(6.0);

                        // v1.62：这一批的总进度直接画在面板里——点「全部更新」不再自动弹
                        // 下载中心，就地就能看到还有几个包、整体到哪儿了。
                        if let Some((b_done, b_total, b_frac)) = self.batch_progress() {
                            let b_paused = self.batch_paused_n();
                            if self.batch_live() || b_paused > 0 {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("本批总进度")
                                            .size(theme::fs(10.5))
                                            .color(p.muted),
                                    );
                                    let shown = if b_frac <= 0.0 {
                                        let t = ui.input(|i| i.time) as f32;
                                        0.06 + 0.30 * (1.0 - ((t * 0.5).fract() * 2.0 - 1.0).abs())
                                    } else {
                                        b_frac
                                    };
                                    // v1.66：进度条吃掉这一行剩下的宽度（以前固定 220 px，
                                    // 右边一大片空白，看着像没画完），填充改浅绿、条上文字用深色。
                                    let fs10 = theme::fs(10.0);
                                    let count_txt = format!("{b_done}/{b_total} 包");
                                    let pause_txt = if b_paused > 0 {
                                        Some(format!("暂停 {b_paused}"))
                                    } else {
                                        None
                                    };
                                    let tail_w = {
                                        let mut w = ui
                                            .painter()
                                            .layout_no_wrap(
                                                count_txt.clone(),
                                                egui::FontId::proportional(fs10),
                                                p.text2,
                                            )
                                            .size()
                                            .x;
                                        if let Some(t) = &pause_txt {
                                            w += 8.0
                                                + ui.painter()
                                                    .layout_no_wrap(
                                                        t.clone(),
                                                        egui::FontId::proportional(fs10),
                                                        p.muted,
                                                    )
                                                    .size()
                                                    .x;
                                        }
                                        w
                                    };
                                    let bar_w =
                                        (ui.available_width() - tail_w - 12.0).max(160.0);
                                    // v1.66：条拉长以后，原来的轨道色（inner）在白卡上几乎看不见，
                                    // 只剩一小截填充色像"断开的"——这里临时把轨道压深一档。
                                    ui.scope(|ui| {
                                        ui.visuals_mut().extreme_bg_color = p.line;
                                        ui.add(
                                            egui::ProgressBar::new(shown)
                                                .desired_width(bar_w)
                                                .fill(p.accent_light)
                                                .text(
                                                    egui::RichText::new(if b_frac <= 0.0 {
                                                        "—".to_string()
                                                    } else {
                                                        format!("{:.0}%", b_frac * 100.0)
                                                    })
                                                    .size(theme::fs(10.0))
                                                    .color(p.on_accent_light),
                                                ),
                                        );
                                    });
                                    ui.label(
                                        egui::RichText::new(count_txt)
                                            .size(theme::fs(10.0))
                                            .color(p.text2),
                                    );
                                    if let Some(t) = pause_txt {
                                        ui.label(
                                            egui::RichText::new(t)
                                                .size(theme::fs(10.0))
                                                .color(p.muted),
                                        );
                                    }
                                });
                                if b_frac > 0.0 && b_paused == 0 {
                                    ui.ctx().request_repaint_after(
                                        std::time::Duration::from_millis(200),
                                    );
                                }
                            }
                        }

                        // ---- 列表
                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .max_height((size.y - 160.0).max(120.0))
                            .show(ui, |ui| {
                                let rows = self
                                    .lib
                                    .as_ref()
                                    .map(|l| {
                                        l.rows
                                            .iter()
                                            .map(|r| {
                                                (
                                                    r.pkg_id.clone(),
                                                    r.name.clone(),
                                                    r.cur.clone(),
                                                    r.to.clone(),
                                                    r.repo.clone(),
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    })
                                    .unwrap_or_default();
                                if rows.is_empty() {
                                    ui.add_space(10.0);
                                    ui.label(
                                        egui::RichText::new(if scanning {
                                            "正在检查…"
                                        } else if total == 0 {
                                            "点右下「重新检查」开始：会逐个查每个软件的上游最新版"
                                        } else {
                                            "没有发现可更新的版本"
                                        })
                                        .size(theme::fs(11.5))
                                        .color(p.muted),
                                    );
                                }
                                for (pkg_id, name, cur, to, repo) in rows {
                                    let state = self.lib_row_state(&pkg_id);
                                    // v1.59：这一行自己的更新任务（有就画进度条 + 暂停/继续/取消）
                                    let job = job_rows.iter().find(|r| r.0 == pkg_id).cloned();
                                    egui::Frame::new()
                                        .fill(if p.dark {
                                            egui::Color32::from_rgb(38, 40, 42)
                                        } else {
                                            egui::Color32::from_rgb(249, 250, 248)
                                        })
                                        .stroke(egui::Stroke::new(1.0, p.line))
                                        .corner_radius(egui::CornerRadius::same(9))
                                        .inner_margin(egui::Margin::symmetric(10, 7))
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.horizontal(|ui| {
                                                ui.vertical(|ui| {
                                                    ui.label(
                                                        egui::RichText::new(&name)
                                                            .size(theme::fs(12.0))
                                                            .strong()
                                                            .color(p.text),
                                                    );
                                                    ui.label(
                                                        egui::RichText::new(format!(
                                                            "v{} → v{to}　·　{repo}",
                                                            if cur.is_empty() { "?" } else { &cur }
                                                        ))
                                                        .size(theme::fs(10.0))
                                                        .color(p.muted),
                                                    );
                                                });
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        let active = job
                                                            .as_ref()
                                                            .is_some_and(|(_, _, _, live, paused, _)| *live || *paused);
                                                        let cancelling = job
                                                            .as_ref()
                                                            .is_some_and(|(_, _, _, _, _, c)| *c);
                                                        if cancelling {
                                                            // v1.62：已经点了取消，别让按钮再被连点
                                                            ui.label(
                                                                egui::RichText::new("取消中…")
                                                                    .size(theme::fs(10.5))
                                                                    .color(p.muted),
                                                            );
                                                        } else if active {
                                                            let (_, jid, _, live, paused, _) = *job.as_ref().unwrap();
                                                            if act_button(
                                                                ui,
                                                                p,
                                                                Some(Icon::Close),
                                                                "取消",
                                                                ActKind::Link,
                                                                "放弃这个包的更新并清掉已下的分片",
                                                            )
                                                            .clicked()
                                                            {
                                                                row_act = Some((jid, JobAct::Cancel));
                                                            }
                                                            if paused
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
                                                                row_act = Some((jid, JobAct::Resume));
                                                            }
                                                            if live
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
                                                                row_act = Some((jid, JobAct::Pause));
                                                            }
                                                        } else {
                                                            match state {
                                                                Some(s) => {
                                                                    ui.label(
                                                                        egui::RichText::new(s)
                                                                            .size(theme::fs(10.5))
                                                                            .color(p.accent_dark),
                                                                    );
                                                                }
                                                                None => {
                                                                    if ui
                                                                        .add(theme::primary("更新", p).min_size(egui::vec2(56.0, 24.0)))
                                                                        .on_hover_text("提交到下载队列，按并发上限依次更新")
                                                                        .clicked()
                                                                    {
                                                                        pick =
                                                                            Some((pkg_id.clone(), to.clone()));
                                                                    }
                                                                }
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            // 有任务就画它自己的进度条
                                            if let Some((_, _, frac, live, paused, cancelling)) = job
                                                && (live || paused || cancelling)
                                            {
                                                ui.add_space(4.0);
                                                thin_bar(
                                                    ui,
                                                    p,
                                                    frac,
                                                    if paused || cancelling { p.muted } else { p.accent },
                                                );
                                                ui.add_space(2.0);
                                                ui.label(
                                                    egui::RichText::new(if cancelling {
                                                        "正在取消…".to_string()
                                                    } else if paused {
                                                        format!("已暂停 · {:.0}%", frac * 100.0)
                                                    } else {
                                                        format!("下载中 {:.0}%", frac * 100.0)
                                                    })
                                                    .size(theme::fs(9.8))
                                                    .color(p.text2),
                                                );
                                            }
                                        });
                                    ui.add_space(4.0);
                                }
                                if n_skip > 0 {
                                    let names = self
                                        .lib
                                        .as_ref()
                                        .map(|l| l.skipped.join("、"))
                                        .unwrap_or_default();
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "跳过 {n_skip} 个没有官方/GitHub 来源的孤版：{names}"
                                        ))
                                        .size(theme::fs(9.5))
                                        .color(p.muted),
                                    );
                                }
                                // v1.94.0：停止升级的包单独一行（警示色，区别于"无来源孤版"）
                                let stopped_names = self
                                    .lib
                                    .as_ref()
                                    .map(|l| l.stopped.clone())
                                    .unwrap_or_default();
                                if !stopped_names.is_empty() {
                                    let n_stop = stopped_names.len();
                                    let names = stopped_names.join("、");
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "已停止升级，跳过 {n_stop} 个：{names}"
                                        ))
                                        .size(theme::fs(9.5))
                                        .color(p.warn),
                                    )
                                    .on_hover_text(
                                        "这些包在编辑软件包里勾选了「停止升级」；取消勾选并保存后即可恢复检查。",
                                    );
                                }
                                if n_none > 0 {
                                    ui.add_space(4.0);
                                    egui::CollapsingHeader::new(
                                        egui::RichText::new(format!(
                                            "{n_none} 个包上游这版没有 Windows 包（点开看是哪些）"
                                        ))
                                        .size(theme::fs(9.5))
                                        .color(p.text2),
                                    )
                                    .id_salt("lib_noasset")
                                    .show(ui, |ui| {
                                        for (name, to, repo) in self
                                            .lib
                                            .as_ref()
                                            .map(|l| l.noasset.clone())
                                            .unwrap_or_default()
                                        {
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "{name}：上游 {repo} 的 {to} 只发了非 Windows 资产（比如手机端 APK），等上游补上 Windows 包再更新"
                                                ))
                                                .size(theme::fs(9.5))
                                                .color(p.muted),
                                            );
                                        }
                                    });
                                }
                                if n_fail > 0 {
                                    ui.add_space(4.0);
                                    egui::CollapsingHeader::new(
                                        egui::RichText::new(format!("{n_fail} 个查询失败（点开看原因）"))
                                            .size(theme::fs(10.0))
                                            .color(p.warn),
                                    )
                                    .id_salt("lib_fail")
                                    .show(ui, |ui| {
                                        for (name, e) in self
                                            .lib
                                            .as_ref()
                                            .map(|l| l.failed.clone())
                                            .unwrap_or_default()
                                        {
                                            ui.label(
                                                egui::RichText::new(format!("{name}：{e}"))
                                                    .size(theme::fs(9.5))
                                                    .color(p.muted),
                                            );
                                        }
                                    });
                                }
                            });
                        // v1.62：关掉这个窗口不影响下载，右上角「下载队列」随时能接着看
                        if self.batch_live() || self.batch_paused_n() > 0 {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(
                                    "关掉本窗口不影响下载，右上角「下载队列」可继续查看每条进度",
                                )
                                .size(theme::fs(9.5))
                                .color(p.muted),
                            );
                        }
                    });
            });
        self.show_lib = open;
        if let Some((pkg_id, to)) = pick {
            self.queue_update(pkg_id, to, ctx);
        }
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
                ctx.request_repaint();
            }
        }
        if cancel_all_upd {
            use std::sync::atomic::Ordering::Relaxed;
            let paused_ids: Vec<u64> = self
                .upds
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            for j in &self.upds {
                if j.done.is_none() {
                    j.live.cancel.store(true, Relaxed);
                }
            }
            for id in paused_ids {
                self.discard_upd(id);
            }
            // 还没轮到的更新一并撤掉
            self.pend.retain(|p| !matches!(p, Pend::Upd { .. }));
            self.status = "正在取消这一批更新（已完成的包保留）…".to_string();
            ctx.request_repaint();
        }
        if let Some((id, act)) = row_act {
            self.apply_job_act(ctx, id, act);
        }
        if update_all {
            let rows = self
                .lib
                .as_ref()
                .map(|l| {
                    l.rows
                        .iter()
                        .map(|r| (r.pkg_id.clone(), r.to.clone()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let mut n = 0usize;
            for (pkg_id, to) in rows {
                if self.lib_row_state(&pkg_id).is_none() {
                    self.pend.push_back(Pend::Upd {
                        pkg_id: pkg_id.clone(),
                        to,
                    });
                    n += 1;
                }
            }
            if n > 0 {
                self.status = format!("已把 {n} 个更新排进下载队列");
                crate::log::info(format!("软件库更新：全部更新排队 {n} 项"));
                self.pump_jobs(ctx);
            }
        }
        if rescan {
            self.start_lib_scan(ctx);
        }
        let _ = area;
    }

    /// v1.45：把一条更新提交到下载队列（有空槽立刻开始，没有就排队）。
    fn queue_update(&mut self, pkg_id: String, to: String, ctx: &egui::Context) {
        if self.readonly {
            self.status = "只读模式：不能更新软件包".to_string();
            return;
        }
        if self.lib_row_state(&pkg_id).is_some() {
            self.status = "这条已经在更新队列里了".to_string();
            return;
        }
        let name = self
            .catalog
            .packages
            .iter()
            .find(|p| p.id == pkg_id)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| pkg_id.clone());
        if self.running_n() < self.max_dl() {
            self.spawn_upd_job(ctx, pkg_id, to);
        } else {
            self.pend.push_back(Pend::Upd { pkg_id, to });
            self.status = format!("已排队：更新 {name}（有空位就自动开始）");
            crate::log::info(format!("软件库更新排队：{name}"));
        }
    }

    /// v1.55：点「拉取并新建」时先探一遍这个仓库有哪些 Windows 版本，
    /// 拿回来摆成「下载清单」让用户勾——不再替用户决定安装版还是便携版。
    fn begin_pick(&mut self, ctx: &egui::Context, url: &str, cat: String) {
        if self.readonly {
            self.status = "只读模式：不能新建软件包".to_string();
            return;
        }
        let repo = match ghimport::parse_repo(url) {
            Ok(r) => r,
            Err(e) => {
                if let Some(ed) = self.editor.as_mut() {
                    ed.err = e.clone();
                }
                self.status = format!("GitHub 地址有误：{}", first_line(&e));
                return;
            }
        };
        self.pick = Some(PickState {
            repo: repo.clone(),
            cat,
            busy: true,
            err: String::new(),
            tag: String::new(),
            cands: Vec::new(),
            checked: Vec::new(),
            rec: 0,
            from_memo: false,
            why: String::new(),
        });
        self.pick_rx = None;
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.pick_rx = Some(rx);
        std::thread::spawn(move || {
            let r = (|| -> Result<PickProbe, String> {
                let token = crate::cred::load_token(&root);
                let rel = crate::fetch::latest(&repo, token.as_deref(), 25_000)?;
                let cands = ghimport::candidates(&rel);
                if cands.is_empty() {
                    return Err(format!(
                        "{} 的 {} 里没有 Windows 版本（共 {} 个文件）",
                        repo,
                        rel.tag,
                        rel.assets.len()
                    ));
                }
                // 说明文档：先看 release 正文，没倾向再翻 README（多一次请求，只在需要时发）
                let mut readme = None;
                if ghimport::form_bias(&rel.body) == 0 {
                    readme = crate::source::fetch_readme_auto(&root, &repo)
                        .ok()
                        .map(|(text, _from)| text);
                }
                let (rec, why) = ghimport::suggest(&rel, &cands, readme.as_deref());
                Ok(PickProbe {
                    tag: rel.tag.clone(),
                    cands,
                    rec,
                    why,
                })
            })();
            let _ = tx.send(r);
        });
        ctx.request_repaint();
    }

    /// v1.55：收「下载清单」探测结果（每帧调）
    fn poll_pick(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.pick_rx else { return };
        match rx.try_recv() {
            Ok(r) => {
                self.pick_rx = None;
                if let Some(p) = self.pick.as_mut() {
                    p.busy = false;
                    match r {
                        Ok(probe) => {
                            p.tag = probe.tag;
                            // v1.56：记得住上次勾哪几个就沿用（用户已经用一次勾选表达过意见）
                            let names: Vec<String> =
                                probe.cands.iter().map(|c| c.name.clone()).collect();
                            let memo_hit = crate::picks::has_hit(&self.picks, &p.repo, &names);
                            p.checked = crate::picks::initial_checks(
                                &self.picks,
                                &p.repo,
                                &names,
                                probe.rec,
                            );
                            p.from_memo = memo_hit;
                            p.rec = probe.rec;
                            p.cands = probe.cands;
                            p.why = probe.why;
                        }
                        Err(e) => {
                            p.err = e;
                        }
                    }
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.pick_rx = None,
        }
    }

    /// v1.55：「下载清单」弹窗——列出全部 Windows 版本，多选，至少一个。
    fn pick_window(&mut self, ctx: &egui::Context) {
        if self.pick.is_none() {
            return;
        }
        let screen = ctx.content_rect();
        let w = 620.0f32.min((screen.width() - 60.0).max(380.0));
        let start = egui::pos2(
            (screen.center().x - w * 0.5).max(screen.min.x + 12.0),
            (screen.min.y + 60.0).max(screen.min.y + 8.0),
        );
        let mut cancel = false;
        let mut confirm = false;
        let mut clicked: Option<usize> = None;

        egui::Area::new(egui::Id::unique("pick_area"))
            .fixed_pos(start)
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
                        color: Color32::from_black_alpha(if p.dark { 90 } else { 26 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(w);
                        let Some(pk) = self.pick.as_ref() else { return };
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("下载清单")
                                    .size(theme::fs(14.5))
                                    .strong()
                                    .color(p.text),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} {}",
                                    pk.repo,
                                    if pk.tag.is_empty() {
                                        String::new()
                                    } else {
                                        pk.tag.clone()
                                    }
                                ))
                                .size(theme::fs(11.5))
                                .color(p.muted),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(10.0);
                                    if close_x(ui, p, "关闭").clicked() {
                                        cancel = true;
                                    }
                                },
                            );
                        });
                        ui.separator();

                        if pk.busy {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new("正在查这个项目的版本列表与说明…")
                                    .size(theme::fs(12.5))
                                    .color(p.text2),
                            );
                            ui.add_space(6.0);
                            return;
                        }
                        if !pk.err.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(format!("⚠ {}", first_line(&pk.err)))
                                    .size(theme::fs(12.5))
                                    .color(p.warn),
                            );
                            ui.add_space(6.0);
                            return;
                        }

                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "上游有 {} 个 Windows 版本，勾选要下载的（可多选，至少一个）。",
                                pk.cands.len()
                            ))
                            .size(theme::fs(12.0))
                            .color(p.text2),
                        );
                        if pk.from_memo {
                            ui.label(
                                egui::RichText::new("已沿用上次给这个项目勾的版本，可以改")
                                    .size(theme::fs(11.5))
                                    .color(p.accent_dark),
                            );
                        } else if !pk.why.is_empty() {
                            ui.label(
                                egui::RichText::new(format!("已按说明默认勾选：{}", pk.why))
                                    .size(theme::fs(11.5))
                                    .color(p.accent_dark),
                            );
                        }
                        ui.add_space(4.0);

                        let max_h = (screen.max.y - start.y - 150.0).max(120.0);
                        egui::ScrollArea::vertical()
                            .id_salt("pick_list")
                            .max_height(max_h)
                            // 竖直方向跟着内容收缩：三个版本时别留一大片空白
                            .auto_shrink([false, true])
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                            )
                            .show(ui, |ui| {
                                for (i, c) in pk.cands.iter().enumerate() {
                                    let on = pk.checked.get(i).copied().unwrap_or(false);
                                    let resp = pick_row(ui, p, c, on, i == pk.rec);
                                    if resp.clicked() {
                                        clicked = Some(i);
                                    }
                                }
                            });

                        let n = pk.checked.iter().filter(|b| **b).count();
                        let total: u64 = pk
                            .cands
                            .iter()
                            .zip(pk.checked.iter())
                            .filter(|(_, b)| **b)
                            .map(|(c, _)| c.size)
                            .sum();
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(if n == 0 {
                                "⚠ 至少要选一个版本".to_string()
                            } else {
                                format!("已选 {n} 个，共 {}", human_bytes(total))
                            })
                            .size(theme::fs(11.5))
                            .color(if n == 0 {
                                p.warn
                            } else {
                                p.muted
                            }),
                        );
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            if act_button(
                                ui,
                                p,
                                None,
                                "开始下载",
                                ActKind::Primary,
                                "按勾选的版本加入下载队列",
                            )
                            .clicked()
                                && n > 0
                            {
                                confirm = true;
                            }
                            if act_button(ui, p, None, "取消", ActKind::Tonal, "先不下载").clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
            });

        if let Some(i) = clicked
            && let Some(pk) = self.pick.as_mut()
            && let Some(slot) = pk.checked.get_mut(i)
        {
            *slot = !*slot;
            ctx.request_repaint();
        }
        if cancel {
            // 取消只关清单，编辑弹窗留着——用户可能只是改主意不想现在下
            self.pick = None;
            self.pick_rx = None;
            return;
        }
        if confirm {
            let Some(pk) = self.pick.take() else {
                return;
            };
            self.pick_rx = None;
            let sel: Vec<usize> = pk
                .checked
                .iter()
                .enumerate()
                .filter(|(_, b)| **b)
                .map(|(i, _)| i)
                .collect();
            // v1.56：把这次的勾选记下来，下次同一个仓库直接预勾
            let chosen: Vec<String> = sel
                .iter()
                .filter_map(|i| pk.cands.get(*i).map(|c| c.name.clone()))
                .collect();
            if crate::picks::remember(&mut self.picks, &pk.repo, &chosen)
                && !self.readonly
                && self.shot.is_none()
                && let Err(e) = crate::picks::save(&self.root, &self.picks)
            {
                crate::log::warn(format!("选择记忆落盘失败：{e}"));
            }
            let multi = sel.len() > 1;
            let url = format!("https://github.com/{}", pk.repo);
            for i in sel {
                let Some(c) = pk.cands.get(i) else { continue };
                // 多选时包名带形态后缀，否则两个包的名称一模一样
                let suffix = if multi {
                    format!("（{}）", c.form_label())
                } else {
                    String::new()
                };
                self.start_gh_import_asset(ctx, &url, pk.cat.clone(), Some(c.name.clone()), suffix);
            }
            self.editor = None;
        }
    }

    /// 收线程结果（每帧调用）
    /// FR-08.11：把直链探测基线写回清单并落盘。
    ///
    /// 探测跑在后台线程，写盘留在 UI 线程：后台直接改 `catalog.json`
    /// 会和用户此刻的其它保存动作抢同一份文件，宁可这里多一次判断。
    fn absorb_probes(&mut self, probes: Vec<(String, serde_json::Value)>) {
        if probes.is_empty() || self.readonly || self.shot.is_some() {
            return;
        }
        let mut changed = 0usize;
        for (id, v) in probes {
            if let Some(p) = self.catalog.packages.iter_mut().find(|p| p.id == id) {
                p.extra.insert("direct_probe".to_string(), v);
                changed += 1;
            }
        }
        if changed == 0 {
            return;
        }
        let root = self.root.clone();
        match self.catalog.save(&root) {
            Ok(_) => crate::log::info(format!("直链基线已记录：{changed} 个包")),
            Err(e) => crate::log::warn(format!("直链基线写入清单失败：{e}")),
        }
    }

    fn poll_update(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.upd_rx else { return };
        match rx.try_recv() {
            Ok(Ok((mut plan, note, remote, probes, origins))) => {
                // v1.94.0：源同步计划先剔除停止升级包，后续静默更新 / 单包锁定 / 状态汇总都不含它们
                let stopped =
                    crate::updater::split_stopped_changes(&mut plan, &self.catalog.packages);
                self.status = format!("远程源：{}", plan.summary());
                if !stopped.is_empty() {
                    let names = stopped
                        .iter()
                        .map(|(_, n)| n.as_str())
                        .collect::<Vec<_>>()
                        .join("、");
                    crate::log::info(format!("源同步停止升级跳过 {} 个：{names}", stopped.len()));
                    self.status
                        .push_str(&format!("；已跳过 {} 个停止升级的软件", stopped.len()));
                }
                crate::log::info(format!("源同步：{}（{note}）", plan.summary()));
                // FR-13.12：记下附加源补进来的包，更新面板上标"来源"
                self.src_origins = origins;
                // FR-08.11：把直链基线写回清单，否则下次检查又会当成"没记录过"
                self.absorb_probes(probes);
                // Q2 / FR-08.10：自动静默模式下，检查完就自己动手。
                // 一次运行只做一轮（auto_ran），截图/压测模式不动磁盘。
                let targets = self.silent_targets(&plan);
                let silent = self.prefs.update_mode == crate::settings::UpdateMode::Auto
                    && !self.auto_ran
                    && !targets.is_empty()
                    && self.shot.is_none();
                // v1.83：右键「检测更新」锁定的单包，先摘出来，等状态落定后只对它动手
                let pending = self.pending_check.take();
                self.upd = UpdState::Done { plan, note, remote };
                self.upd_rx = None;
                if silent {
                    self.auto_ran = true;
                    let limit = self.prefs.auto_update_limit_bytes();
                    self.status = format!("自动静默更新：{} 个包…", targets.len());
                    self.start_apply(ctx, targets, limit, false);
                }
                if let Some(id) = pending {
                    let name = self
                        .catalog
                        .packages
                        .iter()
                        .find(|p| p.id == id)
                        .map(|p| p.name.clone())
                        .unwrap_or_else(|| id.clone());
                    // 先摘出这一个包的比对条目，避免借 self.upd 时又借 &mut self
                    let change = match &self.upd {
                        UpdState::Done { plan, .. } => {
                            plan.changes.iter().find(|c| c.id == id).cloned()
                        }
                        _ => None,
                    };
                    match change {
                        Some(change) => self.apply_one_change(ctx, &id, &change),
                        None => {
                            let stopped = self
                                .catalog
                                .packages
                                .iter()
                                .find(|p| p.id == id)
                                .is_some_and(|p| p.stop_update());
                            self.status = if stopped {
                                format!(
                                    "「{name}」已设置停止升级，已跳过；如需检查请先在编辑软件包中取消勾选"
                                )
                            } else {
                                format!("「{name}」没有可检测的上游来源（孤本 / 手工导入）")
                            };
                        }
                    }
                }
                // 无论成功与否，下一轮从这一刻重新计时
                self.schedule_next_check(ctx);
            }
            Ok(Err(e)) => {
                crate::log::warn(format!("源同步失败：{e}"));
                // 私有库 + 没配 PAT 时 GitHub 一律回 404（不暴露"存在但无权限"）。
                // 这条 404 对用户毫无信息量，换成能直接照做的说法。
                let no_token = !crate::cred::has_token(&self.root);
                self.status = if e.contains("404") && no_token {
                    "检查更新失败：源读不到（HTTP 404，私有库未配 GitHub PAT）".to_string()
                } else {
                    format!("检查更新失败：{e}")
                };
                self.upd = UpdState::Failed(e);
                self.upd_rx = None;
                // v1.83：检查失败就丢掉锁定的单包，别等下一轮成功时误更新它
                self.pending_check = None;
                self.schedule_next_check(ctx);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.upd_rx = None,
        }
    }

    /// v1.34：托盘图标事件轮询。图标点击 → 恢复窗口；右键 → 显示/隐藏/退出。
    ///
    /// `popup` 是阻塞的（系统菜单自带消息循环），期间不重绘，与原生菜单一致。
    fn poll_tray(&mut self, ctx: &egui::Context) {
        // v1.34：托盘要等窗口真正建好才能挂（`App::new` 里窗口还没显示、没标题，
        // `EnumWindows` 找不到句柄，图标就建不起来），所以放到第一帧再试一次。
        if !self.tray_tried {
            self.tray_tried = true;
            if self.prefs.tray_icon && self.shot.is_none() {
                self.tray = crate::tray::Tray::init(&format!(
                    "UDiskTools · {} 个包",
                    self.catalog.packages.len()
                ));
                if self.tray.is_none() {
                    crate::log::warn("托盘图标没建起来（不影响主窗口）");
                } else {
                    crate::log::info("托盘图标已建立");
                }
            }
        }
        if self.tray.is_none() {
            return;
        }
        let tip = format!("UDiskTools · {} 个包", self.catalog.packages.len());
        if let Some(t) = self.tray.as_mut() {
            t.set_tip(&tip);
        }
        let flags = crate::tray::Tray::take_flags();
        if flags == 0 {
            return;
        }
        if flags & crate::tray::FLAG_SHOW != 0 {
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        if flags & crate::tray::FLAG_MENU != 0 {
            let Some(t) = self.tray.as_ref() else {
                return;
            };
            match t.popup() {
                Some(crate::tray::MenuPick::Show) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Some(crate::tray::MenuPick::Hide) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                }
                Some(crate::tray::MenuPick::Exit) => {
                    // v1.90：迁移中不许从托盘退出（拷到一半退出 = 半套文件）
                    if self.migrating() {
                        self.status =
                            "正在迁移软件保存目录，先别退出（迁移完成后自动解锁）".to_string();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        return;
                    }
                    // 真退出：先摘图标，免得进程没了还留一个"僵尸图标"在通知区
                    self.tray = None;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                None => {}
            }
        }
    }

    fn read_geom(&self, ctx: &egui::Context) -> (f32, f32, f32, f32) {
        ctx.input(|i| {
            let vp = i.viewport();
            let r = vp.inner_rect.unwrap_or(Rect::NOTHING);
            let o = vp.outer_rect.unwrap_or(Rect::NOTHING);
            (r.width(), r.height(), o.min.x, o.min.y)
        })
    }

    /// 偏好变化后落盘（bench 模式与 `--shot` 一次性运行不写）
    fn touch_prefs(&mut self) {
        if !self.persist_prefs || self.shot.is_some() {
            return;
        }
        if let Err(e) = self.prefs.save(&self.root) {
            crate::log::warn(format!("设置保存失败：{e}"));
            self.status = format!("设置保存失败：{e}");
        }
    }

    /// FR-14.10：把排队中的写操作按序补做（更新结束后调用一次）
    fn flush_queue(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let n = self.queue.len();
        while let Some(job) = self.queue.pop_front() {
            match job {
                WriteJob::Import(paths) => self.import_paths(paths),
                WriteJob::Delete(id, meta_only) => {
                    if let Some(idx) = self.catalog.packages.iter().position(|p| p.id == id) {
                        self.delete_package(idx, meta_only);
                    }
                }
                WriteJob::EmptyTrash => {
                    self.empty_trash();
                }
            }
        }
        self.status = format!("更新已结束，排队中的 {n} 项写操作已补做");
        crate::log::info(format!("写队列补做：{n} 项"));
    }

    /// 更新进行中就把写操作排队，返回 true 表示已入队（调用方直接返回）
    fn queued_instead(&mut self, job: WriteJob) -> bool {
        if self.readonly {
            return false;
        }
        if !matches!(self.apply, ApplyState::Running { .. }) {
            return false;
        }
        self.queue.push_back(job);
        self.status = format!(
            "正在应用更新：已排队 {} 项写操作，结束后自动执行",
            self.queue.len()
        );
        true
    }

    fn rebuild(&mut self) {
        let kw = self.search.trim().to_lowercase();
        let cat = self.cat.clone();
        let mut list: Vec<usize> = self
            .catalog
            .packages
            .iter()
            .enumerate()
            .filter(|(_, p)| match cat.as_deref() {
                None => true,
                Some(VIEW_FAV) => p.favorite,
                Some(VIEW_RECENT) => !launched_of(p).is_empty(),
                Some(c) => p.category_id == c,
            })
            .filter(|(_, p)| {
                kw.is_empty()
                    || p.name.to_lowercase().contains(&kw)
                    || p.id.to_lowercase().contains(&kw)
                    || p.description.to_lowercase().contains(&kw)
                    || p.tags.iter().any(|t| t.to_lowercase().contains(&kw))
                    // FR-03.6：纯 ASCII 的关键词才走拼音首字母（"wlgj" 命中"网络工具"）
                    || (kw.is_ascii() && crate::pinyin::initials(&p.name).contains(&kw))
            })
            .map(|(i, _)| i)
            .collect();

        // 排序（详细列表可点表头改，其他视图沿用同一状态）
        let pkgs = &self.catalog.packages;
        let sort = self.prefs.sort;
        list.sort_by(|&a, &b| {
            let (pa, pb) = (&pkgs[a], &pkgs[b]);
            let ord = match sort {
                Sort::Name => pa.name.to_lowercase().cmp(&pb.name.to_lowercase()),
                Sort::Version => cmp_version(&pa.version, &pb.version),
                Sort::Programs => pa.programs.len().cmp(&pb.programs.len()),
                Sort::Size => pkg_size(pa).cmp(&pkg_size(pb)),
                // 没启动过的排最后（不论升降序都由 reverse 统一处理）
                Sort::Launched => {
                    let (ka, kb) = (launched_of(pa), launched_of(pb));
                    match (ka.is_empty(), kb.is_empty()) {
                        (true, true) => std::cmp::Ordering::Equal,
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        _ => ka.cmp(kb),
                    }
                }
                // 没时间的排最后，和"最近启动"一个口径
                Sort::Updated => {
                    let (ka, kb) = (updated_of(pa), updated_of(pb));
                    match (ka.is_empty(), kb.is_empty()) {
                        (true, true) => std::cmp::Ordering::Equal,
                        (true, false) => std::cmp::Ordering::Less,
                        (false, true) => std::cmp::Ordering::Greater,
                        _ => ka.cmp(kb),
                    }
                }
            };
            if self.prefs.sort_desc {
                ord.reverse()
            } else {
                ord
            }
        });

        // 最近使用：按启动时间倒序（这是这个视图唯一说得通的顺序，盖掉用户排序）
        if cat.as_deref() == Some(VIEW_RECENT) {
            let pkgs = &self.catalog.packages;
            list.sort_by(|&a, &b| launched_of(&pkgs[b]).cmp(launched_of(&pkgs[a])));
        }

        self.visible = list;
        if self.sel.is_some_and(|s| s >= self.visible.len()) {
            self.sel = None;
        }
    }

    fn reload(&mut self) {
        let (c, o, w) = Catalog::load(&self.root);
        self.catalog = c;
        self.origin = o;
        self.hw = sysinfo::collect();
        self.prefs = Settings::load(&self.root);
        self.disk = sysinfo::disk_of(&self.root);
        self.disk_at = Some(Instant::now());
        self.rebuild();
        self.status = w.unwrap_or_else(|| "已重新加载清单与硬件信息".to_string());
    }

    /// v1.83：顶栏「刷新」——按用户对"刷新"的预期真正重扫一遍。
    ///
    /// v1.82 以前这里只做 `Catalog::load` + `rebuild`：只要没有人从外部改过
    /// `catalog.json`，界面上一个像素都不会变，那句"已重新加载"又是 11 px 的灰字，
    /// 用户点完只能得出"按钮坏了"（用户报的就是这个）。
    /// 现在三件事一起做：① 以磁盘清单为准重读（含设置、硬件、磁盘容量）；
    /// ② 逐包重算磁盘上的真实占用，变了就写回并重建界面；
    /// ③ 把结果说清楚——状态栏 + toast，不再靠一行小字传递"我干了活"。
    fn refresh_from_disk(&mut self, ctx: &egui::Context) {
        // ① 清单、设置、硬件信息、磁盘容量全部重读
        self.reload();

        // ② 逐包核对磁盘：体积变了就更新，目录没了就记一笔。
        // v1.84：这一步挪到后台线程——实测 apps 树 4 千个文件 / 1.7 GB，
        // 在界面线程里逐包递归会把点击"刷新"变成一次明显卡顿。
        self.icons.clear();
        self.rebuild();
        self.start_rescan(ctx, false);

        // ③ 说清楚在干什么（结果由后台线程回报后补全）
        let (n, c) = (self.catalog.packages.len(), self.catalog.categories.len());
        let msg = format!("已刷新：{n} 个包 / {c} 个分类，正在核对磁盘占用…");
        self.status = msg.clone();
        self.toast = Some((msg, Instant::now()));
        crate::log::info("手动刷新：清单已重载，体积核对转到后台");
    }

    /// v1.84：后台重扫所有包的磁盘占用（`refresh_from_disk` 的第二步）。
    ///
    /// 线程里跑的是同一份 `rescan_pkg_sizes`（纯函数、带单测），
    /// 回来只把「id → 新体积」和两个计数交回界面线程，写盘与重建都在主线程做。
    fn start_rescan(&mut self, ctx: &egui::Context, silent: bool) {
        if self.readonly {
            return;
        }
        self.rescan_silent = silent;
        let root = self.root.clone();
        let mut pkgs = self.catalog.packages.clone();
        let ctx2 = ctx.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.rescan_rx = Some(rx);
        std::thread::spawn(move || {
            let (resized, missing) = rescan_pkg_sizes(&mut pkgs, &root);
            let sizes: Vec<(String, u64)> =
                pkgs.iter().map(|p| (p.id.clone(), pkg_size(p))).collect();
            let _ = tx.send(RescanMsg {
                sizes,
                resized,
                missing,
            });
            ctx2.request_repaint();
        });
    }

    /// 收后台体积重扫的结果：写回清单、落盘、重建界面；手动刷新给 toast，启动静默核对只记日志
    fn poll_rescan(&mut self) {
        // 先把接收结果取成 owned，避免借用 self.rescan_rx 期间再改字段
        let recv = self.rescan_rx.as_ref().map(|rx| rx.try_recv());
        let Some(recv) = recv else {
            return;
        };
        let RescanMsg {
            sizes,
            resized,
            missing,
        } = match recv {
            Ok(m) => m,
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.rescan_rx = None;
                self.rescan_silent = false;
                return;
            }
        };
        self.rescan_rx = None;
        let silent = self.rescan_silent;
        self.rescan_silent = false;
        for (id, bytes) in sizes {
            if let Some(p) = self.catalog.packages.iter_mut().find(|p| p.id == id)
                && bytes > 0
                && bytes != pkg_size(p)
            {
                p.extra
                    .insert("size_bytes".to_string(), serde_json::json!(bytes));
            }
        }
        if resized > 0
            && !self.readonly
            && self.shot.is_none()
            && let Err(e) = self.catalog.save(&self.root)
        {
            crate::log::warn(format!("刷新后回写清单失败：{e}"));
        }
        self.rebuild();

        if silent {
            // v1.90.1：启动后的自动核对只补数据，不抢状态栏文案、不弹 Toast
            crate::log::info(format!(
                "启动后台体积核对完成：{resized} 个体积更新，{missing} 个目录缺失"
            ));
            return;
        }

        let (n, c) = (self.catalog.packages.len(), self.catalog.categories.len());
        let mut msg = format!("已刷新：{n} 个包 / {c} 个分类");
        if resized > 0 {
            msg.push_str(&format!("，{resized} 个体积有变化"));
        }
        if missing > 0 {
            msg.push_str(&format!("，{missing} 个目录不见了"));
        }
        self.status = msg.clone();
        self.toast = Some((msg, Instant::now()));
        crate::log::info("手动刷新完成（后台体积重扫）");
    }

    /// v1.90.1：启动后静默核对一次各包真实体积。
    ///
    /// 旧清单里部分包没有 `size_bytes`（GitHub/直链/手工导入、补下载路径以前都不写），
    /// 详细列表「大小」列就渲染成「—」；更新、变体下载后旧值也可能过期（实测有包记录
    /// 22.5 MB、磁盘实际 249.7 MB）。这里复用手动刷新的后台重扫管线，启动 4 秒后跑一次，
    /// 不弹 Toast、不覆盖状态栏；迁移 / 应用更新 / 下载 / 补下载在跑时每 5 秒顺延，
    /// 避免和大文件 I/O 抢 U 盘带宽。
    fn poll_startup_rescan(&mut self, ctx: &egui::Context) {
        let Some(at) = self.startup_rescan_at else {
            return;
        };
        // 手动刷新等已经在扫：本次启动任务直接作废，避免重复扫两遍
        if self.rescan_rx.is_some() {
            self.startup_rescan_at = None;
            return;
        }
        if self.readonly || self.shot.is_some() || !self.persist_prefs {
            self.startup_rescan_at = None;
            return;
        }
        if Instant::now() < at {
            return;
        }
        let busy = self.migrating()
            || matches!(self.apply, ApplyState::Running { .. })
            || self.dl.iter().any(|j| j.done.is_none() && !j.paused)
            || self.upds.iter().any(|j| j.done.is_none() && !j.paused)
            || self.var.iter().any(|j| j.done.is_none() && !j.paused)
            || self.fill_rx.is_some()
            || !self.gh_queue.is_empty();
        if busy {
            self.startup_rescan_at = Some(Instant::now() + Duration::from_secs(5));
            return;
        }
        self.startup_rescan_at = None;
        crate::log::info("启动后后台核对各包体积（静默）…");
        self.start_rescan(ctx, true);
    }

    /// v1.83：窗口底部居中的反馈条，3 秒后自动消失。
    ///
    /// 以前 `toast` 只在详情抽屉里画——顶栏的「刷新」「切换深浅色」这类动作
    /// 窗口里没有任何落点，只能改一行 11 px 的灰字，用户点完会以为按钮坏了。
    /// 抽屉开着时不重复画：那种场景抽屉里已经有就地提示。
    fn draw_toast(&mut self, ctx: &egui::Context) {
        if self.detail.is_some() {
            return;
        }
        let Some((msg, at)) = self.toast.clone() else {
            return;
        };
        let left = 3.0 - at.elapsed().as_secs_f32();
        if left <= 0.0 {
            self.toast = None;
            return;
        }
        egui::Area::new(egui::Id::unique("toast_feedback"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -42.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                let p = theme::pal(ui);
                egui::Frame::new()
                    .fill(p.card)
                    .stroke(egui::Stroke::new(1.0, p.accent))
                    .corner_radius(CornerRadius::same(10))
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(msg)
                                .size(theme::fs(12.0))
                                .color(p.accent_dark),
                        );
                    });
            });
        ctx.request_repaint_after(Duration::from_millis(120));
    }

    /// 盘容量低频刷新：30 秒或换过数据目录才重查，避免每帧调 API
    fn refresh_disk(&mut self) {
        let stale = self
            .disk_at
            .map(|t| t.elapsed().as_secs_f64() > 30.0)
            .unwrap_or(true);
        if stale && !self.root.as_os_str().is_empty() {
            self.disk = sysinfo::disk_of(&self.root);
            self.disk_at = Some(Instant::now());
        }
    }

    /// 包内不存在 dir 时按 apps/<包 id> 兜底；引用模式直接返回被引用的外部目录
    fn pkg_dir(&self, idx: usize) -> PathBuf {
        pkg_dir_of(&self.root, &self.catalog.packages[idx])
    }

    /// 卡片代表程序（default 优先）的可执行文件路径
    fn exe_path(&self, idx: usize) -> Option<PathBuf> {
        let pkg = &self.catalog.packages[idx];
        let prog = pkg
            .programs
            .iter()
            .find(|p| p.default)
            .or_else(|| pkg.programs.first())?;
        if prog.exe.is_empty() {
            return None;
        }
        let p = PathBuf::from(&prog.exe);
        Some(if p.is_absolute() {
            p
        } else {
            self.pkg_dir(idx).join(p)
        })
    }

    /// 首次渲染某卡时提取图标并上传纹理；失败则缓存 None，不反复重试。
    /// `px` 为提取边长，按当前 DPI 与视图档位计算，避免高缩放下图标糊。
    fn ensure_icon(&mut self, ctx: &egui::Context, idx: usize, px: u32) {
        if self.icons.contains_key(&(idx, px)) {
            return;
        }
        let name = self.catalog.packages[idx].id.clone();
        let tex = self.exe_path(idx).and_then(|p| {
            if !p.is_file() {
                crate::log::warn(format!("图标跳过（文件不存在）：{}", p.display()));
                return None;
            }
            match icon::extract(&p.to_string_lossy(), px) {
                Some(ic) => Some(ctx.load_texture(
                    format!("icon:{name}:{px}"),
                    egui::ColorImage::from_rgba_unmultiplied(
                        [ic.size as usize, ic.size as usize],
                        &ic.rgba,
                    ),
                    egui::TextureOptions::LINEAR,
                )),
                None => {
                    crate::log::warn(format!(
                        "图标提取失败：{} → {}",
                        p.display(),
                        icon::diagnose(&p.to_string_lossy(), px)
                    ));
                    None
                }
            }
        });
        self.icons.insert((idx, px), tex);
    }

    // ------------------------------------------------------------ 拖放导入（S4）

    /// 处理拖入窗口的本地文件/文件夹：文件夹 = 一个包，里面每个 exe 一个程序
    fn handle_drop(&mut self, files: Vec<egui::DroppedFileHandle>) {
        if files.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = files.iter().map(|f| f.path().to_path_buf()).collect();
        self.import_paths(paths);
    }

    /// 导入实现（拖放与 `--import` 共用）
    fn import_paths(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        // v1.52 迁移：拖进来的 `.json` 当成**软件包清单**处理（"换电脑只带一个 json"这条路）。
        // 必须先于下面的 exe/压缩包分支判断——json 不是可登记的程序，走老路只会报"没找到 exe"。
        let (lists, rest): (Vec<PathBuf>, Vec<PathBuf>) = paths.into_iter().partition(|p| {
            p.extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
        });
        if !lists.is_empty() {
            for p in &lists {
                self.import_list_file(p);
            }
        }
        if rest.is_empty() {
            return;
        }
        let paths = rest;
        if self.readonly {
            self.status = "只读模式：数据目录不可写，登记 / 更新 / 删除均已禁用".to_string();
            crate::log::warn("导入被拒绝：只读模式");
            return;
        }
        if self.queued_instead(WriteJob::Import(paths.clone())) {
            return;
        }
        let cat_id = self.cat.clone().unwrap_or_else(|| "cat_other".to_string());
        let Some(cat) = self.catalog.category(&cat_id) else {
            self.status = "导入失败：找不到目标分类，请先选中一个分类".to_string();
            return;
        };

        let mut ok_names: Vec<String> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        let mut errors: Vec<String> = Vec::new();

        for path in paths {
            // 压缩包：先解到临时目录，再当成文件夹导入（解压出的 dll/资源要一起进去）
            if crate::unpack::is_archive(&path) {
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "未命名".to_string());
                let stage = self
                    .root
                    .join("data")
                    .join("tmp")
                    .join(format!("import-{}", crate::install::stamp()));
                let _ = std::fs::remove_dir_all(&stage);
                let is_7z = path
                    .extension()
                    .map(|e| e.to_string_lossy().to_ascii_lowercase() == "7z")
                    .unwrap_or(false);
                let res = if is_7z {
                    match crate::unpack::find_7z(&self.root) {
                        Some(exe) => crate::unpack::extract_7z(&exe, &path, &stage),
                        None => Err(
                            "解压 .7z 需要 7z.exe：把 7z.exe 放到程序目录的 tools\\ 下，\
                             或安装 7-Zip 后重试（.zip 不需要）"
                                .to_string(),
                        ),
                    }
                } else {
                    crate::unpack::extract_zip(&path, &stage)
                };
                match res {
                    Ok(()) => {
                        let root_dir = crate::unpack::archive_root(&stage);
                        match self.import_dir_package(&cat, &stem, &root_dir) {
                            Ok((idx, n)) => {
                                let new_id = self.catalog.packages[idx].id.clone();
                                ok_names.push(format!(
                                    "{}（{n} 个程序）",
                                    self.catalog.packages[idx].name
                                ));
                                // v1.90.1：手工导入也立刻量体积，大小列不留空
                                self.refresh_pkg_size(&new_id);
                            }
                            Err(e) => errors.push(format!("{stem}：{e}")),
                        }
                    }
                    Err(e) => errors.push(format!("{stem}：{e}")),
                }
                let _ = std::fs::remove_dir_all(&stage);
                continue;
            }

            let (pkg_name, exes): (String, Vec<PathBuf>) = if path.is_dir() {
                // FR-07.5：文件夹按"整包"导入——exe、dll、资源整棵树搬走
                let name = path
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "未命名".to_string());
                match self.import_dir_package(&cat, &name, &path) {
                    Ok((idx, n)) => {
                        let new_id = self.catalog.packages[idx].id.clone();
                        ok_names.push(format!("{}（{n} 个程序）", self.catalog.packages[idx].name));
                        self.refresh_pkg_size(&new_id);
                    }
                    Err(e) => errors.push(format!("{name}：{e}")),
                }
                continue;
            } else if is_launchable(&path) {
                let name = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "未命名".to_string());
                (name, vec![path])
            } else {
                skipped.push(format!(
                    "{}（不是 exe / msi 或文件夹）",
                    path.file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default()
                ));
                continue;
            };

            if exes.is_empty() {
                skipped.push(format!("{pkg_name}（目录内没有 exe）"));
                continue;
            }

            match self.import_package(&cat, &pkg_name, &exes) {
                Ok((idx, n)) => {
                    let new_id = self.catalog.packages[idx].id.clone();
                    ok_names.push(format!("{}（{n} 个程序）", self.catalog.packages[idx].name));
                    self.refresh_pkg_size(&new_id);
                }
                Err(e) => errors.push(format!("{pkg_name}：{e}")),
            }
        }

        if !ok_names.is_empty() {
            crate::log::info(format!(
                "导入 {} 个包到「{}」：{}",
                ok_names.len(),
                cat.name,
                ok_names.join("、")
            ));
            // v1.91：拖入 / 选择目录导入完成，固定盘防抖刷新 apps 总大小
            self.request_apps_total_refresh();
        }
        for e in &errors {
            crate::log::warn(format!("导入失败：{e}"));
        }

        let mut msg = String::new();
        if !ok_names.is_empty() {
            msg.push_str(&format!(
                "已导入 {} 个包到「{}」：{}",
                ok_names.len(),
                cat.name,
                ok_names.join("、")
            ));
        }
        if !skipped.is_empty() {
            if !msg.is_empty() {
                msg.push('；');
            }
            msg.push_str(&format!("跳过 {}：{}", skipped.len(), skipped.join("、")));
        }
        if !errors.is_empty() {
            if !msg.is_empty() {
                msg.push('；');
            }
            msg.push_str(&format!("失败 {}：{}", errors.len(), errors.join("、")));
        }
        self.status = if msg.is_empty() {
            "没有可导入的文件".to_string()
        } else {
            msg
        };
    }

    /// FR-07.5：整目录导入——把绿色软件的整棵树搬进 `apps/<分类>/<id>/`，
    /// 再递归扫出里面的 exe 登记成程序（相对路径），dll / 资源原地保留。
    fn import_dir_package(
        &mut self,
        cat: &model::Category,
        name: &str,
        src: &std::path::Path,
    ) -> Result<(usize, usize), String> {
        let base_id = model::slug(name);
        let mut id = base_id.clone();
        let mut n = 2;
        while self.catalog.packages.iter().any(|p| p.id == id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        let cat_dir = if cat.dir.is_empty() {
            cat.id.as_str()
        } else {
            cat.dir.as_str()
        };
        let dest = self.root.join(format!("apps/{cat_dir}/{id}"));
        if dest.is_dir() {
            let _ = std::fs::remove_dir_all(&dest);
        }
        if let Err(e) = crate::unpack::copy_tree(src, &dest) {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(format!("复制目录失败：{e}"));
        }

        let rels = scan_exes(&dest);
        if rels.is_empty() {
            let _ = std::fs::remove_dir_all(&dest);
            return Err("目录里没有 exe".to_string());
        }

        // 默认程序：优先和包名同名的那只，否则取第一个（uninstall 之类放进子目录就不抢了）
        let want = model::slug(name);
        let mut programs: Vec<Program> = Vec::new();
        for rel in rels {
            let fname = std::path::Path::new(&rel)
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| rel.clone());
            let stem = std::path::Path::new(&rel)
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut extra = Extra::new();
            extra.insert(
                "source".to_string(),
                serde_json::json!({ "type": "none", "reason": "手工导入，无更新源" }),
            );
            extra.insert(
                "note".to_string(),
                serde_json::json!("手工拖入，整包更新时默认保留"),
            );
            programs.push(Program {
                id: model::slug(&stem),
                name: fname,
                exe: rel.clone(),
                default: false,
                run_as_admin: false,
                extra,
            });
            if model::slug(&stem) == want {
                // 同名的挪到最前，下面统一把第一条设为默认
                if let Some(p) = programs.pop() {
                    programs.insert(0, p);
                }
            }
        }
        if let Some(p0) = programs.first_mut() {
            p0.default = true;
        }

        let prog_n = programs.len();
        let mut extra = Extra::new();
        extra.insert(
            "added_at".to_string(),
            serde_json::json!(model::now_local_iso()),
        );
        extra.insert("update_policy".to_string(), serde_json::json!("none"));
        extra.insert(
            "note".to_string(),
            serde_json::json!("手工导入的包，没有可解析的更新源"),
        );
        self.catalog.packages.push(Package {
            id: id.clone(),
            name: name.to_string(),
            category_id: cat.id.clone(),
            description: String::new(),
            version: String::new(),
            dir: format!("apps/{cat_dir}/{id}"),
            favorite: false,
            tags: Vec::new(),
            programs,
            extra,
        });
        if let Err(e) = self.catalog.save(&self.root) {
            let idx = self.catalog.packages.len() - 1;
            self.catalog.packages.remove(idx);
            let _ = std::fs::remove_dir_all(&dest);
            return Err(format!("写入清单失败：{e}"));
        }
        self.icons.clear();
        self.rebuild();
        let idx = self.catalog.packages.len() - 1;
        Ok((idx, prog_n))
    }

    /// 把一个包（若干 exe）复制进 apps/<分类>/<包 id>/ 并落盘清单；失败尽力回滚
    /// FR-04.6：新建引用包。不建 apps 目录、不复制任何文件，只把外部目录登记进清单。
    fn import_reference(
        &mut self,
        cat: &model::Category,
        name: &str,
        ref_path: &str,
    ) -> Result<usize, String> {
        let base_id = model::slug(name);
        let mut id = base_id.clone();
        let mut n = 2;
        while self.catalog.packages.iter().any(|p| p.id == id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }
        let mut extra = Extra::new();
        extra.insert("mode".to_string(), serde_json::json!("reference"));
        extra.insert(
            "ref_path".to_string(),
            serde_json::json!(ref_path.trim().to_string()),
        );
        extra.insert(
            "added_at".to_string(),
            serde_json::json!(model::now_local_iso()),
        );
        extra.insert("update_policy".to_string(), serde_json::json!("none"));
        extra.insert(
            "note".to_string(),
            serde_json::json!("引用模式：程序留在原处，本清单只登记路径"),
        );
        self.catalog.packages.push(Package {
            id,
            name: name.to_string(),
            category_id: cat.id.clone(),
            description: String::new(),
            version: String::new(),
            dir: String::new(),
            favorite: false,
            tags: Vec::new(),
            programs: Vec::new(),
            extra,
        });
        let idx = self.catalog.packages.len() - 1;
        if let Err(e) = self.catalog.save(&self.root) {
            self.catalog.packages.pop();
            return Err(format!("写入清单失败：{e}"));
        }
        self.origin = Origin::Local;
        Ok(idx)
    }

    fn import_package(
        &mut self,
        cat: &model::Category,
        name: &str,
        exes: &[PathBuf],
    ) -> Result<(usize, usize), String> {
        let base_id = model::slug(name);
        let mut id = base_id.clone();
        let mut n = 2;
        while self.catalog.packages.iter().any(|p| p.id == id) {
            id = format!("{base_id}-{n}");
            n += 1;
        }

        let cat_dir = if cat.dir.is_empty() {
            cat.id.as_str()
        } else {
            cat.dir.as_str()
        };
        let rel_dir = format!("apps/{cat_dir}/{id}");
        let dest = self.root.join(&rel_dir);
        std::fs::create_dir_all(&dest).map_err(|e| format!("创建目录失败：{e}"))?;

        let mut copied: Vec<PathBuf> = Vec::new();
        let mut programs: Vec<Program> = Vec::new();
        for exe in exes {
            let fname = exe
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let target = dest.join(&fname);
            if target != *exe {
                if let Err(e) = std::fs::copy(exe, &target) {
                    for c in &copied {
                        let _ = std::fs::remove_file(c);
                    }
                    return Err(format!("复制 {fname} 失败：{e}"));
                }
                copied.push(target);
            }

            let stem = exe
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let mut extra = Extra::new();
            extra.insert(
                "source".to_string(),
                serde_json::json!({ "type": "none", "reason": "手工导入，无更新源" }),
            );
            extra.insert(
                "note".to_string(),
                serde_json::json!("手工拖入，整包更新时默认保留"),
            );
            let is_first = programs.is_empty();
            programs.push(Program {
                id: model::slug(&stem),
                name: fname.clone(),
                exe: fname,
                default: is_first,
                run_as_admin: false,
                extra,
            });
        }

        let prog_n = programs.len();
        let mut extra = Extra::new();
        extra.insert(
            "added_at".to_string(),
            serde_json::json!(model::now_local_iso()),
        );
        extra.insert("update_policy".to_string(), serde_json::json!("none"));
        extra.insert(
            "note".to_string(),
            serde_json::json!("手工导入的包，没有可解析的更新源"),
        );

        self.catalog.packages.push(Package {
            id,
            name: name.to_string(),
            category_id: cat.id.clone(),
            description: String::new(),
            version: String::new(),
            dir: rel_dir,
            favorite: false,
            tags: Vec::new(),
            programs,
            extra,
        });
        let idx = self.catalog.packages.len() - 1;

        if let Err(e) = self.catalog.save(&self.root) {
            self.catalog.packages.pop();
            for c in &copied {
                let _ = std::fs::remove_file(c);
            }
            return Err(format!("写入清单失败：{e}"));
        }

        self.origin = Origin::Local;
        self.icons.clear();
        self.rebuild();
        Ok((idx, prog_n))
    }

    /// 启动包内 default 程序（无 default 则取第一个）
    fn launch(&mut self, pkg_idx: usize) {
        let pkg = &self.catalog.packages[pkg_idx];
        let Some(pos) =
            pkg.programs
                .iter()
                .position(|p| p.default)
                .or(if pkg.programs.is_empty() {
                    None
                } else {
                    Some(0)
                })
        else {
            self.status = format!("「{}」里还没有登记任何程序", pkg.name);
            return;
        };
        self.launch_program(pkg_idx, pos);
    }

    /// FR-06.2 / FR-06.3：按程序启动，支持 `args`、`workdir` 与 `run_as_admin`
    fn launch_program(&mut self, pkg_idx: usize, prog_idx: usize) {
        let pkg = &self.catalog.packages[pkg_idx];
        let Some(prog) = pkg.programs.get(prog_idx).cloned() else {
            return;
        };
        let pkg_name = pkg.name.clone();
        let is_ref = pkg.is_reference();
        let base = self.pkg_dir(pkg_idx);
        let exe = resolve_exe_path(&base, &prog.exe);

        if !exe.exists() {
            // FR-04.6：引用模式的失败原因和"文件被删了"不是一回事——盘没插/目录被移走才是常态
            self.status = if is_ref {
                format!(
                    "引用的路径不可用：{}（所在磁盘未插入或目录已移走）",
                    base.display()
                )
            } else {
                format!("文件不存在：{}", exe.display())
            };
            crate::log::warn(format!(
                "启动失败 {}/{}：文件不存在 {}",
                pkg_name,
                prog.name,
                exe.display()
            ));
            return;
        }

        let args = prog
            .extra
            .get("args")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let workdir = prog
            .extra
            .get("workdir")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        // 与编辑器里显示的「实际工作目录」共用同一解析，保证所见即所启
        let cwd = resolve_workdir(&base, &exe, &workdir);
        if !cwd.exists() {
            self.status = format!("工作目录不存在：{}", cwd.display());
            return;
        }

        if prog.run_as_admin {
            let arg_opt = if args.is_empty() {
                None
            } else {
                Some(args.as_str())
            };
            return match crate::shell::run_as_admin(&exe, arg_opt, Some(&cwd)) {
                Ok(_) => {
                    self.status = format!("已以管理员身份启动 {pkg_name} · {}", prog.name);
                    crate::log::info(format!("启动（提权）{pkg_name} · {}", prog.name));
                    self.mark_launched(pkg_idx);
                }
                Err(e) => {
                    crate::log::error(format!("提权启动失败 {pkg_name} · {}：{e}", prog.name));
                    self.status = e;
                }
            };
        }

        let argv = split_args(&args);
        match std::process::Command::new(&exe)
            .args(&argv)
            .current_dir(&cwd)
            .spawn()
        {
            Ok(_) => {
                let tag = if argv.is_empty() {
                    String::new()
                } else {
                    format!("（{} 个参数）", argv.len())
                };
                self.status = format!("已启动 {pkg_name} · {}{tag}", prog.name);
                crate::log::info(format!("启动 {pkg_name} · {}{tag}", prog.name));
                self.mark_launched(pkg_idx);
            }
            Err(e) => {
                // v1.93：os error 740（ERROR_ELEVATION_REQUIRED）= exe 清单要求管理员，
                // 普通 CreateProcess 直接被拒。自动改走 UAC 提权重试一次；成功后回写
                // run_as_admin，以后直接提权，不再先失败一次。用户在 UAC 点「否」（错误码 5）
                // 或其他失败时不回写，只如实报错。
                if is_elevation_required(&e) {
                    crate::log::warn(format!(
                        "普通启动被拒（需要提升，os error 740），改用管理员身份重试：{pkg_name} · {}",
                        prog.name
                    ));
                    let arg_opt = if args.is_empty() {
                        None
                    } else {
                        Some(args.as_str())
                    };
                    match crate::shell::run_as_admin(&exe, arg_opt, Some(&cwd)) {
                        Ok(_) => {
                            if let Some(pkg) = self.catalog.packages.get_mut(pkg_idx)
                                && let Some(pg) = pkg.programs.get_mut(prog_idx)
                            {
                                pg.run_as_admin = true;
                            }
                            // mark_launched 统一落盘（含 admin 回写与 last_launched_at），并刷新最近列表
                            self.mark_launched(pkg_idx);
                            self.status = format!(
                                "该程序需要管理员权限，已提权启动并记住：{pkg_name} · {}",
                                prog.name
                            );
                            crate::log::info(format!(
                                "启动（提权·740 兜底并回写）{pkg_name} · {}",
                                prog.name
                            ));
                        }
                        Err(ue) => {
                            crate::log::error(format!(
                                "提权启动失败 {pkg_name} · {}：{ue}",
                                prog.name
                            ));
                            self.status = ue;
                        }
                    }
                } else {
                    crate::log::error(format!("启动失败 {pkg_name} · {}：{e}", prog.name));
                    self.status = format!("启动失败：{e}");
                }
            }
        }
    }

    /// FR-05.13：收藏开关。`--shot` / bench 不写盘。
    fn toggle_fav(&mut self, pkg_idx: usize) {
        let Some(p) = self.catalog.packages.get(pkg_idx) else {
            return;
        };
        let name = p.name.clone();
        let on = !p.favorite;
        if let Some(why) = self.write_gate() {
            self.status = why;
            return;
        }
        self.catalog.packages[pkg_idx].favorite = on;
        self.status = if on {
            format!("已收藏「{name}」")
        } else {
            format!("已取消收藏「{name}」")
        };
        self.catalog.save(&self.root).ok();
        self.rebuild();
    }

    /// FR-05.2a：记下最近启动时间（详细列表可看、可排序）。
    /// bench / --shot 一次性运行不写盘，避免污染真实清单。
    fn mark_launched(&mut self, pkg_idx: usize) {
        if !self.persist_prefs || self.shot.is_some() {
            return;
        }
        let now = crate::model::now_local_iso();
        if let Some(p) = self.catalog.packages.get_mut(pkg_idx) {
            p.extra
                .insert("last_launched_at".to_string(), serde_json::json!(now));
        }
        if let Err(e) = self.catalog.save(&self.root) {
            crate::log::warn(format!("启动时间写入失败：{e}"));
        }
        // 正停在「最近使用」里启动，列表顺序要立刻反映出来
        if self.cat.as_deref() == Some(VIEW_RECENT) {
            self.rebuild();
            self.sel = None;
        }
    }

    // ---------------------------------------- FR-14.5 / 14.6 / 14.7 删除 · 回收站 · 撤销

    fn trash_root(&self) -> PathBuf {
        self.root.join("data").join(".trash")
    }

    /// FR-14.5：删除一个包。
    /// `meta_only = false` → 整个包目录 rename 进 `data/.trash/<时间戳>-<id>/`（同盘秒完成，进程句柄占用会失败并原样保留）；
    /// `meta_only = true`  → 只清清单条目，文件原地不动。
    /// 清单保存失败会把目录搬回原位、把条目插回原下标，做到"要么全成、要么没动"。
    /// v1.56：把一个包挪到另一个分类。目录跟着走，清单最后才落盘，落盘失败原样退回。
    ///
    /// 引用模式（`ref_path`）不动文件——那个目录不属于本 U 盘，只改登记的分类。
    fn move_package_to(&mut self, pkg_idx: usize, new_cat: String) {
        if let Some(why) = self.write_gate() {
            self.status = why;
            return;
        }
        if self.shot.is_some() || !self.persist_prefs {
            self.status = "试运行/截图模式不改清单".to_string();
            return;
        }
        let Some(pkg) = self.catalog.packages.get(pkg_idx).cloned() else {
            return;
        };
        if pkg.category_id == new_cat {
            return;
        }
        let Some(cat) = self
            .catalog
            .categories
            .iter()
            .find(|c| c.id == new_cat)
            .cloned()
        else {
            self.status = "目标分类不存在".to_string();
            return;
        };
        let cat_dir = if cat.dir.is_empty() {
            cat.id.clone()
        } else {
            cat.dir.clone()
        };
        let rel = format!("apps/{cat_dir}/{}", pkg.id);
        let from = self.pkg_dir(pkg_idx);
        let to = crate::paths::resolve(&self.root, &rel);
        let reference = pkg.ref_path().is_some();

        // 包目录 + 它的变体兄弟目录（`_macos` / `_win-arm64` …）都要一起搬，
        // 否则换完分类这些目录就成了清单外的孤儿，静静占着 U 盘。
        let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
        if !reference && from.exists() && from != to {
            match crate::variants::move_dir_with_siblings(&from, &to) {
                Ok(v) => moved = v,
                Err(e) => {
                    self.status = format!("「{}」移动失败：{e}", pkg.name);
                    return;
                }
            }
        }

        let old_dir = pkg.dir.clone();
        let old_cat = pkg.category_id.clone();
        {
            let p = &mut self.catalog.packages[pkg_idx];
            p.category_id = new_cat.clone();
            if !reference {
                p.dir = rel;
            }
        }
        if let Err(e) = self.catalog.save(&self.root) {
            // 清单存不下去：目录按逆序搬回去，字段复原
            for (src, dst) in moved.iter().rev() {
                if let Err(e2) = std::fs::rename(dst, src) {
                    crate::log::warn(format!(
                        "回滚目录失败 {} → {}：{e2}",
                        dst.display(),
                        src.display()
                    ));
                }
            }
            if let Some(p) = self.catalog.packages.get_mut(pkg_idx) {
                p.category_id = old_cat;
                p.dir = old_dir;
            }
            self.status = format!("移动失败（清单无法保存，已回滚）：{e}");
            return;
        }
        self.status = format!("「{}」已移动到「{}」", pkg.name, cat.name);
        crate::log::info(format!(
            "包移动分类：{} {} → {}（{}）",
            pkg.id,
            pkg.category_id,
            new_cat,
            if reference {
                "引用模式，未动文件"
            } else {
                "目录已搬迁"
            }
        ));
        self.rebuild();
    }

    fn delete_package(&mut self, pkg_idx: usize, meta_only: bool) {
        if self.readonly {
            self.status = "只读模式：数据目录不可写，登记 / 更新 / 删除均已禁用".to_string();
            crate::log::warn("删除被拒绝：只读模式");
            return;
        }
        if self.shot.is_some() || !self.persist_prefs {
            self.status = "试运行/截图模式不执行删除".to_string();
            return;
        }
        let want_id = self
            .catalog
            .packages
            .get(pkg_idx)
            .map(|p| p.id.clone())
            .unwrap_or_default();
        if self.queued_instead(WriteJob::Delete(want_id, meta_only)) {
            return;
        }
        let Some(pkg) = self.catalog.packages.get(pkg_idx).cloned() else {
            return;
        };
        let base = self.pkg_dir(pkg_idx);
        let mut to = PathBuf::new();
        // v1.31：变体目录（`_macos` / `_win-arm64` / `_linux` …）也要跟着包走，
        // 所以回收站与时间戳提前算好，包目录和兄弟目录用同一个 stamp。
        let mut extras: Vec<(PathBuf, PathBuf)> = Vec::new();

        if !meta_only && (base.exists() || !variant_dirs(&base).is_empty()) {
            let trash = self.trash_root();
            if let Err(e) = std::fs::create_dir_all(&trash) {
                self.status = format!("创建回收站目录失败：{e}");
                return;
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
                    self.status = format!(
                        "「{}」目录被占用（先关掉里面的程序）或不可写：{e}",
                        pkg.name
                    );
                    return;
                }
            }
            // 以前只搬包目录，删完之后这些目录变成清单外的孤儿，静静占着 U 盘。
            for sib in variant_dirs(&base) {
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
                    Ok(()) => {
                        crate::log::info(format!("变体目录随包删除：{}", sib.display()));
                        extras.push((sib, sto));
                    }
                    Err(e) => crate::log::warn(format!(
                        "变体目录移入回收站失败 {}：{e}（原样保留）",
                        sib.display()
                    )),
                }
            }
        }

        self.catalog.packages.remove(pkg_idx);
        if let Err(e) = self.catalog.save(&self.root) {
            // 清单保存失败：把刚搬走的包目录和变体目录都放回原位
            if !meta_only && to.exists() {
                let _ = std::fs::rename(&to, &base);
            }
            for (from, bak) in extras.drain(..) {
                let _ = std::fs::rename(&bak, &from);
            }
            let at = pkg_idx.min(self.catalog.packages.len());
            self.catalog.packages.insert(at, pkg);
            self.status = format!("删除失败（清单无法保存，已回滚）：{e}");
            return;
        }

        let name = pkg.name.clone();
        self.icons.clear();
        self.sel = None;
        self.rebuild();
        // v1.91：文件真正移入回收站才改变 apps 占用；meta_only（仅移出清单）不触发
        if !meta_only {
            self.request_apps_total_refresh();
        }
        let tail = if meta_only {
            "已从清单移除，文件原样保留".to_string()
        } else if to.as_os_str().is_empty() {
            "目录本来就不存在，只清了清单".to_string()
        } else {
            format!("已移入回收站，{} 天后自动清理", self.prefs.trash_days)
        };
        let extra_note = if extras.is_empty() {
            String::new()
        } else {
            format!("（含 {} 个变体目录）", extras.len())
        };
        self.status = format!("已删除「{name}」：{tail}{extra_note}");
        crate::log::info(format!("删除「{name}」（meta_only={meta_only}）：{tail}"));
        self.undo = Some(Undo {
            at: Instant::now(),
            pkg,
            idx: pkg_idx,
            from: base,
            to,
            meta_only,
            extras,
        });
    }

    /// FR-14.7：10 秒撤销条的回滚。目标位置被占用时不动，交给回收站手工还原。
    fn undo_delete(&mut self) {
        let Some(u) = self.undo.take() else { return };
        if !u.meta_only && u.to.exists() {
            if u.from.exists() {
                self.status = format!(
                    "原位置已被占用：{}；可稍后从回收站手工还原",
                    u.from.display()
                );
                return;
            }
            if let Some(parent) = u.from.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::rename(&u.to, &u.from) {
                self.status = format!("撤销失败（目录被占用）：{e}");
                return;
            }
        }
        // v1.31：变体目录也一起搬回来（失败只记日志，不阻断主体撤销）
        for (from, bak) in &u.extras {
            if bak.exists()
                && !from.exists()
                && let Err(e) = std::fs::rename(bak, from)
            {
                crate::log::warn(format!("撤销时变体目录还原失败 {}：{e}", from.display()));
            }
        }
        let pkg = u.pkg;
        let name = pkg.name.clone();
        let at = u.idx.min(self.catalog.packages.len());
        self.catalog.packages.insert(at, pkg);
        match self.catalog.save(&self.root) {
            Ok(_) => {
                self.icons.clear();
                self.rebuild();
                // v1.91：撤销删除把文件搬回 apps，防抖刷新总大小（纯清单撤销不触发）
                if !u.meta_only {
                    self.request_apps_total_refresh();
                }
                self.status = format!("已撤销：恢复「{name}」");
                crate::log::info(format!("撤销删除：恢复「{name}」"));
            }
            Err(e) => self.status = format!("目录已还原，但清单保存失败：{e}"),
        }
    }

    /// FR-14.6：启动时清掉超过 `trash_days` 天的回收站项目（0 = 不自动清理）
    fn purge_trash(&mut self) {
        let days = self.prefs.trash_days;
        if days == 0 || self.shot.is_some() || !self.persist_prefs {
            return;
        }
        let Ok(rd) = std::fs::read_dir(self.trash_root()) else {
            return;
        };
        let mut n = 0usize;
        for e in rd.flatten() {
            let p = e.path();
            let expired = p.is_dir()
                && e.metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .map(|d| d.as_secs() > days as u64 * 86_400)
                    .unwrap_or(false);
            if expired && std::fs::remove_dir_all(&p).is_ok() {
                n += 1;
            }
        }
        if n > 0 {
            crate::log::info(format!("启动清理了 {n} 个超过 {days} 天的回收站项目"));
        }
    }

    /// FR-14.6「清空回收站」：删掉 `data/.trash` 下所有项目，返回（项目数, 字节数）
    fn empty_trash(&mut self) -> (usize, u64) {
        if self.readonly {
            self.status = "只读模式：不能清空回收站".to_string();
            crate::log::warn("清空回收站被拒绝：只读模式");
            return (0, 0);
        }
        if self.queued_instead(WriteJob::EmptyTrash) {
            return (0, 0);
        }
        let mut n = 0usize;
        let mut bytes = 0u64;
        let Ok(rd) = std::fs::read_dir(self.trash_root()) else {
            return (0, 0);
        };
        for e in rd.flatten() {
            let p = e.path();
            if !p.is_dir() {
                continue;
            }
            bytes += dir_bytes(&p);
            if std::fs::remove_dir_all(&p).is_ok() {
                n += 1;
            }
        }
        // 清空了就没有可撤销的对象
        self.undo = None;
        (n, bytes)
    }

    /// 右键「打开所在目录」/ 详情「打开目录」：先探存在性，再交给 shell 打开
    fn open_pkg_dir(&mut self, pkg_idx: usize) {
        let base = self.pkg_dir(pkg_idx);
        let name = self.catalog.packages[pkg_idx].name.clone();
        crate::log::info(format!("打开目录：{name} → {}", base.display()));
        if !base.is_dir() {
            self.status = format!("「{name}」目录不存在：{}", base.display());
            self.toast = Some((self.status.clone(), std::time::Instant::now()));
            return;
        }
        match crate::shell::open_dir(&base) {
            Ok(()) => {
                self.status = format!("已打开 {} 的目录", base.display());
                self.toast = Some((
                    "已在资源管理器打开这个包的目录".to_string(),
                    std::time::Instant::now(),
                ));
            }
            Err(e) => {
                crate::log::warn(format!("打开目录失败：{e}"));
                self.status = format!("打开目录失败：{e}");
                self.toast = Some((self.status.clone(), std::time::Instant::now()));
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frames += 1;
        // v1.84：`--stats` 时每秒打一行帧率/重绘分档（详见 src/stats.rs）
        if let Some(s) = self.stats.as_mut() {
            s.tick();
        }
        self.sync_theme(ui.ctx());
        // v1.56：全局快捷键（F5 刷新检查 / Ctrl+F 查询 / Ctrl+N 新建 / Ctrl+, 设置 / Esc 关弹窗）
        self.hotkeys(ui.ctx());
        // v1.40：任务栏 / 标题栏图标——按当前 DPI 现生成 16/32 px 真图标后显式 WM_SETICON，
        // 不再只靠 winit 给的那张 64 px（系统缩到 16 px 会发虚，个别环境还会退回默认图标）。
        // 窗口句柄首帧才有，所以失败就留着下一帧再试；跨屏换 DPI 时按新档重画。
        let ppp = ui.ctx().pixels_per_point();
        if (!self.icon_done || (ppp - self.icon_ppp).abs() > 0.01)
            && let Some(msg) = crate::icon::install_window_icon()
        {
            self.icon_done = true;
            self.icon_ppp = ppp;
            crate::log::info(format!("窗口图标已设置：{msg}"));
        }
        self.poll_update(ui.ctx());
        self.poll_lib(ui.ctx());
        // v1.88：简介同步——先收上一批的结果，再把标记式请求落地
        self.poll_desc_sync();
        // 详情抽屉开着、而简介还是空 / 占位时，补一次上游「关于」（一个包一会话只补一次；
        // 放在这里而不是 `open_detail`，`--show-detail` 这类直接摆详情态的路径也能覆盖到）
        {
            let ask = self.detail.as_ref().and_then(|d| {
                let pk = self.catalog.packages.iter().find(|p| p.id == d.pkg_id)?;
                (!pkg_asset_rules(pk).is_empty()
                    && desc_is_placeholder(&pk.description)
                    && !self.desc_asked.contains(&pk.id))
                .then(|| pk.id.clone())
            });
            if let Some(id) = ask {
                self.desc_asked.insert(id.clone());
                if self.desc_want_one.is_none() {
                    self.desc_want_one = Some(id);
                }
            }
        }
        if self.desc_sync.is_none() {
            if let Some(id) = self.desc_want_one.take() {
                self.start_desc_sync(ui.ctx(), Some(&id));
            } else if std::mem::take(&mut self.desc_want_all) {
                self.start_desc_sync(ui.ctx(), None);
            }
        }
        // v1.52 迁移：拉清单 / 补下载两条链路各自收一次结果
        self.poll_list(ui.ctx());
        self.poll_fill(ui.ctx());
        // v1.54：设置里「验证并保存」软件源地址
        self.poll_verify(ui.ctx());
        self.poll_apply(ui.ctx());
        self.poll_dls(ui.ctx());
        self.poll_l2();
        self.poll_var_list();
        self.poll_stars();
        self.poll_var_dl(ui.ctx());
        self.poll_upds(ui.ctx());
        self.poll_fake_finish(ui.ctx());
        self.poll_dl_autoclose(ui.ctx());
        // v1.90.1：启动后静默补全各包体积（缺 size_bytes / 体积过期），忙时自动顺延
        self.poll_startup_rescan(ui.ctx());
        // v1.84：「刷新」的后台体积重扫结果（写回清单 + toast）
        self.poll_rescan();
        // v1.34：托盘图标事件（左键回窗口 / 右键菜单）
        self.poll_tray(ui.ctx());
        // v1.34：开了"关闭时收进托盘"就把关闭改成隐藏，真退出走托盘菜单
        if self.prefs.tray_on_close && ui.ctx().input(|i| i.viewport().close_requested()) {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Visible(false));
            crate::log::info("关闭窗口 → 收进托盘（tray_on_close）");
        }
        // v1.87：迁移软件保存目录期间禁止关闭软件——拷到一半退出会留下半套文件，
        // 所以直接拦掉关闭请求，并在状态栏告诉用户为什么关不掉。
        if self.migrating() && ui.ctx().input(|i| i.viewport().close_requested()) {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.status = "正在迁移软件保存目录，先别关软件（完成后会自动放开）".to_string();
        }
        // FR-14.7：撤销条 10 秒后自动消失（会话内有效，过期仍可从回收站还原）
        if self.undo.is_some() {
            if self
                .undo
                .as_ref()
                .is_some_and(|u| u.at.elapsed().as_secs_f32() > UNDO_SECS)
            {
                self.undo = None;
            } else {
                ui.ctx().request_repaint_after(Duration::from_millis(200));
            }
        }
        // v1.88：标题栏报「软件名 · N 个包 · 版本 · 本版发布日期」——版本号和日期从正文
        // 顶栏挪到这里（用户要求在"最上面的包数量"后面）；包数变化时（新建 / 删除 / 拉清单）跟着刷。
        let title_n = self.catalog.packages.len();
        if self.title_n != Some(title_n) {
            self.title_n = Some(title_n);
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Title(format!(
                    "UDiskTools · {title_n} 个包 · v{} · {}",
                    crate::BUILD_DATE_VER,
                    crate::BUILD_DATE
                )));
        }
        if self.frames == 1 {
            // FR-06.7：设了"启动后最小化"就在首帧把窗口收进任务栏
            if self.minimize_pending {
                self.minimize_pending = false;
                ui.ctx()
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                crate::log::info("启动后最小化");
            }
        }
        if self.frames == 2 && !self.printed {
            self.printed = true;
            crate::log::info(format!(
                "首帧耗时 {:.0} ms（包 {} 个 / 分类 {} 个）",
                self.t0.elapsed().as_secs_f64() * 1000.0,
                self.catalog.packages.len(),
                self.catalog.categories.len()
            ));
        }

        // 拖放导入：本帧有落下的文件就先入库，再按新清单绘制
        let dropped = ui.ctx().input(|i| i.raw.dropped_files.clone());
        if !dropped.is_empty() {
            // 更新线程正在回写清单时不允许并发导入，避免两边各自覆盖 catalog.json
            if matches!(self.apply, ApplyState::Running { .. }) {
                self.status = "正在应用更新，暂不能导入（请等更新结束）".to_string();
            } else if let Some(ed) = self.editor.as_mut() {
                // 编辑器开着时，拖进来的 exe 先填进表单，而不是直接入库
                if let Some(path) = dropped
                    .iter()
                    .map(|f| f.path().to_path_buf())
                    .find(|p| !p.as_os_str().is_empty())
                {
                    if path.is_dir() {
                        ed.err = "新建包暂时只接受单个 exe；整个文件夹请直接拖到主界面".to_string();
                    } else {
                        ed.exe = path.display().to_string();
                        ed.err.clear();
                    }
                }
            } else {
                self.handle_drop(dropped);
                ui.ctx().request_repaint();
            }
        }

        egui::Panel::top("top_bar").show(ui, |ui| self.top_bar(ui));
        let pl = theme::pal(ui);
        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(pl.canvas)
                    .inner_margin(egui::Margin::symmetric(14, 3)),
            )
            .show(ui, |ui| self.status_bar(ui));
        self.tick_schedule_check(ui.ctx());
        // v1.55：`--show-pick` 一次性打开「下载清单」（截图 / 自测）
        if let Some(url) = self.pick_demo.take() {
            self.begin_pick(ui.ctx(), &url, "cat_other".to_string());
        }
        self.cat_editor_window(ui.ctx());
        self.editor_window(ui.ctx());
        self.poll_pick(ui.ctx());
        self.pick_window(ui.ctx());
        // v1.56：程序自更新的查询 / 下载结果（每帧收一次）
        self.poll_self_check(ui.ctx());
        self.poll_self_download(ui.ctx());
        // 侧栏：v1.50 起恒显——没有「首页 / 软件库」两页了，导航全部在侧栏里
        // 侧栏宽度随字号放大；id 带字号档位，换档后按新档默认宽度重算（旧宽度记忆作废）
        // v1.53：分类名较长时原来会被省略号截断，默认宽度 214 → 248，可拖范围同步放宽
        let s = theme::scale();
        egui::Panel::left(("side_bar2", (s * 100.0) as u32))
            .resizable(true)
            .default_size(248.0 * s)
            .size_range(208.0 * s..=340.0 * s)
            .frame(
                egui::Frame::new()
                    .fill(pl.canvas)
                    .inner_margin(egui::Margin::symmetric(10, 2)),
            )
            .show(ui, |ui| self.side_bar(ui));
        // FR-05.21 右侧详情抽屉（放在中央区之前，egui 的 panel 顺序要求）。
        // 硬件信息页没有"包"可选，这一屏把抽屉收起。
        if self.cat.as_deref() != Some(VIEW_HW) && self.detail.is_some() {
            let s = theme::scale();
            let range = 240.0 * s..=560.0 * s;
            let w = self.detail_width.clamp(240.0 * s, 560.0 * s);
            let resp = egui::Panel::right("detail_panel")
                .resizable(true)
                .default_size(w)
                .size_range(range)
                .frame(
                    egui::Frame::new()
                        .fill(pl.canvas)
                        .inner_margin(egui::Margin::symmetric(8, 2)),
                )
                .show(ui, |ui| self.detail_body(ui));
            let got = resp.response.rect.width();
            if (got - self.detail_width).abs() > 1.0 {
                self.detail_width = got;
                self.prefs
                    .extra
                    .insert("detail_width".to_string(), serde_json::json!(got));
            }
        }
        // 中央区：内容整体装进一张白色圆角卡片（参考图右侧内容区的处理，
        // 这样图标墙、首页卡片都在同一张纸上，视觉上不会散）
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(pl.canvas)
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 12,
                        top: 2,
                        bottom: 8,
                    }),
            )
            .show(ui, |ui| {
                theme::card(pl)
                    .inner_margin(egui::Margin::symmetric(16, 12))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height(ui.available_height());
                        // v1.50：没有 page 了——「硬件信息」是侧栏最上面的固定项，
                        // 落到 `cat == ~hw` 就画硬件页，其余都画软件墙。
                        if self.cat.as_deref() == Some(VIEW_HW) {
                            self.home(ui);
                        } else {
                            self.wall(ui);
                        }
                    });
            });

        if self.show_upd {
            self.update_window(ui.ctx());
        }
        // v1.45：软件库更新（逐包查上游最新版）
        self.lib_window(ui.ctx());
        if self.show_settings {
            self.settings_window(ui.ctx());
        }
        if self.cmp.is_some() {
            self.cmp_window(ui.ctx());
        }

        // v1.37：一个下载中心收拢导入 / 其他版本 / 更新三类任务
        self.dl_center(ui.ctx());

        // v1.87：二次确认弹窗 + 迁移进度窗口（都画在最上层，最后画才不被遮住）
        self.confirm_ui(ui.ctx());
        self.poll_mig_check(ui.ctx());
        self.migrate_ui(ui.ctx());

        // v1.83：全局反馈条（顶栏「刷新」这类没有落点的动作靠它说话）
        self.draw_toast(ui.ctx());

        // --shot：第 N 帧（图标与布局都已就绪）请求截图，回调里落盘并退出
        //
        // v1.36：`--show-doc` 要等一趟网络。说明拉到之后画面就静止了，egui 不再重绘、
        // `frames` 也涨不上去，单靠帧数会永远等不到截图点。所以"说明不再是加载中"
        // 也算到达截图点（留 20 帧让首帧布局先稳定）。
        let doc_ready = self.show_doc
            && self.frames >= 20
            && self
                .detail
                .as_ref()
                .is_some_and(|d| !matches!(d.l2, L2::Loading));
        if self.shot.is_some() && !self.shot_fired && (self.frames >= self.shot_frame || doc_ready)
        {
            self.shot_fired = true;
            let path = self.shot.clone().unwrap();
            let ctx = ui.ctx().clone();
            let cb = egui::ScreenshotCallback::new(move |img: std::sync::Arc<egui::ColorImage>| {
                match save_bmp(&path, &img) {
                    Ok(()) => println!("[shot] 已保存 {}", path.display()),
                    Err(e) => println!("[shot] 保存失败：{e}"),
                }
                ctx.request_repaint();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            });
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::Screenshot(cb));
        }

        // 窗口位置/大小变化后落盘（FR-05.10），30 帧检查一次避免频繁写盘
        if self.frames.is_multiple_of(30) && self.persist_prefs && self.shot.is_none() {
            let g = self.read_geom(ui.ctx());
            let changed = (g.0 - self.geom.0).abs() > 0.5
                || (g.1 - self.geom.1).abs() > 0.5
                || (g.2 - self.geom.2).abs() > 0.5
                || (g.3 - self.geom.3).abs() > 0.5;
            if g.0 >= 640.0 && g.1 >= 400.0 && changed {
                self.prefs.window = crate::settings::WindowGeom {
                    w: g.0,
                    h: g.1,
                    x: g.2,
                    y: g.3,
                };
                self.touch_prefs();
                self.geom = g;
            }
        }

        // v1.84：重绘节流。以前这里是无条件 `request_repaint_after(500ms)`，
        // 于是"什么都没干"也每秒醒两次（实测 2 帧/秒、单核 1.2%，抽屉开着 25%）。
        // 现在只在真有东西在动时才按节奏刷：
        //   · 应用更新中 120 ms（进度条动画）
        //   · 有下载/变体/导入在跑 200 ms（速度、剩余时间要动）
        //   · 其余交给各自的来源：后台线程干完活会 request_repaint（见 start_apps_total
        //     等），toast 到期、撤销条倒计时、托盘点击也都有各自的重绘来源。
        // 留一个 3 秒兜底：万一线程漏了通知，界面也不会永远停在旧状态。
        let wait = if matches!(self.apply, ApplyState::Running { .. }) {
            Duration::from_millis(120)
        } else if self.running_n() > 0 || !self.gh_queue.is_empty() || self.fill_rx.is_some() {
            Duration::from_millis(200)
        } else {
            Duration::from_secs(3)
        };
        ui.ctx().request_repaint_after(wait);
    }
}

impl App {
    /// 主题同步：切深浅色后 egui 会换成内置样式，这里把我们的配色重新下发一遍
    fn sync_theme(&mut self, ctx: &egui::Context) {
        let dark = ctx.theme() == egui::Theme::Dark;
        if self.applied_dark != Some(dark) {
            crate::theme::apply(ctx, dark);
            self.applied_dark = Some(dark);
        }
    }

    fn top_bar(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        let mut reload = false;
        let mut prefs_changed = false;
        let mut lib_check = false;

        // 第一行：旁边就是窗口标题栏，品牌那块不再画第二遍（v1.88）
        // v1.88：标题栏已经报了「U 图标 + UDiskTools · N 个包 · 版本 · 日期」，
        // 这里原本又画一遍 logo + "UDiskTools"（截图里的重复元素），改成直接报当前分类；
        // 版本号与日期也一并挪进标题栏，正文不再重复。
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            let p = theme::pal(ui);
            let (place, place_n) = self.cur_place();
            ui.label(
                egui::RichText::new(place)
                    .size(theme::fs(17.0))
                    .strong()
                    .color(p.text),
            );
            if let Some(n) = place_n {
                ui.add_space(6.0);
                count_badge(ui, p, n, true);
            }
            ui.add_space(16.0);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // v1.45：顶栏改成「软件库更新」——逐包查上游官方最新版，
                // 原「检查更新」（拉 appsource.json 比对源清单）挪进设置。
                let scanning = self.lib.as_ref().is_some_and(|l| l.done < l.total);
                let label = if scanning {
                    "检查中…"
                } else {
                    "软件库更新"
                };
                if ui
                    .add_enabled(
                        !scanning,
                        theme::primary(label, p)
                            // v1.77：与右侧图标按钮同高，整排按钮落在同一条水平线上
                            .min_size(egui::vec2(0.0, theme::hit(theme::HIT_ICON))),
                    )
                    .on_hover_text(
                        "检查每个软件在 GitHub 上的官方最新版；没有 GitHub 来源的包不检查",
                    )
                    .clicked()
                {
                    lib_check = true;
                }
                // 扫到可升级的条目时给个角标，别让用户以为"点了一下没反应"
                if let Some(l) = &self.lib
                    && l.done >= l.total
                    && !l.rows.is_empty()
                {
                    ui.label(
                        egui::RichText::new(format!("{} 个可更新", l.rows.len()))
                            .size(theme::fs(10.0))
                            .color(p.accent_dark),
                    );
                }
                ui.add_space(8.0);
                // v1.37：下载中心入口（角标 = 进行中/失败任务数，进行中时按钮浅绿底 + 细进度）
                // v1.62：顶栏角标仍把整包更新算进来（更新时也要能看到下载按钮在转）
                let (n_act, n_fin, dl_frac) = self.dl_summary(true);
                let n_bad = self.dl_bad();
                let dl_tip = if n_act > 0 {
                    format!("下载中心：{n_act} 项进行中，点开看速度、来源与落点")
                } else if n_bad > 0 {
                    format!("下载中心：{n_bad} 项失败，点开可以单条重试或全部重试")
                } else if n_fin > 0 {
                    format!("下载中心：{n_fin} 条记录已完成，点开可查看或清理")
                } else {
                    "下载中心：GitHub 导入、其他版本下载、整包更新的进度".to_string()
                };
                let dl_resp = download_button(ui, p, n_act, n_bad, dl_frac, &dl_tip);
                self.dl_btn_rect = Some(dl_resp.rect);
                ui.add_space(2.0);
                if dl_resp.clicked() {
                    self.show_dl = !self.show_dl;
                }
                let dark = ui.visuals().dark_mode;
                if glyph_button(ui, p, Glyph::Theme, "切换深浅色").clicked() {
                    let next = if dark {
                        egui::ThemePreference::Light
                    } else {
                        egui::ThemePreference::Dark
                    };
                    ui.ctx().set_theme(next);
                    self.prefs.dark = !dark;
                    prefs_changed = true;
                }
                if glyph_button(ui, p, Glyph::Settings, "打开配置").clicked() {
                    self.show_settings = true;
                }
                if glyph_button(
                    ui,
                    p,
                    Glyph::Refresh,
                    "重新扫描本地文件：清单、包体积、磁盘容量",
                )
                .clicked()
                {
                    reload = true;
                }
                // v1.49：原来这里还有个「两盘对比」图标（低频率，和刷新/设置挤一排），
                // 现在挪进 设置 → 数据 →「与另一块 U 盘对比」。
                if glyph_button_tinted(ui, p, Glyph::Plus, "新建软件包", true).clicked() {
                    self.open_new_editor();
                }
            });
        });

        // 第二行（软件墙才需要）：快速查询 | 右侧视图切换（扁平图标，v1.23）。
        // v1.50：硬件信息页没有"包"可搜，这一行整条收起，页面更干净。
        // v1.51：原来这里是个「批量」勾选开关——要先用开关切模式、再点卡片勾选，
        // 多两步且与「软件库更新」面板的逐项/全部更新重复，整条删掉；
        // 位置换成查询框，**每敲一个字符立即过滤**（不需要回车，也不需要点按钮）。
        if self.cat.as_deref() != Some(VIEW_HW) {
            ui.horizontal(|ui| {
                let p = theme::pal(ui);
                // 放大镜（纯几何，跟顶栏图标同一套画法，不依赖字体里的符号）
                let (ir, _) = ui
                    .allocate_exact_size(Vec2::splat(15.0 * theme::scale()), egui::Sense::hover());
                paint_search_icon(
                    ui.painter(),
                    ir,
                    if self.search.is_empty() {
                        p.muted
                    } else {
                        p.accent_dark
                    },
                );
                let search_resp = te_field(ui, &mut self.search, None, |b| {
                    egui::TextEdit::singleline(b)
                        .hint_text("查询：名称 / 标签 / 拼音 / 简介")
                        .desired_width(252.0)
                });
                let typed = search_resp.changed();
                // v1.56：Ctrl+F 把光标送进查询框（用响应自带 id，不另造 Id 免得对不上）
                if std::mem::take(&mut self.focus_search) {
                    search_resp.request_focus();
                }
                if typed {
                    self.sel = None;
                    self.rebuild();
                }
                if !self.search.trim().is_empty() {
                    ui.label(
                        egui::RichText::new(format!(
                            "命中 {} / {}",
                            self.visible.len(),
                            self.catalog.packages.len()
                        ))
                        .size(theme::fs(11.0))
                        .color(p.accent_dark),
                    );
                    if link_chip(
                        ui,
                        p,
                        egui::RichText::new("清空").size(theme::fs(11.0)),
                        "清空查询词，回到当前分类的全部软件",
                    )
                    .clicked()
                    {
                        self.search.clear();
                        self.sel = None;
                        self.rebuild();
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // 视图切换（FR-05.2）：v1.23 起改为扁平图标 + 悬停提示。
                    // ① 四个文字标签太占横向空间，窄窗口下会把左侧搜索框挤没；
                    // ② 图标档位（小/中/大）从主界面撤掉——它只对大图标视图有意义，
                    //    却常年占着一块位置，改到设置「界面」区里调。
                    for v in View::ALL.iter().rev() {
                        let on = self.prefs.view == *v;
                        if view_btn(ui, *v, on).clicked() && !on {
                            self.prefs.view = *v;
                            prefs_changed = true;
                        }
                    }
                });
            });

            // 提示行（FR-05.14）：选中后显示"名称 — 简介"，否则默认操作提示
            let hint = match self.sel.and_then(|s| self.visible.get(s)) {
                Some(&idx) => {
                    let p = &self.catalog.packages[idx];
                    let desc = if p.description.is_empty() {
                        "（暂无简介）"
                    } else {
                        p.description.as_str()
                    };
                    format!("{} — {}", p.name, desc)
                }
                None => "单击选中查看说明，双击启动".to_string(),
            };
            // v1.52：这行提示原来用 `.small()` + 弱灰，11 号都不到的灰字贴在查询框下面，
            // 既看不清也不像"引导"。字号提到 12.5 基准（跟着界面字号缩放），
            // 浅色主题下改用品牌绿（accent_dark，白底约 5.4:1）——它是引导语，不是禁用态；
            // 深色主题维持弱灰，绿色在深底上会跳得太亮。
            ui.horizontal(|ui| {
                let p = theme::pal(ui);
                let col = if p.dark { p.muted } else { p.accent_dark };
                ui.label(egui::RichText::new(hint).size(theme::fs(12.5)).color(col));
            });
        }

        if !self.status.is_empty() {
            // 状态文字改到底部状态条显示（参考图没有顶部提示行，保持顶部清爽）
        }
        ui.add_space(6.0);

        if prefs_changed {
            self.touch_prefs();
        }
        if lib_check {
            self.show_lib = true;
            self.start_lib_scan(ui.ctx());
        }
        if reload {
            self.refresh_from_disk(ui.ctx());
        }
    }

    /// 当前停在哪一屏（状态栏左侧那行文字）。包数对"硬件信息"没有意义，返 None。
    fn cur_place(&self) -> (String, Option<usize>) {
        match self.cat.as_deref() {
            None => ("全部软件".to_string(), Some(self.catalog.packages.len())),
            Some(VIEW_HW) => ("硬件信息".to_string(), None),
            Some(VIEW_FAV) => (
                "收藏".to_string(),
                Some(self.catalog.packages.iter().filter(|p| p.favorite).count()),
            ),
            Some(VIEW_RECENT) => (
                "最近使用".to_string(),
                Some(
                    self.catalog
                        .packages
                        .iter()
                        .filter(|p| !launched_of(p).is_empty())
                        .count(),
                ),
            ),
            Some(c) => {
                let name = self
                    .catalog
                    .categories
                    .iter()
                    .find(|x| x.id == c)
                    .map(|x| x.name.clone())
                    .unwrap_or_else(|| c.to_string());
                (name, Some(self.catalog.count_in(c)))
            }
        }
    }

    /// 底部状态条：左侧一句状态，右侧常驻"剩余空间条 / 分类数 / 数据目录"（参考图把状态放得很轻）
    fn status_bar(&mut self, ui: &mut egui::Ui) {
        self.refresh_disk();
        // v1.91：apps 总大小的扫描调度放在全局状态栏，任意页面都能刷新与显示
        self.poll_apps_total(ui.ctx());
        let p = theme::pal(ui);
        // v1.50：顶栏的「首页 / 软件库」胶囊撤掉后，当前位置改由状态栏左侧讲清楚——
        // v1.51：当前位置与包数挪到了顶栏第一行（"全部软件 ⑨"），状态栏这里
        // 不再重复，只留一句状态——底部越轻，中间留给软件墙。
        let mut open_dl = false;
        // v1.45：状态栏不再有逐条的 ×，这里恒为 false（保留分支免得动一大片借用结构）
        let drop_dl = false;
        ui.horizontal(|ui| {
            // ① 一句状态
            let text = if self.status.is_empty() {
                "就绪".to_string()
            } else {
                self.status.clone()
            };
            ui.label(
                egui::RichText::new(text)
                    .size(theme::fs(11.0))
                    .color(p.muted),
            );
            // FR-08.8：不开面板也能看到进度
            if let Some(pr) = &self.apply_prog
                && matches!(self.apply, ApplyState::Running { .. })
            {
                let sn = pr.snap();
                ui.add_space(8.0);
                ui.add(
                    egui::ProgressBar::new(if sn.total > 0 {
                        sn.done as f32 / sn.total as f32
                    } else {
                        0.0
                    })
                    .desired_width(120.0)
                    .text(format!("{}/{}", sn.done, sn.total)),
                );
                ui.label(
                    egui::RichText::new(if pr.is_paused() {
                        "已暂停".to_string()
                    } else if sn.cur.is_empty() {
                        "更新中".to_string()
                    } else {
                        format!("… {}", sn.cur)
                    })
                    .size(theme::fs(10.5))
                    .color(p.muted),
                );
            }
            // v1.59：软件库更新的「总进度」——按包平均的综合百分比，暂停时也留在原地
            if let Some((b_done, b_total, b_frac)) = self.batch_progress() {
                let paused_n = self.batch_paused_n();
                if self.batch_live() || paused_n > 0 {
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!("更新 {b_done}/{b_total} 包"))
                            .size(theme::fs(10.5))
                            .color(p.muted),
                    );
                    ui.add_space(4.0);
                    let bar = ui.add(
                        egui::ProgressBar::new(if b_frac <= 0.0 {
                            let t = ui.input(|i| i.time) as f32;
                            0.06 + 0.30 * (1.0 - ((t * 0.5).fract() * 2.0 - 1.0).abs())
                        } else {
                            b_frac
                        })
                        .desired_width(150.0)
                        .fill(p.accent_dark)
                        .text(
                            egui::RichText::new(if b_frac <= 0.0 {
                                "—".to_string()
                            } else {
                                format!("{:.0}%", b_frac * 100.0)
                            })
                            .size(theme::fs(10.0))
                            .color(egui::Color32::WHITE),
                        ),
                    );
                    if paused_n > 0 {
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(format!("暂停 {paused_n}"))
                                .size(theme::fs(10.0))
                                .color(p.muted),
                        );
                    } else if b_frac > 0.0 {
                        ui.ctx()
                            .request_repaint_after(std::time::Duration::from_millis(200));
                    }
                    if ui
                        .interact(bar.rect, bar.id.with("batch_open"), egui::Sense::click())
                        .on_hover_text("点开看下载中心：每个包自己的进度，以及这一批的总进度")
                        .clicked()
                    {
                        open_dl = true;
                    }
                }
            }
            // v1.45：并发下载后逐条进度条放不下了，状态栏只给一句汇总，
            // 点一下开下载中心看每一条的进度、速度与来源。
            let (live_n, paused_n, done_n) = self.dl_counts();
            if live_n + paused_n > 0 {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!("下载 {live_n} 项"))
                        .size(theme::fs(10.5))
                        .color(p.muted),
                );
                ui.add_space(4.0);
                let frac = self.dl_overall();
                // v1.58：还算不出百分比（总量未知）时，让填充段轻轻来回滑，文字写"—"，
                // 别停在 0% 让用户以为下载卡住了
                let unknown = frac <= 0.0;
                let shown = if unknown {
                    let t = ui.input(|i| i.time) as f32;
                    let tri = 1.0 - ((t * 0.5).fract() * 2.0 - 1.0).abs();
                    0.06 + 0.30 * tri
                } else {
                    frac
                };
                let bar = ui.add(
                    egui::ProgressBar::new(shown)
                        .desired_width(150.0)
                        .fill(p.accent_dark)
                        .text(
                            egui::RichText::new(if unknown {
                                "—".to_string()
                            } else {
                                format!("{:.0}%", frac * 100.0)
                            })
                            .size(theme::fs(10.0))
                            .color(egui::Color32::WHITE),
                        ),
                );
                if unknown {
                    ui.ctx().request_repaint();
                }
                // v1.49：这条进度条一直是"点一下开下载中心"，但外观跟普通进度条没区别，
                // 用户不会想到去点。悬停时加一圈强调色描边，配合手型光标。
                if bar.hovered() {
                    ui.painter().rect_stroke(
                        bar.rect.expand(1.0),
                        CornerRadius::same(6),
                        Stroke::new(1.0, p.accent),
                        egui::StrokeKind::Outside,
                    );
                }
                let tip = if paused_n > 0 {
                    format!("{live_n} 项进行中，{paused_n} 项已暂停；点开看下载中心")
                } else {
                    format!("{live_n} 项进行中；点开看下载中心")
                };
                if ui
                    .interact(bar.rect, bar.id.with("dl_open"), egui::Sense::click())
                    .on_hover_text(tip)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    open_dl = true;
                }
            } else if done_n > 0 {
                ui.add_space(8.0);
                // v1.49：原来是纯灰字"最近完成 N 项"，同样看不出能点；改成浅底小块。
                let r = link_chip(
                    ui,
                    p,
                    egui::RichText::new(format!("最近完成 {done_n} 项"))
                        .size(theme::fs(10.5))
                        .color(p.accent_dark),
                    "点开下载中心看这些下载/更新去了哪里",
                );
                if r.clicked() {
                    open_dl = true;
                }
            }
            // FR-01.4：只读模式常驻徽标，提示为什么写入口没反应
            if self.readonly {
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new("只读模式")
                        .size(theme::fs(10.5))
                        .color(p.warn)
                        .strong(),
                )
                .on_hover_text(
                    "数据目录不可写（写保护 / 只读挂载），可以浏览与启动，登记 / 更新 / 删除已禁用",
                );
            }
            // FR-14.7：删除后 10 秒撤销条
            if let Some(left) = self
                .undo
                .as_ref()
                .map(|u| (UNDO_SECS - u.at.elapsed().as_secs_f32()).max(0.0))
            {
                ui.add_space(8.0);
                if ui
                    .small_button(format!("撤销删除（{left:.0}s）"))
                    .on_hover_text("把刚删的包搬回原位并恢复清单条目")
                    .clicked()
                {
                    self.undo_delete();
                }
            }
            // v1.91：右侧「软件库 x GB/MB」（磁盘信息左边），异盘带盘符，点击手动重扫
            let apps_text = match self.apps_total {
                Some(b) => format!("软件库 {}", fmt_size_total(b)),
                None => "软件库 统计中…".to_string(),
            };
            let apps_suffix = match self.apps_letter {
                Some(a) => {
                    let different = self.disk.as_ref().map(|d| d.letter != a).unwrap_or(true);
                    if different {
                        format!("（{a}:）")
                    } else {
                        String::new()
                    }
                }
                None => String::new(),
            };
            let apps_scanning = self.apps_total_rx.is_some();
            let apps_clicked = ui
                .with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| -> bool {
                        ui.label(
                            egui::RichText::new(format!(
                                "{} 个分类 · {}",
                                self.catalog.categories.len(),
                                self.root.display()
                            ))
                            .size(theme::fs(10.5))
                            .color(p.muted),
                        );
                        // U 盘剩余空间条：数据目录所在盘，绿色 = 已用比例
                        if let Some(d) = self.disk.clone() {
                            ui.add_space(10.0);
                            let used = if d.total_gb > 0.0 {
                                (1.0 - d.free_gb / d.total_gb).clamp(0.0, 1.0) as f32
                            } else {
                                0.0
                            };
                            ui.label(
                                egui::RichText::new(format!(
                                    "{}: {:.0} GB 可用 / {:.0} GB",
                                    d.letter, d.free_gb, d.total_gb
                                ))
                                .size(theme::fs(10.5))
                                .color(p.muted),
                            );
                            ui.add_space(6.0);
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(58.0, 6.0), egui::Sense::hover());
                            let painter = ui.painter();
                            painter.rect_filled(rect, 3.0, p.line);
                            if used > 0.0 {
                                let mut fg = rect;
                                fg.set_width((rect.width() * used).max(3.0));
                                painter.rect_filled(fg, 3.0, p.accent);
                            }
                        }
                        // v1.91：RTL 布局里最后添加的控件在最左，即磁盘信息左侧
                        ui.add_space(10.0);
                        let apps_resp = ui.add(
                            egui::Label::new(
                                egui::RichText::new(format!("{apps_text}{apps_suffix}"))
                                    .size(theme::fs(10.5))
                                    .color(if apps_scanning {
                                        p.muted
                                    } else {
                                        p.accent_dark
                                    })
                                    .strong(),
                            )
                            .sense(egui::Sense::click()),
                        );
                        let clicked = apps_resp.clicked();
                        apps_resp
                            .on_hover_text(APPS_SIZE_TIP)
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        clicked
                    },
                )
                .inner;
            if apps_clicked {
                self.refresh_apps_total_now(ui.ctx());
            }
        });
        if open_dl {
            self.show_dl = true;
        }
        if drop_dl {
            // v1.45：只清掉"已结束"的记录，在跑的下载不能因为点了一下 × 就消失
            self.dl.retain(|j| j.done.is_none());
            self.var.retain(|j| j.done.is_none());
            self.upds.retain(|j| j.done.is_none());
            self.show_dl = false;
        }
    }

    fn side_bar(&mut self, ui: &mut egui::Ui) {
        let pal_ = theme::pal(ui);
        let total = self.catalog.packages.len();
        let mut cats = self.catalog.categories.clone();
        cats.sort_by_key(|c| c.order);
        let cur = self.cat.clone();
        let counts: Vec<usize> = cats.iter().map(|c| self.catalog.count_in(&c.id)).collect();
        // FR-08.2：可更新的包（按 Update 类，New 只提示不自动下）→ 侧栏角标
        let upd_ids: Vec<&str> = match &self.upd {
            UpdState::Done { plan, .. } => plan
                .changes
                .iter()
                .filter(|c| matches!(c.kind, updater::Kind::Update))
                .map(|c| c.id.as_str())
                .collect(),
            _ => Vec::new(),
        };
        let upd_count = |f: &dyn Fn(&Package) -> bool| -> usize {
            self.catalog
                .packages
                .iter()
                .filter(|p| f(p) && upd_ids.contains(&p.id.as_str()))
                .count()
        };
        let n_fav = self.catalog.packages.iter().filter(|p| p.favorite).count();
        let n_recent = self
            .catalog
            .packages
            .iter()
            .filter(|p| !launched_of(p).is_empty())
            .count();
        let mut pick: Option<Option<String>> = None;
        let mut cat_act: Option<CatAct> = None;

        // v1.51：硬件信息**不是分类**，也不该混在"软件分类"这张卡里（那样它看起来
        // 就像第 12 个分类，还让人怀疑上面的"11 个分类"数错了）。单独一张窄卡放最上面，
        // "本机信息"与"我的软件"一眼分得清。
        theme::card(pal_).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_space(1.0);
            if side_item(
                ui,
                pal_,
                VIEW_HW,
                "硬件信息",
                None,
                cur.as_deref() == Some(VIEW_HW),
                0,
            )
            .on_hover_text("本机处理器、主板、内存、显卡、显示器、磁盘、声卡、网卡")
            .clicked()
            {
                pick = Some(Some(VIEW_HW.to_string()));
            }
            ui.add_space(1.0);
        });
        ui.add_space(6.0);

        // 侧栏是浮在画布上的一张白卡：圆角、细描边、内部可滚动
        theme::card(pal_).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new("软件分类")
                        .size(theme::fs(13.5))
                        .strong()
                        .color(pal_.text),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    // FR-03.1：新建分类（右键分类项也能改名/排序/删除）
                    // v1.48：从 `frame(false)` 的 "+" 字换成带浅底的方形 chip——原来和右侧
                    // 计数挤在一起、几乎没有"可点"的样子，实际热区才十来个像素。
                    if plus_chip(ui, pal_, "新建分类").clicked() {
                        cat_act = Some(CatAct::New);
                    }
                    // v1.49：这里原来写的是**包数**，标题却是"软件分类"，读起来像"有 9 个分类"。
                    // 改成分类总数并带上单位，跟下面"全部软件 N"的口径分开。
                    ui.label(
                        egui::RichText::new(format!("{} 个分类", cats.len()))
                            .size(theme::fs(10.5))
                            .color(pal_.muted),
                    );
                });
            });
            ui.add_space(8.0);

            // 侧栏可滚动：高 DPI 下逻辑高度变小，分类列表不能被裁掉
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if side_item(
                        ui,
                        pal_,
                        "all",
                        "全部软件",
                        Some(total),
                        cur.is_none(),
                        upd_ids.len(),
                    )
                    .clicked()
                    {
                        pick = Some(None);
                    }
                    // FR-05.13 / FR-03.5：收藏与最近使用是"虚拟视图"，不是分类，
                    // 用 ~ 前缀的伪 id 表示（分类 id 由 slug 生成，不可能以 ~ 开头）
                    ui.add_space(2.0);
                    for (vid, label, n, badge) in [
                        (VIEW_FAV, "收藏", n_fav, upd_count(&|p| p.favorite)),
                        (
                            VIEW_RECENT,
                            "最近使用",
                            n_recent,
                            upd_count(&|p| !launched_of(p).is_empty()),
                        ),
                    ] {
                        if side_item(
                            ui,
                            pal_,
                            vid,
                            label,
                            Some(n),
                            cur.as_deref() == Some(vid),
                            badge,
                        )
                        .clicked()
                        {
                            pick = Some(Some(vid.to_string()));
                        }
                    }
                    ui.add_space(8.0);
                    group_label(ui, pal_, "分类");
                    for (c, n) in cats.iter().zip(counts.iter()) {
                        let selected = cur.as_deref() == Some(c.id.as_str());
                        let cid = c.id.clone();
                        let badge = upd_count(&|p| p.category_id == cid);
                        let resp = side_item(ui, pal_, &c.id, &c.name, Some(*n), selected, badge);
                        if resp.clicked() {
                            pick = Some(Some(c.id.clone()));
                        }
                        // FR-03.1：分类的维护入口就挂在分类项上（与卡片右键同一套习惯）
                        resp.context_menu(|ui| {
                            ui.set_min_width(120.0);
                            if ui.button("重命名…").clicked() {
                                cat_act = Some(CatAct::Rename(c.id.clone()));
                                ui.close();
                            }
                            if ui.button("上移").clicked() {
                                cat_act = Some(CatAct::Up(c.id.clone()));
                                ui.close();
                            }
                            if ui.button("下移").clicked() {
                                cat_act = Some(CatAct::Down(c.id.clone()));
                                ui.close();
                            }
                            ui.separator();
                            if ui.button("删除分类").clicked() {
                                cat_act = Some(CatAct::Delete(c.id.clone()));
                                ui.close();
                            }
                        });
                    }
                    ui.add_space(10.0);
                });
        });

        if let Some(p) = pick {
            // 切换左侧分类 / 收藏 / 最近 / 全部属于「换一个浏览范围」：先退出搜索态。
            // 否则残留关键词会与新分类做 AND 过滤，点到不含该词的分类时右侧整列空白
            // （搜索框仍留词、命中 0/N）。搜索框旁的「清空」按钮是另一条显式路径。
            self.search.clear();
            self.cat = p;
            self.rebuild();
        }
        if let Some(act) = cat_act {
            self.handle_cat_act(act);
        }
    }

    /// FR-03.1：分类动作落地。写操作统一过 `write_gate()`，只读介质上明确拒绝。
    fn handle_cat_act(&mut self, act: CatAct) {
        match act {
            CatAct::New => {
                self.cat_edit = Some(CatEdit {
                    id: None,
                    name: String::new(),
                    dir: String::new(),
                    err: String::new(),
                });
            }
            CatAct::Rename(id) => {
                let Some(c) = self.catalog.categories.iter().find(|c| c.id == id) else {
                    return;
                };
                self.cat_edit = Some(CatEdit {
                    id: Some(id),
                    name: c.name.clone(),
                    dir: String::new(),
                    err: String::new(),
                });
            }
            CatAct::Up(id) => self.shift_cat(&id, -1),
            CatAct::Down(id) => self.shift_cat(&id, 1),
            CatAct::Delete(id) => {
                if let Some(why) = self.write_gate() {
                    self.status = why;
                    return;
                }
                match self.catalog.remove_category(&id) {
                    Ok(dir) => {
                        // 目录只在"空了"的前提下删，删不掉（被占用）也不影响清单
                        if !dir.trim().is_empty() {
                            let p = crate::paths::resolve(&self.root, &format!("apps/{dir}"));
                            if p.is_dir() {
                                let _ = std::fs::remove_dir(&p);
                            }
                        }
                        self.save_categories("分类已删除");
                    }
                    Err(e) => self.status = e,
                }
            }
        }
    }

    /// 分类上移 / 下移（`delta` = -1 / +1）
    fn shift_cat(&mut self, id: &str, delta: i32) {
        if let Some(why) = self.write_gate() {
            self.status = why;
            return;
        }
        if !self.catalog.shift_category(id, delta) {
            self.status = "已经在最前/最后了".to_string();
            return;
        }
        self.save_categories("分类顺序已更新");
    }

    /// FR-09.1 / FR-09.6：把当前清单导出成与 `appsource.json` 同构的 JSON。
    ///
    /// 直接用 `Catalog` 的序列化结果：字段名、`schema_version` 都和源文件一致，
    /// 所以导出的文件既能当备份，也能丢给别人当软件源（丢过去要自己补 PAT/地址）。
    ///
    /// v1.54b：落点是**程序目录的 `appsource.json`**（与 exe 同目录）——需求方要求
    /// "让软件源离线文件始终和 udisktools.exe 保存在同一目录"，所以不再散到 `export\`。
    fn export_catalog(&mut self) {
        let path = self.root.join("appsource.json");
        let existed = path.is_file();
        let body = match serde_json::to_string_pretty(&self.catalog) {
            Ok(b) => b,
            Err(e) => {
                self.status = format!("导出失败：{e}");
                crate::log::warn(format!("清单序列化失败：{e}"));
                return;
            }
        };
        if let Err(e) = std::fs::write(&path, body) {
            self.status = format!("导出失败：{e}");
            crate::log::warn(format!("清单写入失败：{e}"));
            return;
        }
        let npkg = self.catalog.packages.len();
        let ncat = self.catalog.categories.len();
        self.status = format!(
            "已导出软件源：appsource.json{}（{ncat} 个分类 / {npkg} 个包）",
            if existed { "（已覆盖）" } else { "" }
        );
        crate::log::info(format!(
            "导出软件源 → {}（{ncat} 分类 / {npkg} 包）",
            path.display()
        ));
    }

    /// 分类结构改完统一落盘（清单是唯一事实来源，失败要能看见）
    fn save_categories(&mut self, ok_msg: &str) {
        match self.catalog.save(&self.root) {
            Ok(_) => {
                self.status = ok_msg.to_string();
                crate::log::info(ok_msg);
                self.rebuild();
            }
            Err(e) => {
                self.status = format!("保存分类失败：{e}");
                crate::log::warn(format!("保存分类失败：{e}"));
            }
        }
    }

    // ------------------------------------------------------------ 首页

    /// 硬件信息页（v1.50：侧栏最上面的固定项，取代原来的「首页」）。
    ///
    /// 排布照需求方给的截图顺序走：左列 处理器 / 内存 / 显示器 / 声卡，
    /// 右列 主板 / 显卡 / 存储 / 网卡，最后一张整行宽的是软件库自身的信息
    /// （包数、分类数、软件库总大小、数据目录）。左右交替读下来正好是
    /// 处理器 → 主板 → 内存 → 显卡 → 显示器 → 磁盘 → 声卡 → 网卡。
    /// 硬件信息页（v1.50：侧栏最上面的固定项，取代原来的「首页」）。
    ///
    /// 排布顺序照需求方的截图走：处理器、主板、内存、显卡、显示器、存储、声卡、网卡，
    /// 每行两张卡、同行等高；最后一张整行宽的是软件库自身信息
    /// （包数、分类数、apps 目录体积、数据目录）。
    fn home(&mut self, ui: &mut egui::Ui) {
        let hw = self.hw.clone();
        let pal_ = theme::pal(ui);
        // v1.91：apps 总大小统一由状态栏的 poll_apps_total 调度（缓存秒显 + 后台重算），
        // 硬件页只负责显示，不再自己起线程或按 10 秒轮询。

        // 内存规格要 SMBIOS 才知道：类型 / 频率 / 每根容量
        let mem_spec = {
            let total: u64 = hw.modules.iter().map(|m| m.size_mb).sum();
            let kind = hw
                .modules
                .iter()
                .map(|m| m.kind.as_str())
                .find(|s| !s.is_empty())
                .unwrap_or("");
            let speed = hw.modules.iter().map(|m| m.speed_mhz).max().unwrap_or(0);
            if total > 0 {
                let n = hw.modules.len() as u64;
                let mut s = if n > 1 && total.is_multiple_of(n) {
                    format!("{n} × {} GB", total / n / 1024)
                } else {
                    format!("{} GB", total / 1024)
                };
                if !kind.is_empty() {
                    s.push(' ');
                    s.push_str(kind);
                }
                if speed > 0 {
                    s.push_str(&format!(" {speed}MHz"));
                }
                s
            } else {
                String::new()
            }
        };
        // 槽位：主板常把两根都报成 "DIMM 0"，同名就折成 "DIMM 0 × 2"
        let slots = {
            let mut names: Vec<String> = Vec::new();
            for m in &hw.modules {
                if m.slot.is_empty() || names.contains(&m.slot) {
                    continue;
                }
                names.push(m.slot.clone());
            }
            if names.len() == 1 && hw.modules.len() > 1 {
                format!("{} × {}", names[0], hw.modules.len())
            } else {
                names.join(" / ")
            }
        };
        let gpus = dedupe_gpus(&hw.gpus);
        let board = match (hw.board.vendor.as_str(), hw.board.model.as_str()) {
            ("", "") => "未取到（SMBIOS 不可用）".to_string(),
            (v, "") => v.to_string(),
            ("", m) => m.to_string(),
            (v, m) => format!("{v} {m}"),
        };
        // 三档内容高度：短卡（3 行）/ 中卡（4 行）/ 存储卡（物理盘 + 两列分区）
        const H_S: f32 = 86.0;
        const H_M: f32 = 96.0;
        const H_L: f32 = 205.0;

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 6.0);
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("硬件信息")
                            .size(theme::fs(17.0))
                            .strong()
                            .color(pal_.text),
                    );
                    ui.label(
                        egui::RichText::new("· 取自注册表 / Win32 API / SMBIOS，不联网")
                            .size(theme::fs(10.8))
                            .color(pal_.muted),
                    );
                });
                ui.add_space(4.0);

                // ---- 行1：处理器 | 主板
                hw_pair(
                    ui,
                    ("处理器", H_M, &|ui: &mut egui::Ui| {
                        kv_row(ui, "型号", &hw.cpu.name);
                        kv_row(ui, "核心", &format!("{} 线程", hw.cpu.logical));
                        kv_row(ui, "架构", &hw.os.arch);
                    }),
                    ("主板", H_M, &|ui: &mut egui::Ui| {
                        kv_row(ui, "型号", &board);
                        if !hw.board.bios.is_empty() {
                            kv_row(ui, "BIOS", &hw.board.bios);
                        }
                        kv_row(ui, "系统", &hw.os.name);
                        if !hw.os.host.is_empty() || !hw.os.build.is_empty() {
                            kv_row(
                                ui,
                                "主机",
                                &format!("{} · 内部版本 {}", hw.os.host, hw.os.build),
                            );
                        }
                    }),
                );
                ui.add_space(6.0);

                // ---- 行2：内存 | 显卡
                hw_pair(
                    ui,
                    ("内存", H_M, &|ui: &mut egui::Ui| {
                        kv_row(
                            ui,
                            "容量",
                            &format!(
                                "{:.1} GB（可用 {:.1} GB）",
                                hw.mem.total_mb as f64 / 1024.0,
                                hw.mem.avail_mb as f64 / 1024.0
                            ),
                        );
                        if !mem_spec.is_empty() {
                            kv_row(ui, "规格", &mem_spec);
                        }
                        if !slots.is_empty() {
                            kv_row(ui, "槽位", &slots);
                        }
                        ui.add_space(4.0);
                        let frac = if hw.mem.total_mb > 0 {
                            (hw.mem.total_mb - hw.mem.avail_mb) as f32 / hw.mem.total_mb as f32
                        } else {
                            0.0
                        };
                        // 百分比写在条里，省掉条与文字之间那段空档
                        ui.add(
                            egui::ProgressBar::new(frac)
                                .fill(pal_.accent)
                                .corner_radius(CornerRadius::same(5))
                                .desired_width(200.0 * theme::scale())
                                .desired_height(14.0)
                                .text(
                                    egui::RichText::new(format!("占用 {}%", hw.mem.load_pct))
                                        .size(theme::fs(10.0))
                                        .color(egui::Color32::WHITE),
                                ),
                        );
                    }),
                    ("显卡", H_M, &|ui: &mut egui::Ui| {
                        if gpus.is_empty() {
                            kv_row(ui, "显卡", "未取到（虚拟 / 远程会话常见）");
                        } else {
                            for (i, g) in gpus.iter().enumerate() {
                                kv_row(ui, &format!("显卡{}", i + 1), g);
                            }
                        }
                    }),
                );
                ui.add_space(6.0);

                // ---- 行3：显示器 | 存储
                hw_pair(
                    ui,
                    ("显示器", H_L, &|ui: &mut egui::Ui| {
                        if hw.monitors.is_empty() {
                            kv_row(ui, "显示器", "未取到 EDID（远程 / 虚拟会话常见）");
                        } else {
                            for m in &hw.monitors {
                                let name = if m.model.is_empty() || m.model == m.pnp {
                                    m.pnp.clone()
                                } else {
                                    format!("{} {}", m.pnp, m.model)
                                };
                                let size = if m.inches > 0.0 {
                                    format!("（{:.1} 英寸）", m.inches)
                                } else {
                                    String::new()
                                };
                                kv_row(ui, "屏幕", &format!("{name}{size}"));
                            }
                        }
                    }),
                    ("存储", H_L, &|ui: &mut egui::Ui| {
                        if hw.phys.is_empty() {
                            kv_row(ui, "物理盘", "未取到");
                        } else {
                            for d in &hw.phys {
                                kv_row(ui, "物理盘", &format!("{}  {:.0} GB", d.name, d.gb));
                            }
                        }
                        if !hw.disks.is_empty() {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new("分区容量（空闲/总量）")
                                    .size(theme::fs(10.4))
                                    .color(pal_.muted),
                            );
                            ui.add_space(1.0);
                            // 两列摆开，6 个分区由 6 行压到 3 行
                            ui.columns(2, |cc| {
                                for (i, d) in hw.disks.iter().enumerate() {
                                    disk_row(&mut cc[i % 2], d.letter, d.free_gb, d.total_gb);
                                }
                            });
                        }
                    }),
                );
                ui.add_space(6.0);

                // ---- 行4：声卡 | 网卡
                hw_pair(
                    ui,
                    ("声卡", H_S, &|ui: &mut egui::Ui| {
                        if hw.sound.is_empty() {
                            kv_row(ui, "声卡", "未取到音频设备");
                        } else {
                            for s in &hw.sound {
                                kv_row(ui, "设备", s);
                            }
                        }
                    }),
                    ("网卡", H_S, &|ui: &mut egui::Ui| {
                        if hw.net.is_empty() {
                            kv_row(ui, "网卡", "未取到网络适配器");
                        } else {
                            for n in &hw.net {
                                kv_row(ui, "设备", n);
                            }
                        }
                    }),
                );
                ui.add_space(6.0);

                // ---- 整行宽：软件库自身的信息（含 apps 目录体积统计）
                hw_card(ui, "软件库", 0.0, |ui| {
                    ui.horizontal_top(|ui| {
                        let half = (ui.available_width() - 16.0) / 2.0;
                        ui.allocate_ui_with_layout(
                            Vec2::new(half, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(half);
                                kv_row(
                                    ui,
                                    "软件包",
                                    &format!(
                                        "{} 个 · {} 个分类",
                                        self.catalog.packages.len(),
                                        self.catalog.categories.len()
                                    ),
                                );
                                // v1.91：硬件页只显示总大小，文件数已按需求去掉
                                // （迁移弹窗与迁移进度里的文件数保留，走 paths::dir_stats）
                                // v1.91.1：标签统一为「软件库」与状态栏一致；悬停精简功能说明，点击手动重扫
                                let vol = match self.apps_total {
                                    Some(bytes) => fmt_size_total(bytes),
                                    None => "统计中…".to_string(),
                                };
                                let scanning = self.apps_total_rx.is_some();
                                let row_clicked = ui
                                    .horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
                                        let key_resp = ui.add_sized(
                                            [56.0 * theme::scale(), 17.0],
                                            egui::Label::new(
                                                egui::RichText::new("软件库")
                                                    .size(theme::fs(11.2))
                                                    .color(theme::pal(ui).muted),
                                            )
                                            .sense(egui::Sense::click()),
                                        );
                                        let val_resp = ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&vol)
                                                    .size(theme::fs(12.2))
                                                    .color(if scanning {
                                                        theme::pal(ui).muted
                                                    } else {
                                                        theme::pal(ui).accent_dark
                                                    })
                                                    .strong(),
                                            )
                                            .sense(egui::Sense::click())
                                            .wrap(),
                                        );
                                        let clicked = key_resp.clicked() || val_resp.clicked();
                                        key_resp
                                            .on_hover_text(APPS_SIZE_TIP)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                                        val_resp
                                            .on_hover_text(APPS_SIZE_TIP)
                                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                                        clicked
                                    })
                                    .inner;
                                if row_clicked {
                                    self.refresh_apps_total_now(ui.ctx());
                                }
                            },
                        );
                        ui.allocate_ui_with_layout(
                            Vec2::new(half, 0.0),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| {
                                ui.set_width(half);
                                kv_row(ui, "数据目录", &self.root.display().to_string());
                                kv_row(
                                    ui,
                                    "清单状态",
                                    match self.origin {
                                        Origin::Local => "本地清单 data/catalog.json",
                                        Origin::SourcePreview => "源预览（尚未落地到本地）",
                                        Origin::Bench(_) => "基线压测",
                                        Origin::Empty => "空清单",
                                    },
                                );
                            },
                        );
                    });
                });

                ui.add_space(16.0);
            });
    }

    /// v1.91：apps 总大小统计的统一调度，状态栏每帧调用（硬件页共用同一结果）。
    ///
    /// * apps 根变化（迁移 / 设置改目录）：重新识别盘型、读新路径缓存、按盘型重新排程；
    /// * 固定盘：启动延迟 5 秒首统，增删改 / 迁移后由 `request_apps_total_refresh` 防抖重扫；
    /// * U 盘：启动延迟 30 秒只自动统计一次，之后不做事件 / 定时自动重扫（可点状态栏手动）。
    fn poll_apps_total(&mut self, ctx: &egui::Context) {
        let apps_root = crate::paths::apps_root(&self.root);
        if self.apps_root_seen.as_deref() != Some(apps_root.as_path()) {
            let removable = sysinfo::is_removable_path(&apps_root);
            let letter = sysinfo::disk_of(&apps_root).map(|d| d.letter);
            let cached = load_apps_size_cache(&self.root, &apps_root);
            crate::log::info(format!(
                "apps 根变化：{}（{}），重新安排总大小统计",
                apps_root.display(),
                if removable {
                    "可移动盘，延迟 30 秒"
                } else {
                    "固定盘，延迟 5 秒"
                }
            ));
            self.apps_root_seen = Some(apps_root.clone());
            self.apps_removable = Some(removable);
            self.apps_letter = letter;
            self.apps_total = cached;
            self.apps_total_rx = None;
            self.apps_total_dirty = false;
            self.apps_total_next =
                Some(Instant::now() + Duration::from_secs(if removable { 30 } else { 5 }));
        }

        if let Some(rx) = &self.apps_total_rx {
            match rx.try_recv() {
                Ok(bytes) => {
                    self.apps_total_rx = None;
                    self.apps_total = Some(bytes);
                    self.apps_total_at = Some(Instant::now());
                    crate::log::info(format!(
                        "软件库总大小统计完成：{}（{} 字节）",
                        fmt_size_total(bytes),
                        bytes
                    ));
                    if !self.readonly && self.shot.is_none() && self.persist_prefs {
                        save_apps_size_cache(&self.root, &apps_root, bytes);
                    }
                    if self.apps_total_dirty {
                        self.apps_total_dirty = false;
                        // 扫描期间又有变更：固定盘防抖补扫一次；U 盘按策略不自动补
                        if self.apps_removable != Some(true) {
                            self.apps_total_next = Some(Instant::now() + Duration::from_secs(3));
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => self.apps_total_rx = None,
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        if self.apps_total_rx.is_none()
            && let Some(at) = self.apps_total_next
            && Instant::now() >= at
        {
            // 只读 / 截图 / 压测模式不做自动后台扫描（手动点击仍可算，只是不写缓存）
            if self.readonly || self.shot.is_some() || !self.persist_prefs {
                self.apps_total_next = None;
            } else {
                self.start_apps_total(ctx);
            }
        }
    }

    /// 后台遍历 apps 根算总字节（复用 v1.83 硬化遍历：跳重解析点、深度上限 24）
    fn start_apps_total(&mut self, ctx: &egui::Context) {
        if self.apps_total_rx.is_some() {
            return;
        }
        let dir = crate::paths::apps_root(&self.root);
        let (tx, rx) = std::sync::mpsc::channel();
        self.apps_total_rx = Some(rx);
        self.apps_total_next = None;
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            let bytes = dir_bytes(&dir);
            let _ = tx.send(bytes);
            // v1.84：算完主动叫醒界面，不靠定时轮询
            ctx2.request_repaint();
        });
    }

    /// 点状态栏数字：立即重扫（U 盘也允许，属于手动操作，不受 30 秒一次限制）
    fn refresh_apps_total_now(&mut self, ctx: &egui::Context) {
        if self.apps_total_rx.is_some() {
            self.status = "正在统计软件库总大小…".to_string();
            return;
        }
        self.apps_total_dirty = false;
        self.apps_total_next = None;
        self.start_apps_total(ctx);
    }

    /// 固定盘上发生增 / 删 / 更新 / 迁移等实质变化后调用：3 秒防抖合并连续操作。
    /// U 盘按需求不做事件自动重算（仅启动 30 秒一次 + 手动刷新）。
    fn request_apps_total_refresh(&mut self) {
        if self.apps_removable == Some(true) {
            return;
        }
        if self.readonly || self.shot.is_some() || !self.persist_prefs {
            return;
        }
        self.apps_total_dirty = true;
        if self.apps_total_rx.is_none() {
            let due = Instant::now() + Duration::from_secs(3);
            if self.apps_total_next.is_none_or(|t| t > due) {
                self.apps_total_next = Some(due);
            }
        }
    }

    /// v1.88：起一批「简介 ← GitHub 仓库 About」的后台同步。
    ///
    /// `only = Some(id)` 只刷这一个包（详情页「同步」按钮 / 打开详情时补一次）；
    /// `None` 刷全部有 GitHub 仓库的包（软件库更新检查收尾时）。
    /// 已有一批在跑就不叠（`desc_sync` 非空直接返回），免得两批一起回写清单。
    fn start_desc_sync(&mut self, ctx: &egui::Context, only: Option<&str>) {
        if self.desc_sync.is_some() {
            return;
        }
        let mut targets: Vec<(String, String)> = Vec::new();
        for pk in &self.catalog.packages {
            if only.is_some_and(|id| pk.id != id) {
                continue;
            }
            // 仓库口径与「软件库更新」一致：这个包第一条资产规则的 repo
            let Some(repo) = pkg_asset_rules(pk).first().map(|r| r.0.clone()) else {
                continue;
            };
            targets.push((pk.id.clone(), repo));
        }
        if targets.is_empty() {
            if let Some(id) = only {
                self.status = "这个包没有 GitHub 来源，简介没法从上游取".to_string();
                crate::log::info(format!("简介同步跳过（无 GitHub 来源）：{id}"));
            }
            return;
        }
        let total = targets.len();
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx2 = ctx.clone();
        std::thread::spawn(move || {
            for (id, repo) in targets {
                let d = crate::source::repo_description(&root, &repo);
                // 界面已经退出（接收端没了）就别再往下查，省得白烧 API 配额
                if tx.send((id, d)).is_err() {
                    return;
                }
                ctx2.request_repaint();
            }
        });
        self.desc_sync = Some(DescSync {
            rx,
            total,
            done: 0,
            changed: 0,
        });
        crate::log::info(format!(
            "简介同步开始：{total} 个包{}",
            only.map(|id| format!("（单包 {id}）")).unwrap_or_default()
        ));
    }

    /// v1.88：收简介同步的结果——写回清单、有变化就落盘
    fn poll_desc_sync(&mut self) {
        let Some(job) = self.desc_sync.as_mut() else {
            return;
        };
        let mut changed = 0usize;
        let mut closed = false;
        loop {
            match job.rx.try_recv() {
                Ok((id, d)) => {
                    job.done += 1;
                    // 取不到（限流 / 没填 description / 网络）就保持本地原样
                    let Some(d) = d else { continue };
                    let Some(pk) = self.catalog.packages.iter_mut().find(|p| p.id == id) else {
                        continue;
                    };
                    if pk.description.trim() == d {
                        continue;
                    }
                    pk.description = d;
                    changed += 1;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => break,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    closed = true;
                    break;
                }
            }
        }
        job.changed += changed;
        job.done = job.done.min(job.total);
        let done = closed || job.done >= job.total;
        if changed > 0
            && let Err(e) = self.catalog.save(&self.root)
        {
            crate::log::warn(format!("简介同步写清单失败：{e}"));
        }
        if done {
            let (n, total) = (job.changed, job.total);
            self.desc_sync = None;
            if n > 0 {
                self.status = format!("简介已从 GitHub 同步：{n}/{total} 个包跟着上游更新");
                crate::log::info(format!("简介同步完成：{n}/{total} 个包有变化"));
            } else {
                crate::log::info(format!("简介同步完成：{total} 个包都没有变化"));
            }
        }
    }

    // ------------------------------------------------------------ 软件库

    /// v1.52 迁移横幅：清单里有包、文件却不在本地时显示，右侧一个「全部下载」。
    /// 返回 true 表示用户点了下载。只按当前分类的可见包判断，避免在"收藏"视图里瞎提示。
    fn missing_banner(&mut self, ui: &mut egui::Ui) -> bool {
        let n = self
            .visible
            .iter()
            .filter(|&&idx| {
                let p = &self.catalog.packages[idx];
                if p.is_reference() {
                    return false;
                }
                match p.programs.first() {
                    Some(prog) => !self.root.join(&p.dir).join(&prog.exe).exists(),
                    None => true,
                }
            })
            .count();
        if n == 0 {
            return false;
        }
        let p = theme::pal(ui);
        let s = theme::scale();
        let mut go = false;
        egui::Frame::new()
            .fill(p.accent_weak)
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(12, 7))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("{n} 个软件包还没有文件"))
                            .size(theme::fs(11.8))
                            .strong()
                            .color(p.accent_dark),
                    );
                    ui.label(
                        egui::RichText::new(
                            "清单已经就位，点右边可一次下回来（只下有 GitHub 上游的）",
                        )
                        .size(theme::fs(10.8))
                        .color(p.muted),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let btn = egui::Button::new(
                            egui::RichText::new("全部下载")
                                .size(theme::fs(11.5))
                                .color(egui::Color32::WHITE),
                        )
                        .fill(p.accent)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(88.0 * s, 26.0));
                        if ui.add(btn).clicked() {
                            go = true;
                        }
                    });
                });
            });
        ui.add_space(6.0);
        go
    }

    fn wall(&mut self, ui: &mut egui::Ui) {
        // v1.52 迁移：清单到位但文件还没下回来时，先给一条能一眼看到、一键能动的横幅。
        // 放在墙的最上面而不是状态栏——状态栏的字很小，且换电脑的人第一眼看的是内容区。
        if self.missing_banner(ui) {
            self.fetch_missing(ui.ctx());
        }
        // 先按当前视图与 DPI 补齐可见卡的图标纹理（懒加载 + 失败缓存），再纯只读地画
        let ctx = ui.ctx().clone();
        let ppp = ctx.pixels_per_point().clamp(1.0, 3.0);
        let disp = match self.prefs.view {
            View::Large => self.prefs.icon_size as f32,
            View::Small => ICON_SMALL_VIEW,
            View::Detail => ICON_ROW_DETAIL,
        };
        let px = extract_px(disp, ppp);
        let visible = self.visible.clone();
        for &idx in &visible {
            self.ensure_icon(&ctx, idx, px);
        }

        let sel = self.sel;
        let updated = self.just_updated.clone();
        let action = draw_wall(
            ui,
            &self.catalog,
            &self.icons,
            &visible,
            self.prefs.view,
            self.prefs.sort,
            self.prefs.sort_desc,
            disp,
            px,
            sel,
            &updated,
            self.prefs.expand_programs,
            if !self.search.trim().is_empty() {
                EmptyHint::Search
            } else {
                match self.cat.as_deref() {
                    Some(VIEW_FAV) => EmptyHint::Fav,
                    Some(VIEW_RECENT) => EmptyHint::Recent,
                    Some(_) => EmptyHint::Cat,
                    None => EmptyHint::All,
                }
            },
        );

        match action {
            Some(WallAction::Select(pos)) => {
                self.sel = Some(pos);
                // v1.72：单击是明确动作，一律打开详情。
                // 以前这里受 `detail_closed` 拦着——手动关过一次之后，再单击列表里
                // 任何软件都打不开，只能去双击或换一项，纯属挖坑。
                if let Some(&idx) = self.visible.get(pos) {
                    self.open_detail(idx);
                }
            }
            Some(WallAction::Launch(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.launch(idx);
                }
            }
            Some(WallAction::LaunchProg(pos, prog)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.launch_program(idx, prog);
                }
            }
            Some(WallAction::OpenDir(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.open_pkg_dir(idx);
                }
            }
            Some(WallAction::Stamp(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.stamp_pkg(idx);
                }
            }
            Some(WallAction::Detail(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.open_detail(idx);
                }
            }
            Some(WallAction::Edit(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.open_editor(idx);
                }
            }
            Some(WallAction::AskDelete(pos, meta_only)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.ask_delete(idx, meta_only);
                }
            }
            Some(WallAction::ClearSearch) => {
                self.search.clear();
                self.rebuild();
            }
            Some(WallAction::GotoAll) => {
                // 空状态「查看全部」与侧栏导航同口径：退出搜索态，否则仍被旧关键词过滤。
                self.search.clear();
                self.cat = None;
                self.sel = None;
                self.rebuild();
            }
            Some(WallAction::NewPkg) => {
                if let Some(why) = self.write_gate() {
                    self.status = why;
                } else {
                    self.open_new_editor();
                }
            }
            Some(WallAction::PullList) => self.pull_list(ui.ctx()),
            Some(WallAction::ImportList) => {
                let dir = self.root.to_string_lossy().to_string();
                if let Some(p) = crate::picker::pick_json(Some(&dir)) {
                    self.import_list_file(&p);
                }
            }
            Some(WallAction::ToggleFav(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.toggle_fav(idx);
                }
            }
            Some(WallAction::CheckUpdate(pos)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.check_one_update(ui.ctx(), idx);
                }
            }
            Some(WallAction::MoveTo(pos, cat)) => {
                if let Some(&idx) = self.visible.get(pos) {
                    self.move_package_to(idx, cat);
                }
            }
            Some(WallAction::SetPolicy(pos, key)) => {
                if matches!(self.apply, ApplyState::Running { .. }) {
                    self.status = "正在应用更新，暂不能改条目策略".to_string();
                } else if let Some(&idx) = self.visible.get(pos) {
                    let name = self.catalog.packages[idx].name.clone();
                    let pkg = &mut self.catalog.packages[idx];
                    if key == "inherit" {
                        pkg.extra.remove("update_policy");
                    } else {
                        pkg.extra
                            .insert("update_policy".to_string(), serde_json::json!(key));
                    }
                    match self.catalog.save(&self.root) {
                        Ok(_) => {
                            self.status = format!("「{name}」更新策略：{}", policy_label(key));
                        }
                        Err(e) => self.status = format!("策略已改但保存失败：{e}"),
                    }
                }
            }
            Some(WallAction::Sort(s)) => {
                if self.prefs.sort == s {
                    self.prefs.sort_desc = !self.prefs.sort_desc;
                } else {
                    self.prefs.sort = s;
                    self.prefs.sort_desc = false;
                }
                self.rebuild();
                self.touch_prefs();
            }
            None => {}
        }
    }

    // ------------------------------------------------- FR-14.1 / 14.3 新建与编辑

    fn open_new_editor(&mut self) {
        let cat = self
            .cat
            .clone()
            .or_else(|| {
                let mut c = self.catalog.categories.clone();
                c.sort_by_key(|x| x.order);
                c.first().map(|c| c.id.clone())
            })
            .unwrap_or_default();
        self.editor = Some(Editor {
            id: None,
            name: String::new(),
            desc: String::new(),
            ver: String::new(),
            tags: String::new(),
            cat,
            exe: String::new(),
            programs: Vec::new(),
            ref_mode: false,
            keep_old: self.prefs.keep_old,
            stop_update: false,
            ref_path: String::new(),
            gh_url: String::new(),
            pos: None,
            err: String::new(),
        });
    }

    fn open_editor(&mut self, idx: usize) {
        // v1.47：包自己有设置就用包的，没有才跟随全局（借用冲突：先取出来）
        let global_keep = self.prefs.keep_old;
        let pkg = &self.catalog.packages[idx];
        let keep_old = pkg
            .extra
            .get("keep_old")
            .and_then(|v| v.as_bool())
            .unwrap_or(global_keep);
        // v1.94.0：停止升级是包级显式开关，缺省 false，不跟随全局设置
        let stop_update = pkg.stop_update();
        let ref_path = pkg
            .ref_path()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.editor = Some(Editor {
            id: Some(pkg.id.clone()),
            name: pkg.name.clone(),
            desc: pkg.description.clone(),
            ver: pkg.version.clone(),
            tags: pkg.tags.join(", "),
            cat: pkg.category_id.clone(),
            exe: String::new(),
            programs: pkg.programs.iter().map(ProgDraft::from_program).collect(),
            ref_mode: pkg.is_reference(),
            keep_old,
            stop_update,
            ref_path,
            gh_url: String::new(),
            pos: None,
            err: String::new(),
        });
    }

    /// 把编辑器里的程序草稿落成真正的 `Program`（绝对路径的 exe 会复制进包目录）
    fn materialize_drafts(
        &mut self,
        idx: usize,
        drafts: &[ProgDraft],
    ) -> Result<Vec<Program>, String> {
        let base = self.pkg_dir(idx);
        let pkg_id = self.catalog.packages[idx].id.clone();
        // FR-08.20：包级上游（bundle 程序必须挂在它下面）
        let pkg_upstream = self.catalog.packages[idx]
            .extra
            .get("package_source")
            .map(|s| {
                s.get("type").and_then(|v| v.as_str()) == Some("github")
                    && s.get("repo")
                        .and_then(|v| v.as_str())
                        .is_some_and(|r| !r.trim().is_empty())
            })
            .unwrap_or(false);
        let old_progs = self.catalog.packages[idx].programs.clone();
        let mut out: Vec<Program> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (i, d) in drafts.iter().enumerate() {
            let mut exe = d.exe.trim().to_string();
            if exe.is_empty() {
                return Err(format!("第 {} 个程序没填 exe", i + 1));
            }
            let src_path = std::path::Path::new(&exe);
            if src_path.is_absolute() {
                if !src_path.is_file() {
                    return Err(format!("文件不存在：{exe}"));
                }
                let file = src_path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_else(|| "app.exe".to_string());
                let dst = base.join(&file);
                if !dst.exists() {
                    std::fs::create_dir_all(&base).map_err(|e| format!("创建目录失败：{e}"))?;
                    std::fs::copy(src_path, &dst).map_err(|e| format!("复制 {file} 失败：{e}"))?;
                }
                exe = file;
            }
            if !seen.insert(norm_exe(&exe)) {
                return Err(format!("exe 重复登记：{exe}"));
            }
            let name = if d.name.trim().is_empty() {
                std::path::Path::new(&exe)
                    .file_stem()
                    .map(|x| x.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("程序{}", i + 1))
            } else {
                d.name.trim().to_string()
            };
            let id = if d.id.trim().is_empty() {
                format!("{pkg_id}-p{}", i + 1)
            } else {
                d.id.trim().to_string()
            };
            // 保留旧条目上的额外字段（asset_include / last_launched_at 等）
            let mut extra = old_progs
                .iter()
                .find(|p| p.id == id)
                .map(|p| p.extra.clone())
                .unwrap_or_default();
            let mut src = extra
                .get("source")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            src.insert("type".into(), serde_json::json!(d.src_type));
            match d.src_type.as_str() {
                "github" => {
                    let repo = d.src_repo.trim();
                    if repo.is_empty() {
                        return Err(format!("「{name}」标了 GitHub 上游，必须填 owner/name"));
                    }
                    src.insert("repo".into(), serde_json::json!(repo));
                }
                "direct" => {
                    let url = d.src_url.trim();
                    if url.is_empty() {
                        return Err(format!(
                            "「{name}」标了第三方直链，必须填下载地址（https://…）"
                        ));
                    }
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(format!(
                            "「{name}」的直链地址必须以 http:// 或 https:// 开头"
                        ));
                    }
                    src.insert("url".into(), serde_json::json!(url));
                }
                "bundle" => {
                    if !pkg_upstream {
                        return Err(format!(
                            "「{name}」标了随包更新（bundle），但这个包没有 GitHub 上游 package_source；改成「手填来源」写清出处，或先给包配上上游"
                        ));
                    }
                }
                "manual" | "none" => {
                    let note = d.src_note.trim();
                    if note.is_empty() {
                        return Err(format!(
                            "「{name}」没有上游来源，写一句来源说明（哪来的、还能不能找到）"
                        ));
                    }
                    src.insert("reason".into(), serde_json::json!(note));
                }
                _ => {}
            }
            let keep = |extra: &mut Extra, k: &str, v: &str| {
                if v.trim().is_empty() {
                    extra.remove(k);
                } else {
                    extra.insert(k.into(), serde_json::json!(v.trim()));
                }
            };
            keep(&mut extra, "args", &d.args);
            keep(&mut extra, "workdir", &d.workdir);
            extra.insert("source".into(), serde_json::Value::Object(src));
            out.push(Program {
                id,
                name,
                exe,
                default: false,
                run_as_admin: d.admin,
                extra,
            });
        }
        // 默认程序只能有一个：按草稿里打勾的那条，没勾就是第一条
        if !out.is_empty() {
            let want = drafts.iter().position(|d| d.default).unwrap_or(0);
            if want < out.len() {
                out[want].default = true;
            }
        }
        Ok(out)
    }

    /// 把表单写回清单。编辑改分类时整包目录一起 rename；任何一步失败都保持原样。
    fn save_editor(&mut self) {
        let Some(ed) = self.editor.take() else { return };
        let mut ed = ed;
        let name = ed.name.trim().to_string();
        if name.is_empty() {
            ed.err = "名称不能为空".to_string();
            self.editor = Some(ed);
            return;
        }
        if let Some(why) = self.write_gate() {
            ed.err = why.clone();
            crate::log::warn(format!("保存被拒绝：{why}"));
            self.editor = Some(ed);
            return;
        }
        let desc = ed.desc.trim().to_string();
        let ver = ed.ver.trim().to_string();
        let tags: Vec<String> = ed
            .tags
            .split([',', '，'])
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        let mut drafts = ed.programs.clone();

        // FR-04.6 引用模式：程序 exe 一律存成"相对引用目录"的形式，绝不把文件复制进 U 盘。
        // 绝对路径先折算成相对路径；不在引用目录下的直接拒，免得清单写着引用、实际指向别处。
        let ref_path = ed.ref_path.trim().to_string();
        if ed.ref_mode {
            if ref_path.is_empty() {
                ed.err = "引用模式要填被引用的目录".to_string();
                self.editor = Some(ed);
                return;
            }
            let base_pb = PathBuf::from(&ref_path);
            for d in drafts.iter_mut() {
                let p = PathBuf::from(d.exe.trim());
                if p.is_absolute() {
                    match p.strip_prefix(&base_pb) {
                        Ok(rel) => d.exe = rel.to_string_lossy().to_string(),
                        Err(_) => {
                            ed.err = format!("「{}」不在引用目录 {} 下", d.name, ref_path);
                            self.editor = Some(ed);
                            return;
                        }
                    }
                }
            }
        }

        match ed.id.as_deref() {
            // ---------------- 编辑
            Some(id) => {
                let Some(idx) = self.catalog.packages.iter().position(|p| p.id == id) else {
                    ed.err = "这条包已经不在清单里了".to_string();
                    self.editor = Some(ed);
                    return;
                };
                let old = self.catalog.packages[idx].clone();
                let mut new_dir = old.dir.clone();
                // 引用模式不搬目录：div 里指的是外部真实目录，rename 会把它整锅搬走
                if !ed.ref_mode && old.category_id != ed.cat {
                    let Some(cat) = self
                        .catalog
                        .categories
                        .iter()
                        .find(|c| c.id == ed.cat)
                        .cloned()
                    else {
                        ed.err = "分类不存在".to_string();
                        self.editor = Some(ed);
                        return;
                    };
                    let cat_dir = if cat.dir.is_empty() {
                        cat.id.clone()
                    } else {
                        cat.dir.clone()
                    };
                    let rel = format!("apps/{cat_dir}/{}", old.id);
                    let from = if old.dir.is_empty() {
                        crate::paths::resolve(&self.root, &format!("apps/{}", old.id))
                    } else {
                        crate::paths::resolve(&self.root, &old.dir)
                    };
                    let to = crate::paths::resolve(&self.root, &rel);
                    if from.exists() && from != to {
                        if to.exists() {
                            ed.err = format!("目标目录已存在：{}", to.display());
                            self.editor = Some(ed);
                            return;
                        }
                        if let Some(parent) = to.parent()
                            && let Err(e) = std::fs::create_dir_all(parent)
                        {
                            ed.err = format!("创建分类目录失败：{e}");
                            self.editor = Some(ed);
                            return;
                        }
                        if let Err(e) = std::fs::rename(&from, &to) {
                            ed.err = format!("移动目录失败（文件被占用？）：{e}");
                            self.editor = Some(ed);
                            return;
                        }
                    }
                    new_dir = rel;
                }

                let progs = match self.materialize_drafts(idx, &drafts) {
                    Ok(v) => v,
                    Err(e) => {
                        ed.err = e;
                        self.editor = Some(ed);
                        return;
                    }
                };
                {
                    let pkg = &mut self.catalog.packages[idx];
                    pkg.name = name.clone();
                    pkg.description = desc;
                    pkg.version = ver;
                    pkg.tags = tags;
                    pkg.category_id = ed.cat.clone();
                    pkg.dir = new_dir;
                    pkg.programs = progs;
                    // FR-04.6：引用标记与外部目录；取消引用时清干净，别留半截状态
                    if ed.ref_mode {
                        pkg.extra
                            .insert("mode".into(), serde_json::json!("reference"));
                        pkg.extra
                            .insert("ref_path".into(), serde_json::json!(ref_path));
                        pkg.dir = String::new();
                    } else {
                        pkg.extra.remove("mode");
                        pkg.extra.remove("ref_path");
                    }
                    // v1.47：每包的"保留旧版本"单独记，优先于全局设置
                    pkg.extra
                        .insert("keep_old".into(), serde_json::json!(ed.keep_old));
                    // v1.94.0：停止升级始终写当前布尔值（取消勾选也要写回 false）
                    pkg.extra
                        .insert("stop_update".into(), serde_json::json!(ed.stop_update));
                }
                if let Err(e) = self.catalog.save(&self.root) {
                    // 目录已搬走，把清单读回来保持一致（内存状态以磁盘为准）
                    self.status = format!("保存失败：{e}");
                    self.reload();
                    return;
                }
                self.icons.clear();
                self.rebuild();
                self.status = format!("已保存「{name}」");
            }
            // ---------------- 新建
            None => {
                let Some(cat) = self
                    .catalog
                    .categories
                    .iter()
                    .find(|c| c.id == ed.cat)
                    .cloned()
                else {
                    ed.err = "请选择一个分类".to_string();
                    self.editor = Some(ed);
                    return;
                };
                // FR-04.6：引用包不建 apps 目录、不复制文件，只登记外部目录
                if ed.ref_mode {
                    let idx = match self.import_reference(&cat, &name, &ref_path) {
                        Ok(i) => i,
                        Err(e) => {
                            ed.err = e;
                            self.editor = Some(ed);
                            return;
                        }
                    };
                    match self.materialize_drafts(idx, &drafts) {
                        Ok(v) => self.catalog.packages[idx].programs = v,
                        Err(e) => {
                            // 清单条目已写入，删掉它回滚，避免留下空壳
                            self.delete_package(idx, false);
                            ed.err = e;
                            self.editor = Some(ed);
                            return;
                        }
                    }
                    let pkg = &mut self.catalog.packages[idx];
                    pkg.description = desc;
                    pkg.version = ver;
                    pkg.tags = tags;
                    pkg.extra
                        .insert("keep_old".into(), serde_json::json!(ed.keep_old));
                    // v1.94.0：停止升级随包保存（取消勾选写回 false）
                    pkg.extra
                        .insert("stop_update".into(), serde_json::json!(ed.stop_update));
                    let _ = self.catalog.save(&self.root);
                    self.icons.clear();
                    self.rebuild();
                    self.status = format!("已新建引用包「{name}」→ {ref_path}");
                    return;
                }
                let mut exes: Vec<PathBuf> = Vec::new();
                if !ed.exe.trim().is_empty() {
                    let path = PathBuf::from(ed.exe.trim());
                    if !path.is_file() {
                        ed.err = format!("文件不存在：{}", path.display());
                        self.editor = Some(ed);
                        return;
                    }
                    if !is_launchable(&path) {
                        ed.err = "只接受 .exe / .msi 文件".to_string();
                        self.editor = Some(ed);
                        return;
                    }
                    exes.push(path);
                }
                match self.import_package(&cat, &name, &exes) {
                    Ok((idx, _)) => {
                        match self.materialize_drafts(idx, &drafts) {
                            Ok(v) if !v.is_empty() => {
                                self.catalog.packages[idx].programs = v;
                            }
                            Ok(_) => {}
                            Err(e) => {
                                // 目录已建好，回滚掉这个新包，避免留半成品
                                self.delete_package(idx, false);
                                ed.err = e;
                                self.editor = Some(ed);
                                return;
                            }
                        }
                        let pkg = &mut self.catalog.packages[idx];
                        pkg.description = desc;
                        pkg.version = ver;
                        pkg.tags = tags;
                        pkg.extra
                            .insert("keep_old".into(), serde_json::json!(ed.keep_old));
                        // v1.94.0：停止升级随包保存（取消勾选写回 false）
                        pkg.extra
                            .insert("stop_update".into(), serde_json::json!(ed.stop_update));
                        let _ = self.catalog.save(&self.root);
                        self.icons.clear();
                        self.rebuild();
                        self.status = format!("已新建「{name}」");
                    }
                    Err(e) => {
                        ed.err = e;
                        self.editor = Some(ed);
                    }
                }
            }
        }
    }

    /// FR-03.1：新建 / 重命名分类的小表单（与包编辑器同一套外观）
    fn cat_editor_window(&mut self, ctx: &egui::Context) {
        if self.cat_edit.is_none() {
            return;
        }
        let s = theme::scale();
        let w = 380.0;
        let screen = ctx.content_rect();
        let start = egui::pos2(
            (screen.center().x - w * 0.5).max(screen.min.x + 10.0),
            screen.min.y + 110.0,
        );
        let row_h = 26.0 * s;
        let mut ok = false;
        let mut cancel = false;

        egui::Area::new(egui::Id::unique("cat_edit_area"))
            .fixed_pos(start)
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
                        color: Color32::from_black_alpha(if p.dark { 90 } else { 26 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(w - 28.0);
                        let Some(ce) = self.cat_edit.as_mut() else {
                            return;
                        };
                        let title = if ce.id.is_some() {
                            "重命名分类"
                        } else {
                            "新建分类"
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(title)
                                    .size(theme::fs(14.5))
                                    .strong()
                                    .color(p.text),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(10.0);
                                    if close_x(ui, p, "关闭").clicked() {
                                        cancel = true;
                                    }
                                },
                            );
                        });
                        ui.separator();
                        ui.add_space(2.0);

                        ui.label(
                            egui::RichText::new("分类名称")
                                .size(theme::fs(12.0))
                                .color(p.muted),
                        );
                        let r = te_full(ui, &mut ce.name, row_h, 0.0, |b| {
                            egui::TextEdit::singleline(b).hint_text("例如：系统工具")
                        });
                        if !ce.err.is_empty() && !ok && r.has_focus() {
                            ce.err.clear();
                        }
                        ui.add_space(4.0);

                        if ce.id.is_none() {
                            ui.label(
                                egui::RichText::new("目录名（建好后不再改变）")
                                    .size(theme::fs(12.0))
                                    .color(p.muted),
                            );
                            te_full(ui, &mut ce.dir, row_h, 0.0, |b| {
                                egui::TextEdit::singleline(b)
                                    .hint_text("留空则按名称自动生成，如 12-wangluo")
                            });
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(
                                    "改名的分类只会动显示名称，目录不动，已有软件无需搬移。",
                                )
                                .size(theme::fs(10.5))
                                .color(p.muted),
                            );
                            ui.add_space(4.0);
                        }

                        if !ce.err.is_empty() {
                            ui.label(
                                egui::RichText::new(ce.err.clone())
                                    .size(theme::fs(11.5))
                                    .color(p.warn),
                            );
                            ui.add_space(4.0);
                        }

                        ui.separator();
                        ui.horizontal(|ui| {
                            let entered = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            if act_button_sized(
                                ui,
                                p,
                                "确定",
                                ActKind::Primary,
                                "保存分类",
                                64.0 * s.max(1.0),
                                row_h,
                            )
                            .clicked()
                                || entered
                            {
                                ok = true;
                            }
                            if act_button_sized(
                                ui,
                                p,
                                "取消",
                                ActKind::Tonal,
                                "",
                                64.0 * s.max(1.0),
                                row_h,
                            )
                            .clicked()
                            {
                                cancel = true;
                            }
                        });
                    });
            });

        if cancel {
            self.cat_edit = None;
            return;
        }
        if ok {
            self.commit_cat_edit();
        }
    }

    /// 落盘分类改动；失败把错误留在弹窗里继续改
    fn commit_cat_edit(&mut self) {
        let Some(ce) = self.cat_edit.take() else {
            return;
        };
        let name = ce.name.trim().to_string();
        let fail = |me: &mut Self, ce: CatEdit, msg: String| {
            me.cat_edit = Some(CatEdit {
                id: ce.id,
                name: ce.name,
                dir: ce.dir,
                err: msg,
            });
        };
        if name.is_empty() {
            let msg = "分类名称不能为空".to_string();
            fail(self, ce, msg);
            return;
        }
        if let Some(why) = self.write_gate() {
            fail(self, ce, why);
            return;
        }
        match ce.id.clone() {
            None => {
                let dir = if ce.dir.trim().is_empty() {
                    self.catalog.suggest_cat_dir_for(&name)
                } else {
                    ce.dir.trim().to_string()
                };
                match self.catalog.add_category(&name, &dir) {
                    Ok(_) => {
                        let p = crate::paths::resolve(&self.root, &format!("apps/{}", dir.trim()));
                        if let Err(e) = std::fs::create_dir_all(&p) {
                            fail(self, ce, format!("建目录失败：{e}"));
                            return;
                        }
                        self.save_categories(&format!("已新建分类「{name}」"));
                    }
                    Err(e) => fail(self, ce, e),
                }
            }
            Some(id) => match self.catalog.rename_category(&id, &name) {
                Ok(()) => self.save_categories(&format!("分类已改名为「{name}」")),
                Err(e) => fail(self, ce, e),
            },
        }
    }

    /// 新建 / 编辑表单（自绘 Area，风格与设置面板一致）
    fn editor_window(&mut self, ctx: &egui::Context) {
        if self.editor.is_none() {
            return;
        }
        let mut cats_src = self.catalog.categories.clone();
        cats_src.sort_by_key(|c| c.order);
        let cats: Vec<(String, String)> = cats_src
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect();

        // 扫描包目录里还没登记的 exe（只对已存在的包有效）
        let scan_candidates: Vec<String> = self
            .editor
            .as_ref()
            .and_then(|e| e.id.clone())
            .and_then(|id| self.catalog.packages.iter().position(|p| p.id == id))
            .map(|idx| {
                let base = self.pkg_dir(idx);
                let reg: Vec<String> = self.catalog.packages[idx]
                    .programs
                    .iter()
                    .map(|p| norm_exe(&p.exe))
                    .collect();
                scan_exes(&base)
                    .into_iter()
                    .filter(|rel| !reg.contains(&norm_exe(rel)))
                    .collect()
            })
            .unwrap_or_default();

        // v1.93：编辑器里把 exe / 工作目录解析成绝对路径展示给用户核对，与启动口径一致。
        // 必须在 Area::show 闭包外预计算（闭包内要可变借用 self.editor）。
        let editor_base: Option<PathBuf> = self
            .editor
            .as_ref()
            .and_then(|e| e.id.clone())
            .and_then(|id| self.catalog.packages.iter().position(|p| p.id == id))
            .map(|idx| self.pkg_dir(idx));
        // v1.93.1：新建包「浏览…」默认打开 apps 根。在 Area::show 闭包外预计算成 owned
        // String，避免闭包内再借 self.root（闭包内同时可变借用 self.editor）。
        let apps_root_str = crate::paths::apps_root(&self.root)
            .to_string_lossy()
            .to_string();

        let screen = ctx.content_rect();
        // v1.24：宽度跟着主窗口收窄（原来死钉 580，窗口一窄就压到侧栏上）；
        // 高度不再写死 690 —— 表单整体放进一条滚动区，小窗口也能滚到「保存」。
        let size = egui::vec2((580.0f32).min((screen.width() - 40.0).max(360.0)), 690.0);
        // 表单会随内容长高，起始位置固定贴顶，避免底部越出屏幕
        let start = self
            .editor
            .as_ref()
            .and_then(|e| e.pos)
            .map(|p| {
                egui::pos2(
                    p.x.min(screen.max.x - size.x - 8.0).max(screen.min.x + 8.0),
                    p.y.min((screen.max.y - 120.0).max(screen.min.y + 8.0))
                        .max(screen.min.y + 8.0),
                )
            })
            .unwrap_or_else(|| {
                egui::pos2(
                    (screen.center().x - size.x * 0.5).max(screen.min.x + 10.0),
                    screen.min.y + 20.0,
                )
            });
        // 表单可见高度：窗口底边减去「起始位置 + 标题行 + 底部按钮 + 内外边距」。
        // 132 ≈ 1:(边框+内边距顶) 20 + 标题行与分隔线 44 + 按钮区 48 + 底部留白 20。
        // 把这部分留够，「保存 / 取消」才不会被挤出窗口——egui 超出窗口的内容不绘制。
        let form_max_h = (screen.max.y - start.y - 132.0).max(160.0);
        let mut save = false;
        let mut cancel = false;
        let mut del_prog: Option<usize> = None;
        let mut set_default: Option<usize> = None;
        let mut add_blank = false;
        let mut want_pick = false;
        let mut apply_scan = false;
        // v1.25：点了"拉取并新建"
        let mut gh_go = false;
        let s = theme::scale();
        let w = size.x - 28.0;

        let area = egui::Area::new(egui::Id::unique("editor_area"))
            .fixed_pos(start)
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
                        color: Color32::from_black_alpha(if p.dark { 90 } else { 26 }),
                    })
                    .show(ui, |ui| {
                        ui.set_width(w);
                        let Some(ed) = self.editor.as_mut() else {
                            return;
                        };
                        let title = match &ed.id {
                            Some(_) => "编辑软件包",
                            None => "新建软件包",
                        };
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(title)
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
                                        cancel = true;
                                    }
                                },
                            );
                        });
                        ui.separator();

                        // v1.24：表单主体整体可滚动。
                        // 原来整张表单是"固定 690 高"死画下来的，字段一多（程序列表 + 来源校验）
                        // 就顶出主窗口下沿——而超出窗口的部分根本不会被绘制，用户看到的就是
                        // "弹窗信息显示不全"。「保存 / 取消」留在滚动区外，任何窗口高度都点得到。
                        egui::ScrollArea::vertical()
                            .id_salt("editor_form")
                            .max_height(form_max_h)
                            // 常显滚动条：面板被压扁时，用户得看得出"下面还有内容"
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                            )
                            // v1.74：纵向 auto_shrink 打开——表单短（比如新建时「程序」还是 0 条）时
                            // 弹窗跟着内容收高，不再拖着一大块空白到底部
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                        let row_h = 26.0 * s;

                        // v1.25：从 GitHub 一键导入；v1.60 兼收第三方固定地址的整包（网络孤版）。
                        // 只新建时出现（编辑已有包再"导入"会多出一个同 id 包，含义混乱）。
                        if ed.id.is_none() {
                            let pc = p;
                            egui::Frame::new()
                                .fill(pc.inner)
                                .stroke(egui::Stroke::new(1.0, pc.line))
                                .corner_radius(egui::CornerRadius::same(10))
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new("从 GitHub 一键导入 / 第三方软件包url")
                                                .size(theme::fs(12.5))
                                                .strong()
                                                .color(pc.text),
                                        );
                                        ui.label(
                                            egui::RichText::new("自动取最新 release 的 Windows x64")
                                                .size(theme::fs(10.5))
                                                .color(pc.muted),
                                        );
                                    });
                                    ui.add_space(3.0);
                                    ui.horizontal(|ui| {
                                        let btn_w = 76.0 * s;
                                        let r = te_full(ui, &mut ed.gh_url, row_h, btn_w + 12.0, |b| {
                                            egui::TextEdit::singleline(b)
                                                .hint_text("https://github.com/owner/repo")
                                        });
                                        let enter = r.lost_focus()
                                            && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                        let go = act_button_sized(
                                            ui,
                                            p,
                                            "拉取并新建",
                                            ActKind::Primary,
                                            "后台下载最新版并解压到包里，完成后自动登记；进度在底部状态栏",
                                            btn_w,
                                            row_h,
                                        )
                                        .clicked()
                                            || enter;
                                        if go {
                                            gh_go = true;
                                        }
                                    });
                                    ui.add_space(3.0);
                                    ui.label(
                                        egui::RichText::new(
                                            "GitHub项目导入 粘：https://github.com/Koimsurai/Arke",
                                        )
                                        .size(theme::fs(10.0))
                                        .color(pc.muted),
                                    );
                                    ui.label(
                                        egui::RichText::new(
                                            "第三方项目导入 粘：https://releases.landrop.app/landrop-v2-qt/LANDrop-latest-win.zip",
                                        )
                                        .size(theme::fs(10.0))
                                        .color(pc.muted),
                                    );
                                });
                            ui.add_space(6.0);
                        }

                        let field =
                            |ui: &mut egui::Ui, label: &str, buf: &mut String, hint: &str| {
                                ui.label(
                                    egui::RichText::new(label)
                                        .size(theme::fs(12.0))
                                        .color(p.muted),
                                );
                                te_full(ui, buf, row_h, 0.0, |b| {
                                    egui::TextEdit::singleline(b).hint_text(hint)
                                });
                                ui.add_space(4.0);
                            };

                        {
                                ui.set_width(ui.available_width());
                                field(ui, "名称", &mut ed.name, "显示在卡片上的名字");
                                ui.label(
                                    egui::RichText::new("分类")
                                        .size(theme::fs(12.0))
                                        .color(p.muted),
                                );
                                let cur_name = cats
                                    .iter()
                                    .find(|(id, _)| *id == ed.cat)
                                    .map(|(_, n)| n.clone())
                                    .unwrap_or_else(|| "（未选）".to_string());
                                egui::ComboBox::from_id_salt("editor_cat")
                                    .selected_text(cur_name)
                                    .width(ui.available_width())
                                    .show_ui(ui, |ui| {
                                        for (id, name) in &cats {
                                            if ui.selectable_label(ed.cat == *id, name).clicked() {
                                                ed.cat = id.clone();
                                            }
                                        }
                                    });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("版本")
                                                .size(theme::fs(12.0))
                                                .color(p.muted),
                                        );
                                        te_field(
                                            ui,
                                            &mut ed.ver,
                                            Some(egui::vec2(140.0 * s, row_h)),
                                            |b| {
                                                egui::TextEdit::singleline(b).hint_text("如 1.4.2")
                                            },
                                        );
                                    });
                                    ui.add_space(8.0);
                                    ui.vertical(|ui| {
                                        ui.label(
                                            egui::RichText::new("标签（逗号分隔）")
                                                .size(theme::fs(12.0))
                                                .color(p.muted),
                                        );
                                        te_full(ui, &mut ed.tags, row_h, 0.0, |b| {
                                            egui::TextEdit::singleline(b).hint_text("绿化, 便携")
                                        });
                                    });
                                });
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("简介")
                                        .size(theme::fs(12.0))
                                        .color(p.muted),
                                );
                                te_full(ui, &mut ed.desc, 84.0 * s, 0.0, |b| {
                                    egui::TextEdit::multiline(b)
                                        .hint_text("一两句话说清它做什么（详情面板的 L1）")
                                        .desired_rows(3)
                                });
                                ui.add_space(8.0);

                                // ---------------- 引用模式（FR-04.6）
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut ed.ref_mode,
                                        egui::RichText::new("引用模式（只登记路径，不搬文件）")
                                            .size(theme::fs(11.0)),
                                    );
                                });
                                if ed.ref_mode {
                                    ui.add_space(2.0);
                                    ui.label(
                                        egui::RichText::new("引用目录（绝对路径）")
                                            .size(theme::fs(12.0))
                                            .color(p.muted),
                                    );
                                    let r = te_full(ui, &mut ed.ref_path, row_h, 0.0, |b| {
                                        egui::TextEdit::singleline(b)
                                            .hint_text("例如 D:\\Tools\\SomeApp")
                                    });
                                    // 手填目录时顺手把程序 exe 折算成相对路径，免得两处对不上
                                    if r.lost_focus()
                                        && !ed.ref_path.trim().is_empty()
                                        && let Ok(base) = std::path::Path::new(ed.ref_path.trim())
                                            .canonicalize()
                                    {
                                        for d in ed.programs.iter_mut() {
                                            if let Ok(abs) = std::path::Path::new(d.exe.trim())
                                                .canonicalize()
                                                && let Ok(rel) = abs.strip_prefix(&base)
                                            {
                                                d.exe = rel.to_string_lossy().to_string();
                                            }
                                        }
                                    }
                                    ui.label(
                                        egui::RichText::new(
                                            "程序 exe 填相对这个目录的路径；引用盘不在时卡片会标不可用。",
                                        )
                                        .size(theme::fs(10.0))
                                        .color(p.muted),
                                    );
                                }
                                ui.add_space(8.0);

                                // ---------------- 保留旧版本（v1.47）
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut ed.keep_old,
                                        egui::RichText::new("更新时保留旧版本")
                                            .size(theme::fs(11.0)),
                                    )
                                    .on_hover_text(
                                        "勾上：更新这个包前把旧文件复制到 .versions\\<时间戳>\\，只留最近 1 份。\n\
                                         不勾：更新成功后删掉本次备份，磁盘只留新版本。\n\
                                         默认跟随设置里的全局开关。",
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(if ed.keep_old {
                                        "更新后旧文件保留在包目录的 .versions 文件夹里"
                                    } else {
                                        "更新后只留新版本，旧文件不保留"
                                    })
                                    .size(theme::fs(10.0))
                                    .color(p.muted),
                                );

                                // ---------------- 停止升级（v1.94.0）
                                ui.horizontal(|ui| {
                                    ui.checkbox(
                                        &mut ed.stop_update,
                                        egui::RichText::new(
                                            "停止升级（检查更新时跳过此软件）",
                                        )
                                        .size(theme::fs(11.0)),
                                    )
                                    .on_hover_text(
                                        "勾上后，软件库更新检查、启动自动检查、右键「检测更新」\n\
                                         和命令行检查都会跳过这个软件；已在下载中的任务不受影响。\n\
                                         想恢复更新时，回到这里取消勾选并保存即可。",
                                    );
                                });
                                ui.label(
                                    egui::RichText::new(if ed.stop_update {
                                        "已停止升级：检查更新时将跳过此软件"
                                    } else {
                                        "默认不勾；勾选后该软件不再参与任何更新检查"
                                    })
                                    .size(theme::fs(10.0))
                                    .color(if ed.stop_update { p.warn } else { p.muted }),
                                );
                                ui.add_space(8.0);
                                ui.separator();

                                // ---------------- 程序列表（FR-06.2 / FR-06.3 / FR-14.4）
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "程序（{}）",
                                            ed.programs.len()
                                        ))
                                        .size(theme::fs(12.0))
                                        .color(p.muted),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if link_chip(
                                                ui,
                                                p,
                                                egui::RichText::new("+ 浏览 exe")
                                                    .size(theme::fs(10.5)),
                                                "挑本机的一个 exe 加进这个包",
                                            )
                                            .clicked()
                                            {
                                                want_pick = true;
                                            }
                                            if link_chip(
                                                ui,
                                                p,
                                                egui::RichText::new("+ 手填一行")
                                                    .size(theme::fs(10.5)),
                                                "自己填程序名与路径",
                                            )
                                            .clicked()
                                            {
                                                add_blank = true;
                                            }
                                            if !scan_candidates.is_empty()
                                                && link_chip(
                                                    ui,
                                                    p,
                                                    egui::RichText::new(format!(
                                                        "扫描目录（{} 个未登记）",
                                                        scan_candidates.len()
                                                    ))
                                                    .size(theme::fs(10.5)),
                                                    "把包目录里还没登记的 exe 一次加进来",
                                                )
                                                .clicked()
                                            {
                                                apply_scan = true;
                                            }
                                        },
                                    );
                                });
                                let small = |t: &str| {
                                    egui::RichText::new(t)
                                        .size(theme::fs(11.0))
                                        .color(p.muted)
                                };
                                if ed.programs.is_empty() {
                                    ui.label(
                                        egui::RichText::new(
                                            "还没有程序。点「+ 浏览 exe」挑本机文件，或把 exe 拖到窗口上。",
                                        )
                                        .size(theme::fs(11.2))
                                        .color(p.muted),
                                    );
                                }
                                let n_progs = ed.programs.len();
                                egui::ScrollArea::vertical()
                                    .max_height(248.0 * s)
                                    // v1.74：程序列表也按内容收高——0 条时不再留 248 px 的空洞
                                    .auto_shrink([false, true])
                                    .id_salt("editor_progs")
                                    .show(ui, |ui| {
                                        // 给右侧滚动条留位，别压住「移除此程序」
                                        ui.set_width((ui.available_width() - 10.0).max(120.0));
                                for (i, d) in ed.programs.iter_mut().enumerate() {
                                    let head = format!(
                                        "{} {}",
                                        if d.default { "★" } else { "·" },
                                        if d.name.trim().is_empty() {
                                            if d.exe.is_empty() {
                                                "（未填 exe）".to_string()
                                            } else {
                                                d.exe.clone()
                                            }
                                        } else {
                                            d.name.clone()
                                        }
                                    );
                                    egui::CollapsingHeader::new(
                                        egui::RichText::new(head)
                                            .size(theme::fs(11.8))
                                            .color(p.text2),
                                    )
                                    .id_salt(("prog_row", i))
                                    .default_open(i == 0 || n_progs == 1)
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            ui.label(small("名称"));
                                            te_full(ui, &mut d.name, 24.0 * s, 0.0, |b| {
                                                egui::TextEdit::singleline(b).hint_text("显示名")
                                            });
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(small("exe "));
                                            let bw = 64.0 * s;
                                            te_full(ui, &mut d.exe, 24.0 * s, bw + 6.0, |b| {
                                                egui::TextEdit::singleline(b)
                                                    .hint_text("相对包目录，如 Arke.exe")
                                            });
                                            let browse_clicked = act_button_sized(
                                                ui,
                                                p,
                                                "浏览…",
                                                ActKind::Tonal,
                                                "挑本机 exe（对话框定位到当前 exe 所在目录）",
                                                bw,
                                                24.0 * s,
                                            )
                                            .clicked();
                                            if browse_clicked {
                                                // v1.93.1：定位到当前 exe 的父目录并预填文件名；
                                                // exe 为空或推导目录不存在时，browse_target 回退包目录。
                                                let (init_dir, init_file) = match editor_base.as_ref()
                                                {
                                                    Some(base) => {
                                                        let (dir, file) =
                                                            browse_target(base, d.exe.trim());
                                                        (
                                                            Some(dir.to_string_lossy().to_string()),
                                                            file,
                                                        )
                                                    }
                                                    None => (None, None),
                                                };
                                                if let Some(path) = crate::picker::pick_exe_at(
                                                    init_dir.as_deref(),
                                                    init_file.as_deref(),
                                                ) {
                                                    d.exe = path.display().to_string();
                                                }
                                            }
                                        });
                                        if let Some(base) = &editor_base {
                                            let exe_trim = d.exe.trim();
                                            if !exe_trim.is_empty() {
                                                let shown = resolve_exe_path(base, exe_trim);
                                                ui.label(
                                                    egui::RichText::new(format!(
                                                        "完整位置：{}",
                                                        shown.display()
                                                    ))
                                                    .size(theme::fs(9.3))
                                                    .color(p.muted),
                                                );
                                            }
                                        }
                                        ui.horizontal(|ui| {
                                            ui.label(small("参数"));
                                            te_full(ui, &mut d.args, 24.0 * s, 0.0, |b| {
                                                egui::TextEdit::singleline(b)
                                                    .hint_text("可空；含空格用双引号")
                                            });
                                        });
                                        ui.horizontal(|ui| {
                                            ui.label(small("目录"));
                                            te_full(ui, &mut d.workdir, 24.0 * s, 0.0, |b| {
                                                egui::TextEdit::singleline(b)
                                                    .hint_text("可空；相对包目录或绝对路径")
                                            });
                                        });
                                        if let Some(base) = &editor_base {
                                            let exe_trim = d.exe.trim();
                                            let wd_trim = d.workdir.trim();
                                            if !exe_trim.is_empty() || !wd_trim.is_empty() {
                                                let exe_path = if exe_trim.is_empty() {
                                                    base.clone()
                                                } else {
                                                    resolve_exe_path(base, exe_trim)
                                                };
                                                let cwd = resolve_workdir(base, &exe_path, wd_trim);
                                                let tip = if wd_trim.is_empty() {
                                                    format!(
                                                        "目录留空，实际使用 exe 所在目录：{}",
                                                        cwd.display()
                                                    )
                                                } else {
                                                    format!("实际工作目录：{}", cwd.display())
                                                };
                                                ui.label(
                                                    egui::RichText::new(tip)
                                                        .size(theme::fs(9.3))
                                                        .color(p.muted),
                                                );
                                            }
                                        }
                                        ui.horizontal(|ui| {
                                            ui.label(small("来源"));
                                            // v1.49：上面几行 TextEdit 都按 24*s 画，而 ComboBox 的高度
                                            // 只认 `interact_size.y`（默认 ~20），并排就差出半个字高。
                                            ui.spacing_mut().interact_size.y = 24.0 * s;
                                            let cw = 132.0 * s;
                                            egui::ComboBox::from_id_salt(("prog_src", i))
                                                .selected_text(src_name(&d.src_type))
                                                .width(cw)
                                                .show_ui(ui, |ui| {
                                                    for t in
                                                        ["github", "direct", "bundle", "manual", "none"]
                                                    {
                                                        if ui
                                                            .selectable_label(
                                                                d.src_type == t,
                                                                src_name(t),
                                                            )
                                                            .clicked()
                                                        {
                                                            d.src_type = t.to_string();
                                                        }
                                                    }
                                                });
                                            if d.src_type == "github" {
                                                te_full(ui, &mut d.src_repo, 24.0 * s, 0.0, |b| {
                                                    egui::TextEdit::singleline(b)
                                                        .hint_text("owner/name")
                                                });
                                            } else if d.src_type == "direct" {
                                                te_full(ui, &mut d.src_url, 24.0 * s, 0.0, |b| {
                                                    egui::TextEdit::singleline(b)
                                                        .hint_text("https://… 第三方直链地址")
                                                });
                                            } else if d.src_type == "manual"
                                                || d.src_type == "none"
                                            {
                                                te_full(ui, &mut d.src_note, 24.0 * s, 0.0, |b| {
                                                    egui::TextEdit::singleline(b)
                                                        .hint_text("来源说明（必填）")
                                                });
                                            }
                                        });
                                        ui.horizontal(|ui| {
                                            ui.checkbox(
                                                &mut d.admin,
                                                egui::RichText::new("管理员运行")
                                                    .size(theme::fs(11.0)),
                                            );
                                            if ui
                                                .checkbox(
                                                    &mut d.default,
                                                    egui::RichText::new("默认启动")
                                                        .size(theme::fs(11.0)),
                                                )
                                                .changed()
                                                && d.default
                                            {
                                                set_default = Some(i);
                                            }
                                            ui.with_layout(
                                                egui::Layout::right_to_left(
                                                    egui::Align::Center,
                                                ),
                                                |ui| {
                                                    if ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("移除此程序")
                                                                    .size(theme::fs(10.5))
                                                                    .color(p.warn),
                                                            )
                                                            .frame(false)
                                                            .min_size(egui::vec2(0.0, 22.0 * theme::scale())),
                                                        )
                                                        .clicked()
                                                    {
                                                        del_prog = Some(i);
                                                    }
                                                },
                                            );
                                        });
                                    });
                                }
                                    });
                                ui.add_space(6.0);

                                if ed.id.is_none() {
                                    ui.separator();
                                    ui.label(
                                        egui::RichText::new("新包先复制一个 exe（可选）")
                                            .size(theme::fs(12.0))
                                            .color(p.muted),
                                    );
                                    ui.horizontal(|ui| {
                                        let bw = 86.0 * s;
                                        te_full(ui, &mut ed.exe, row_h, bw + 8.0, |b| {
                                            egui::TextEdit::singleline(b)
                                                .hint_text("留空则建空包，稍后拖入 exe")
                                        });
                                        ui.add_space(4.0);
                                        let new_pkg_clicked = act_button_sized(
                                            ui,
                                            p,
                                            "浏览…",
                                            ActKind::Tonal,
                                            "从资源管理器挑一个 exe（也可以直接拖到窗口上）",
                                            bw,
                                            row_h,
                                        )
                                        .clicked();
                                        if new_pkg_clicked {
                                            // v1.93.1：新包尚未落盘，初始目录给 apps 根。
                                            if let Some(path) = crate::picker::pick_exe_at(
                                                Some(apps_root_str.as_str()),
                                                None,
                                            ) {
                                                ed.exe = path.display().to_string();
                                                ed.err.clear();
                                            }
                                        }
                                    });
                                    ui.add_space(4.0);
                                }
                        }

                        }); // ← 表单滚动区到此结束，「保存 / 取消」固定在外

                        // v1.54f：错误提示固定在滚动区之外——原来它排在表单最末尾，
                        // 窗口不高、表单又长时用户根本滚不到，表现就是"点保存没反应"。
                        if !ed.err.is_empty() {
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    egui::RichText::new(format!("⚠ {}", ed.err))
                                        .size(theme::fs(12.0))
                                        .color(p.warn),
                                );
                            });
                        }

                        ui.add_space(8.0);
                        ui.separator();
                        ui.horizontal(|ui| {
                            if act_button_sized(
                                ui,
                                p,
                                "保存",
                                ActKind::Primary,
                                if ed.id.is_none() {
                                    "只登记本地包，不下载"
                                } else {
                                    "保存这个包的改动"
                                },
                                84.0 * s,
                                30.0 * s,
                            )
                            .clicked()
                            {
                                save = true;
                            }
                            ui.add_space(6.0);
                            if act_button_sized(
                                ui,
                                p,
                                "取消",
                                ActKind::Tonal,
                                "不做修改",
                                70.0 * s,
                                30.0 * s,
                            )
                            .clicked()
                            {
                                cancel = true;
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    // 新建时把「保存」和「拉取并新建」的分工写在旁边，
                                    // 省得以为两个按钮干同一件事
                                    let tail = if ed.id.is_none() {
                                        "保存只登记本地包，不下载；填了 GitHub 或第三方包地址就走「拉取并新建」"
                                    } else {
                                        "每个程序都要有来源：GitHub 上游 / 随包更新 / 孤本说明"
                                    };
                                    ui.label(
                                        egui::RichText::new(tail)
                                            .size(theme::fs(10.0))
                                            .color(p.muted),
                                    );
                                },
                            );
                        });
                    });
            });
        if let Some(ed) = self.editor.as_mut() {
            ed.pos = Some(area.response.rect.min);
        }

        // ---- 程序区动作（渲染完之后再动数据）
        if let Some(i) = set_default
            && let Some(ed) = self.editor.as_mut()
        {
            for (j, d) in ed.programs.iter_mut().enumerate() {
                d.default = j == i;
            }
        }
        if let Some(i) = del_prog
            && let Some(ed) = self.editor.as_mut()
            && i < ed.programs.len()
        {
            let was = ed.programs.remove(i);
            if was.default && !ed.programs.is_empty() {
                ed.programs[0].default = true;
            }
        }
        if add_blank && let Some(ed) = self.editor.as_mut() {
            ed.programs.push(ProgDraft::blank());
        }
        if want_pick {
            // v1.93.1：「+ 浏览 exe」在已有包编辑器里默认定位到包目录（editor_base）。
            let init_dir = editor_base
                .as_ref()
                .map(|b| b.to_string_lossy().to_string());
            if let Some(path) = crate::picker::pick_exe_at(init_dir.as_deref(), None) {
                let name = path
                    .file_name()
                    .map(|f| f.to_string_lossy().to_string())
                    .unwrap_or_default();
                if let Some(ed) = self.editor.as_mut() {
                    let mut d = ProgDraft::from_exe(&name);
                    d.exe = path.display().to_string();
                    ed.programs.push(d);
                }
            }
        }
        if apply_scan && let Some(ed) = self.editor.as_mut() {
            for rel in &scan_candidates {
                ed.programs.push(ProgDraft::from_exe(rel));
            }
        }

        if gh_go {
            // 取走编辑器里的地址与分类；地址不合法时保留弹窗让用户改
            let (url, cat) = self
                .editor
                .as_ref()
                .map(|e| (e.gh_url.clone(), e.cat.clone()))
                .unwrap_or_default();
            // v1.60：第三方整包地址没有"多个资产"可挑，直接入队；GitHub 仓库才弹下载清单
            if crate::netpkg::looks_like_file(&url) {
                if self.start_net_import(ctx, &url, &cat) {
                    self.editor = None;
                }
            } else {
                // v1.55：先弹「下载清单」让用户挑版本，确认后才入队
                self.begin_pick(ctx, &url, cat);
            }
            return;
        }

        if save {
            // v1.54f：新建时填了 GitHub 地址、又没给本地 exe，点「保存」直接按「拉取并新建」走。
            // 否则会存出一个永远没有文件的空包，看着就像"保存没生效"。
            let to_gh = self.editor.as_ref().is_some_and(|e| {
                e.id.is_none()
                    && !e.gh_url.trim().is_empty()
                    && e.exe.trim().is_empty()
                    && e.programs.iter().all(|d| d.exe.trim().is_empty())
            });
            if to_gh {
                let (url, cat) = self
                    .editor
                    .as_ref()
                    .map(|e| (e.gh_url.clone(), e.cat.clone()))
                    .unwrap_or_default();
                // v1.60：直链同样直接拉取；GitHub 仓库仍先走「下载清单」
                if crate::netpkg::looks_like_file(&url) {
                    if self.start_net_import(ctx, &url, &cat) {
                        self.editor = None;
                    }
                } else {
                    // v1.55：同样先走「下载清单」
                    self.begin_pick(ctx, &url, cat);
                }
                return;
            }
            self.save_editor();
        } else if cancel {
            self.editor = None;
        }
    }

    // ------------------------------------------------- FR-05.21 详情抽屉

    /// FR-01.4 / FR-14.10：所有写入口统一过这道门
    fn write_gate(&self) -> Option<String> {
        if self.readonly {
            return Some("只读模式：数据目录不可写，登记 / 更新 / 删除均已禁用".to_string());
        }
        if matches!(self.apply, ApplyState::Running { .. }) {
            return Some("正在应用更新，暂不能改清单".to_string());
        }
        None
    }

    fn open_detail(&mut self, idx: usize) {
        let id = self.catalog.packages[idx].id.clone();
        if self.detail.as_ref().is_some_and(|d| d.pkg_id == id) {
            return;
        }
        let note = self.read_note(idx);
        // v1.36：点开卡片只给「简介」，完整说明一律折叠——README 动辄几百行，
        // 每次单击都把抽屉灌满，"看看这软件是干嘛的"就变慢了。
        // 折叠状态下先探一下本地有没有存货，好提示"点开秒开"。
        let l2_local = self.local_doc(idx, &id).is_some();
        self.detail = Some(Detail {
            pkg_id: id,
            l2: L2::Idle,
            l2_serial: 0,
            l2_local,
            l2_note: None,
            l2_hidden: false,
            l2_shown: L2_PREVIEW_LINES,
            note,
            vars: Vars::Idle,
            vars_t0: None,
        });
        // v1.43：顺手把 ★ 拉起来（有缓存就立刻显示，没有就先画「★ …」）
        self.start_stars();
        // v1.88：简介是空 / 占位（导入时的「从 x 导入（v1.2）」或程序体积串）时，
        // 由 `ui()` 里统一去 GitHub 补一次真简介——`--show-detail` 那条路径不经过这里。
    }

    fn note_path(&self, idx: usize) -> PathBuf {
        self.pkg_dir(idx).join("_udisk.md")
    }

    fn read_note(&self, idx: usize) -> Note {
        match std::fs::read_to_string(self.note_path(idx)) {
            Ok(t) => Note::Ok(t),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Note::Missing,
            Err(e) => Note::Err(format!("读取失败：{e}")),
        }
    }

    fn doc_cache_path(&self, id: &str) -> PathBuf {
        self.root
            .join("data")
            .join("cache")
            .join("readme")
            .join(format!("{id}.md"))
    }

    /// v1.35：缓存旁边记一行"这份说明来自哪个文件"，重新打开时才知道是
    /// `README.zh-CN.md` 还是英文兜底，而不是只剩一句干巴巴的"本地缓存"。
    fn doc_from_path(&self, id: &str) -> PathBuf {
        self.doc_cache_path(id).with_extension("from")
    }

    fn cached_from_note(&self, id: &str) -> String {
        match std::fs::read_to_string(self.doc_from_path(id)) {
            Ok(s) if !s.trim().is_empty() => format!("本地缓存 · {}", s.trim()),
            _ => "本地缓存".to_string(),
        }
    }

    // ---- v1.36：说明改成"跟着包走"，存进包自己的目录

    /// 说明文件的落点：`apps/<分类>/<包>/_udisk-readme.md`。
    ///
    /// 刻意叫 `_udisk-readme.md` 而不是 `README.md`——不少绿色软件自带
    /// `README.md` / `readme.txt`，同名会把人家的原文件覆盖掉；`_udisk-` 前缀
    /// 和笔记 `_udisk.md` 是一套，一眼能看出是本程序写的。
    fn pkg_readme_path(&self, idx: usize) -> PathBuf {
        self.pkg_dir(idx).join("_udisk-readme.md")
    }

    /// 旁边记一行"这份说明来自上游哪个文件"（`README.zh-CN.md` 之类）
    fn pkg_readme_from_path(&self, idx: usize) -> PathBuf {
        self.pkg_dir(idx).join("_udisk-readme.from")
    }

    /// 本地已有的说明：先看包目录，再看 v1.35 时期留在 `data/cache` 的旧缓存
    /// （老用户升级上来不至于说明全丢）。返回 `(正文, 来源标注)`。
    fn local_doc(&self, idx: usize, id: &str) -> Option<(String, String)> {
        let note_of = |p: &std::path::Path| {
            std::fs::read_to_string(p)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        if let Ok(t) = std::fs::read_to_string(self.pkg_readme_path(idx))
            && !t.trim().is_empty()
        {
            let from = note_of(&self.pkg_readme_from_path(idx)).unwrap_or_else(|| "README".into());
            return Some((t, from));
        }
        if let Ok(t) = std::fs::read_to_string(self.doc_cache_path(id))
            && !t.trim().is_empty()
        {
            return Some((t, self.cached_from_note(id)));
        }
        None
    }

    /// 把说明落到包目录；落不下就退回 `data/cache`，保证"这次看到了，下次还在"。
    ///
    /// 会落不下有三种：只读介质（写保护 U 盘）、引用模式（包里只是路径，
    /// 往用户自己的外部目录写文件太越界）、以及包目录这次真的写失败。
    fn save_doc(&self, idx: usize, id: &str, text: &str, from: &str) {
        if !self.catalog.packages[idx].is_reference() {
            let p = self.pkg_readme_path(idx);
            let dir_ok = p
                .parent()
                .is_some_and(|d| std::fs::create_dir_all(d).is_ok());
            if dir_ok && std::fs::write(&p, text).is_ok() {
                let _ = std::fs::write(self.pkg_readme_from_path(idx), from);
                return;
            }
        }
        let cache = self.doc_cache_path(id);
        if let Some(parent) = cache.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(&cache, text);
        let _ = std::fs::write(self.doc_from_path(id), from);
    }

    /// v1.36a：把 v1.35 留在全局缓存里的说明搬进各自的包目录。
    ///
    /// v1.35 的说明存在 `data/cache/readme/<id>.md`——这是全局缓存，删一次就没了、
    /// 换块 U 盘也没有，和"说明跟着包走"的承诺不符。启动时做一次幂等搬迁
    /// （包目录已有说明就跳过；引用模式与只读模式不碰），失败只记日志不打扰用户。
    /// 旧缓存不删，留着当回退。
    fn migrate_docs(&mut self) {
        if self.readonly {
            return;
        }
        let mut moved = 0usize;
        for idx in 0..self.catalog.packages.len() {
            if self.catalog.packages[idx].is_reference() {
                continue;
            }
            if self.pkg_readme_path(idx).exists() {
                continue;
            }
            let id = self.catalog.packages[idx].id.clone();
            let Ok(text) = std::fs::read_to_string(self.doc_cache_path(&id)) else {
                continue;
            };
            if text.trim().is_empty() {
                continue;
            }
            let from = std::fs::read_to_string(self.doc_from_path(&id))
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "README".to_string());
            self.save_doc(idx, &id, &text, &from);
            moved += 1;
        }
        if moved > 0 {
            crate::log::info(format!("已把 {moved} 份旧缓存说明搬进各包的目录"));
        }
    }

    /// 展开 L2 完整说明。v1.36 的取数顺序：
    ///
    /// ① 本地有存货就**先亮出来**（秒开，不等网络）；
    /// ② 同时后台向上游拉一次最新；
    /// ③ 拉到了就替换成"上游最新"并回写包目录；拉不到（断网 / 慢网 / 限流）
    ///    就保持本地那份不动，只在状态栏说一句为什么没换成最新的。
    ///
    /// 本地一份都没有时，才让用户看着 spinner 等这一趟网络。
    fn load_l2(&mut self) {
        let Some(d) = self.detail.as_ref() else {
            return;
        };
        if matches!(d.l2, L2::Loading) {
            return;
        }
        let pkg_id = d.pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            return;
        };
        // 同一个包已经有请求在飞，别重复打 API（GitHub 匿名只有 60 次/小时）
        if self.l2_rx.as_ref().is_some_and(|(pid, _)| *pid == pkg_id) {
            return;
        }
        let pkg = &self.catalog.packages[idx];
        let readme = pkg
            .extra
            .get("readme")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_start_matches('/')
            .to_string();
        let src = pkg.extra.get("package_source");
        let repo = src
            .and_then(|v| v.get("repo"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let homepage = src
            .and_then(|v| v.get("homepage").or_else(|| v.get("download_page")))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let local = self.local_doc(idx, &pkg_id);
        // 每次展开都重新判定，上一轮的"上游没拉到"附注不能带到这一次
        if let Some(d) = self.detail.as_mut() {
            d.l2_note = None;
        }

        if repo.is_empty() {
            // direct 型（非 GitHub）：没有仓库就没有"最新"可拉，只能给本地或指到官网
            match local {
                Some((t, from)) => {
                    if let Some(d) = self.detail.as_mut() {
                        set_l2(d, L2::Ok(t, format!("本地说明 · {from}")));
                        d.l2_local = true;
                        d.l2_hidden = false;
                        d.l2_shown = L2_PREVIEW_LINES;
                    }
                }
                None => {
                    let where_to = if homepage.is_empty() {
                        "点上方「来源页」看官网说明".to_string()
                    } else {
                        format!("点上方「来源页」看 {homepage}")
                    };
                    if let Some(d) = self.detail.as_mut() {
                        set_l2(
                            d,
                            L2::Err(format!(
                                "这个软件不是 GitHub 项目，没有 README 可拉；{where_to}"
                            )),
                        );
                    }
                }
            }
            return;
        }

        // 本地有就先上屏，别让用户对着 spinner 等一趟可能很慢的网络
        let has_local = local.is_some();
        match local {
            Some((t, from)) => {
                if let Some(d) = self.detail.as_mut() {
                    set_l2(d, L2::Ok(t, format!("本地说明 · {from}")));
                    d.l2_local = true;
                    d.l2_hidden = false;
                    d.l2_shown = L2_PREVIEW_LINES;
                }
            }
            None => {
                if let Some(d) = self.detail.as_mut() {
                    set_l2(d, L2::Loading);
                    d.l2_shown = L2_PREVIEW_LINES;
                }
            }
        }

        // 后台拉上游最新；结果在 poll_l2 里收
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let pid = pkg_id.clone();
        std::thread::spawn(move || {
            // 源里写了 readme 就按它拉；没写就自动去仓库根目录挑（优先中文版）
            let out = if readme.is_empty() {
                crate::source::fetch_readme_auto(&root, &repo)
            } else {
                crate::source::fetch_doc(&root, &repo, &readme).map(|t| (t, readme.clone()))
            };
            let _ = tx.send(out);
        });
        self.l2_rx = Some((pid, rx));
        self.status = if has_local {
            "已展开本地说明，正在取上游最新（断网或慢网就继续用本地那份）…".to_string()
        } else {
            "正在加载说明…".to_string()
        };
    }

    /// 收 L2 说明的拉取结果（每帧调用）
    fn poll_l2(&mut self) {
        let Some((pid, rx)) = &self.l2_rx else { return };
        match rx.try_recv() {
            Ok(res) => {
                let pid = pid.clone();
                // v1.36：本地那份可能已经亮在屏幕上了。上游没拉到（断网/慢网/限流）时
                // 绝不能把正文冲成一行错误——保持本地内容，只把原因写进状态栏。
                let mut kept_local = false;
                if let Some(d) = self.detail.as_mut()
                    && d.pkg_id == pid
                {
                    match &res {
                        Ok((t, from)) => {
                            set_l2(d, L2::Ok(t.clone(), format!("上游最新 · {from}")));
                            d.l2_local = true;
                            // v1.47：上游刚到就把"已收起"复位，否则用户会以为没换成新的
                            d.l2_hidden = false;
                            d.l2_note = None;
                        }
                        Err(_) if matches!(d.l2, L2::Ok(_, _)) => {
                            kept_local = true;
                            if let Err(e) = &res {
                                d.l2_note = Some(format!("没拉到上游最新（{e}），下面是本地那份"));
                            }
                        }
                        Err(e) => set_l2(d, L2::Err(e.clone())),
                    }
                }
                match res {
                    Ok((t, from)) => {
                        // 落到包目录（`_udisk-readme.md`），换个刀口写不进去就退回 data/cache
                        if let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pid) {
                            self.save_doc(idx, &pid, &t, &from);
                            self.status = format!("说明已更新为上游最新（{from}）");
                        }
                    }
                    Err(e) => {
                        crate::log::warn(format!("说明加载失败 {pid}：{e}"));
                        self.status = if kept_local {
                            format!("上游说明没拉到（{e}），继续用本地那份")
                        } else {
                            format!("说明加载失败：{e}")
                        };
                    }
                }
                self.l2_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if let Some(d) = self.detail.as_mut()
                    && matches!(d.l2, L2::Loading)
                {
                    set_l2(d, L2::Err("加载线程异常退出".to_string()));
                }
                self.l2_rx = None;
            }
        }
    }

    /// v1.30：拉这个 release 的**全部**资产清单（详情页"其他版本"用）。
    ///
    /// 只查 API 不下载任何东西；结果按平台/形态分好类、排好序（Windows 安装版在最前）。
    /// v1.31：`force=false` 时先看会话内缓存（10 分钟），避免反复打 GitHub API 被限流。
    fn start_var_list(&mut self, force: bool) {
        let Some(d) = self.detail.as_ref() else {
            return;
        };
        if matches!(d.vars, Vars::Loading) {
            return;
        }
        let pkg_id = d.pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            return;
        };
        let repo = self.catalog.packages[idx]
            .extra
            .get("package_source")
            .and_then(|v| v.get("repo"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if repo.is_empty() {
            if let Some(d) = self.detail.as_mut() {
                d.vars = Vars::Err(
                    "这个包没绑定 GitHub 仓库（手工 / 直链来源），没有其他版本可列".to_string(),
                );
            }
            return;
        }
        if !force
            && let Some((list, at)) = self.var_cache.get(&pkg_id)
            && at.elapsed().as_secs() < VAR_CACHE_TTL
        {
            let list = list.clone();
            let n = list.len();
            if let Some(d) = self.detail.as_mut() {
                d.vars = Vars::Ok(list);
            }
            self.status = format!("上游共 {n} 个可下载版本（缓存 {VAR_CACHE_TTL}s 内有效）");
            return;
        }
        if let Some(d) = self.detail.as_mut() {
            d.vars = Vars::Loading;
            d.vars_t0 = Some(std::time::Instant::now());
        }
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let pid = pkg_id.clone();
        std::thread::spawn(move || {
            let token = crate::cred::load_token(&root);
            let out = crate::fetch::latest(&repo, token.as_deref(), 25_000)
                .map(|rel| crate::variants::list(&rel));
            let _ = tx.send(out);
        });
        self.var_list_rx = Some((pid, rx));
        self.status = "正在读取上游版本清单…".to_string();
    }

    /// v1.43：打开详情时顺手查一次这个包绑定的 GitHub 仓库有多少 star。
    ///
    /// 为什么不在清单里预存：star 天天在变，存进 `catalog.json` 就等于每次刷新都要改盘，
    /// 而且离线 / 没配置 PAT 的机器会把数字冻在旧值上。这里按 repo 缓存在会话内，
    /// 半小时一次，失败 5 分钟后再试——API 60 次/小时也扛得住来回点。
    fn start_stars(&mut self) {
        let Some(d) = self.detail.as_ref() else {
            return;
        };
        let pkg_id = d.pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            return;
        };
        let repo = self.catalog.packages[idx]
            .extra
            .get("package_source")
            .and_then(|v| v.get("repo"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        // 手工 / 直链包没有仓库，详情页也就不画 ★
        if repo.is_empty() {
            return;
        }
        if let Some((state, at)) = self.stars.get(&repo) {
            let ttl = match state {
                StarsState::Loading => return,
                StarsState::Ok(_) => STARS_TTL_OK,
                StarsState::Err(_) => STARS_TTL_ERR,
            };
            if at.elapsed().as_secs() < ttl {
                return;
            }
        }
        if self.stars_rx.as_ref().is_some_and(|(r, _)| r == &repo) {
            return;
        }
        self.stars
            .insert(repo.clone(), (StarsState::Loading, Instant::now()));
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let repo_w = repo.clone();
        std::thread::spawn(move || {
            let token = crate::cred::load_token(&root);
            let out = crate::fetch::repo_stat(&repo_w, token.as_deref(), 20_000).map(|s| s.stars);
            let _ = tx.send(out);
        });
        self.stars_rx = Some((repo, rx));
    }

    /// 收 star 查询结果（每帧调用）
    fn poll_stars(&mut self) {
        let Some((repo, rx)) = &self.stars_rx else {
            return;
        };
        let repo = repo.clone();
        match rx.try_recv() {
            Ok(res) => {
                let state = match res {
                    Ok(n) => {
                        crate::log::info(format!("GitHub star 数：{repo} = {n}"));
                        StarsState::Ok(n)
                    }
                    Err(e) => {
                        crate::log::warn(format!("GitHub star 数获取失败 {repo}：{e}"));
                        StarsState::Err(e)
                    }
                };
                self.stars.insert(repo, (state, Instant::now()));
                self.stars_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.stars.insert(
                    repo,
                    (StarsState::Err("查询线程异常退出".into()), Instant::now()),
                );
                self.stars_rx = None;
            }
        }
    }

    /// 收"其他版本"清单
    fn poll_var_list(&mut self) {
        let Some((pid, rx)) = &self.var_list_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(res) => {
                let pid = pid.clone();
                if let Some(d) = self.detail.as_mut()
                    && d.pkg_id == pid
                {
                    d.vars_t0 = None;
                    match &res {
                        Ok(v) => d.vars = Vars::Ok(v.clone()),
                        Err(e) => d.vars = Vars::Err(e.clone()),
                    }
                }
                match &res {
                    Ok(v) => {
                        // v1.31：成功的清单进会话缓存，10 分钟内再打开这个包不再打 API
                        self.var_cache
                            .insert(pid.clone(), (v.clone(), Instant::now()));
                        self.status = format!("上游共 {} 个可下载版本", v.len());
                    }
                    Err(e) => {
                        crate::log::warn(format!("版本清单获取失败 {pid}：{e}"));
                        self.status = format!("版本清单获取失败：{e}");
                    }
                }
                self.var_list_rx = None;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                if let Some(d) = self.detail.as_mut()
                    && matches!(d.vars, Vars::Loading)
                {
                    d.vars = Vars::Err("加载线程异常退出".to_string());
                    d.vars_t0 = None;
                }
                self.var_list_rx = None;
            }
        }
    }

    /// v1.30：下载某个"其他版本"到 `apps/<分类>/<包>[_平台]/`，**原封不动保存**。
    ///
    /// 便携 zip/7z 不解压（需求方明确：直接下载即可），安装版 exe 也只是把文件放好，
    /// 双击它才真正安装——本工具不替安装程序做主。
    fn start_var_dl(&mut self, v: crate::variants::Variant) {
        if let Some(w) = self.write_gate() {
            self.status = w;
            return;
        }
        // v1.45：不再"同一时刻只跑一个"——有空槽就直接下，没空槽排进 `pend`，
        // 由 `pump_jobs` 在别人结束、槽位空出来时接着起。
        let Some(d) = self.detail.as_ref() else {
            return;
        };
        let pkg_id = d.pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            return;
        };
        let base = self.pkg_dir(idx);
        let dir = crate::variants::dir_for(&base, v.platform, v.arch);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status = format!("建目录失败：{e}");
            return;
        }
        let dest = dir.join(&v.asset.name);

        // v1.31 空间闸门：变体下载不解压，但要给"下载件 + 旧版备份"留位。
        // 以前这里完全不看剩余空间，大包在小 U 盘上会写到一半失败、留半截文件。
        let old = dest.metadata().map(|m| m.len()).unwrap_or(0);
        if v.asset.size > 0
            && let Some(dk) = crate::sysinfo::disk_of(&dir)
        {
            let need = (v.asset.size as f64 * 1.1) as u64 + old;
            let free = (dk.free_gb * 1_073_741_824.0) as u64;
            if free < need {
                self.status = format!(
                    "{} 盘剩余 {:.0} MB，这次下载约需 {:.0} MB{}，空间不足，未改动任何文件",
                    dk.letter,
                    free as f64 / 1048576.0,
                    need as f64 / 1048576.0,
                    if old > 0 {
                        format!("（含旧版备份 {:.0} MB）", old as f64 / 1048576.0)
                    } else {
                        String::new()
                    }
                );
                crate::log::warn(format!(
                    "其他版本下载被拒绝（空间不足）：{pkg_id} {}",
                    v.asset.name
                ));
                return;
            }
        }

        // v1.31：同名文件已存在 → 先挪进 `.versions/<时间戳>/`，与自动更新同一口径，
        // 不再静默覆盖（以前重复点同一个版本会把上一个直接盖掉，没有任何留痕）。
        let mut backup = None;
        if old > 0 {
            let stamp = model::now_local_iso().replace([':', '+'], "-");
            let bdir = base.join(".versions").join(&stamp);
            match std::fs::create_dir_all(&bdir) {
                Ok(()) => {
                    let b = bdir.join(&v.asset.name);
                    match std::fs::rename(&dest, &b) {
                        Ok(()) => {
                            backup = Some(b);
                            crate::log::info(format!(
                                "其他版本覆盖前备份：{} → {}",
                                v.asset.name,
                                bdir.display()
                            ));
                        }
                        Err(e) => {
                            self.status = format!("旧版备份失败（文件被占用？）：{e}");
                            return;
                        }
                    }
                }
                Err(e) => {
                    self.status = format!("创建备份目录失败：{e}");
                    return;
                }
            }
        }

        let archive = v.form.keep_archive();
        let name = v.asset.name.clone();
        if self.running_n() < self.max_dl() {
            self.spawn_var_dl(
                pkg_id,
                v.asset.name.clone(),
                dir,
                archive,
                backup,
                v.asset.clone(),
                false,
            );
            self.status = format!(
                "开始下载 {}（{}）",
                v.asset.name,
                crate::variants::human_size(v.asset.size)
            );
        } else {
            self.pend.push_back(Pend::Var {
                pkg_id,
                name: name.clone(),
                dir,
                archive,
                backup,
                asset: v.asset.clone(),
            });
            self.status = format!("已排队：下载 {name}（有空位就自动开始）");
            self.show_dl = true;
            crate::log::info(format!("版本下载排队：{name}（待办 {}）", self.pend.len()));
        }
    }

    /// v1.39：真正起"其他版本"下载线程。新建与断点续传共用这一份。
    ///
    /// `resumed` 只影响提示文案与进度初值——磁盘上的分片才是决定性因素。
    #[allow(clippy::too_many_arguments)]
    fn spawn_var_dl(
        &mut self,
        pkg_id: String,
        name: String,
        dir: PathBuf,
        archive: bool,
        backup: Option<PathBuf>,
        asset: crate::fetch::Asset,
        resumed: bool,
    ) {
        let total = asset.size;
        let dest = dir.join(&name);
        let live = std::sync::Arc::new(ghimport::Live::new());
        // 续传时把进度直接顶到已有字节数，进度条不会先归零再跳回来
        let have = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        live.set(
            ghimport::Phase::Download,
            if resumed { have } else { 0 },
            total,
            if resumed {
                format!(
                    "断点续传 {}（已下 {:.1} MB）",
                    name,
                    have as f64 / 1048576.0
                )
            } else {
                format!("准备下载 {name}")
            },
        );
        // 续传记录（起线程之前落盘，见 `start_gh_import` 的同款说明）
        let journal = resume::Task::Variant {
            pkg_id: pkg_id.clone(),
            name: name.clone(),
            dir: rel_to_root(&self.root, &dir),
            asset: resume::AssetRef::of(&asset),
            backup: backup.as_ref().map(|b| rel_to_root(&self.root, b)),
        };
        if let Err(e) = resume::save(&self.root, &journal) {
            crate::log::warn(format!("写续传记录失败（本次下载不可续传）：{e}"));
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let root = self.root.clone();
        let mirrors = self.prefs.mirrors.clone();
        let asset2 = asset.clone();
        let out = dest.clone();
        let live2 = live.clone();
        let bak2 = backup.clone();
        std::thread::spawn(move || {
            let token = crate::cred::load_token(&root);
            let max = 4u64 << 30;
            let r = crate::fetch::download_progress(
                &asset2,
                &out,
                token.as_deref(),
                max,
                120_000,
                &mirrors,
                crate::net::Halt::new(&live2.pause, &live2.cancel),
                &mut |n, hint| {
                    live2.set(ghimport::Phase::Download, n, total, hint);
                },
            );
            let res = match r {
                Ok(crate::fetch::Downloaded::Done(_)) => Ok(out),
                // v1.42：暂停 → 分片留着、别动备份，主线程把它标成"已暂停"
                Ok(crate::fetch::Downloaded::Paused(n)) => {
                    live2.set(
                        ghimport::Phase::Paused,
                        n,
                        total,
                        "已暂停（分片已保留，继续时从断点接着下）",
                    );
                    Err(crate::fetch::PAUSED.to_string())
                }
                Err(e) => {
                    let _ = std::fs::remove_file(&out);
                    // 下载失败时把备份送回原位，别让用户既没新版也没旧版
                    if let Some(b) = &bak2 {
                        let _ = std::fs::rename(b, &out);
                    }
                    Err(e)
                }
            };
            let _ = tx.send(res);
        });
        let id = self.next_task_id();
        self.var.push(VarJob {
            id,
            pkg_id,
            name,
            dir,
            archive,
            backup,
            live,
            rx,
            t0: Instant::now(),
            prev: (Instant::now(), 0),
            speed: 0.0,
            done: None,
            journal: Some(journal),
            paused: false,
            asset,
        });
        self.show_dl = true;
    }

    /// v1.39：把一条"其他版本"续传记录接回下载线程。
    ///
    /// 不复用 [`Self::start_var_dl`]：那条路会重做空间校验和旧文件备份，
    /// 而上一次运行这两步早就做完了（备份已经躺在 `.versions/` 里），
    /// 再做一遍会把"半截文件"当成旧版备份挪走，续传就断了。
    fn resume_var_task(
        &mut self,
        pkg_id: String,
        name: String,
        dir: PathBuf,
        asset: crate::fetch::Asset,
        backup: Option<PathBuf>,
    ) {
        if let Err(e) = std::fs::create_dir_all(&dir) {
            self.status = format!("续传建目录失败：{e}");
            return;
        }
        let archive = crate::variants::form_of(&name, asset.size).keep_archive();
        self.spawn_var_dl(pkg_id, name.clone(), dir, archive, backup, asset, true);
        self.status = format!("断点续传：{name}");
        crate::log::info(format!("断点续传其他版本下载：{name}"));
    }

    /// v1.39：启动时扫一遍 `data/resume/`，把上次没下完的活儿接着干。
    ///
    /// 只在"记录还在"时触发——正常结束的任务都会把记录删掉，所以这里看到的
    /// 一定是"程序被直接关掉 / 关机"留下的。同类任务最多接一条（一键导入、其他版本
    /// 各自同一时刻只跑一个），多出来的记录清掉并在日志里说明，避免越囤越多。
    fn resume_pending(&mut self, ctx: &egui::Context) {
        let tasks = resume::scan(&self.root);
        if tasks.is_empty() {
            return;
        }
        if self.readonly {
            crate::log::warn(format!(
                "只读模式：{} 条未完成下载保持挂起（不自动续传）",
                tasks.len()
            ));
            return;
        }
        type VarTask = (String, String, String, resume::AssetRef, Option<String>);
        // v1.55：一键导入允许同一仓库的多个资产各续一条，所以这里是列表不是 Option
        let mut gh: Vec<GhQueued> = Vec::new();
        // v1.60：网络孤版（第三方直链）的续传队列
        let mut nets: Vec<(String, String)> = Vec::new();
        let mut var: Option<VarTask> = None;
        let mut upd: Vec<String> = Vec::new();
        for t in tasks {
            match &t {
                resume::Task::GhImport {
                    repo,
                    cat,
                    asset,
                    suffix,
                } => {
                    // v1.60：网络孤版也借用这条记录（repo 里存整条地址），恢复时按地址重拉
                    if crate::netpkg::looks_like_file(repo) {
                        nets.push((repo.clone(), cat.clone()));
                        continue;
                    }
                    let dup = gh.iter().any(|g| g.repo == *repo && g.asset == *asset);
                    if dup {
                        crate::log::info(format!("同类任务已在续传，忽略：{}", t.label()));
                        resume::clear(&self.root, &t);
                    } else {
                        gh.push(GhQueued {
                            repo: repo.clone(),
                            cat: cat.clone(),
                            asset: asset.clone(),
                            suffix: suffix.clone(),
                        });
                    }
                }
                resume::Task::Variant {
                    pkg_id,
                    name,
                    dir,
                    asset,
                    backup,
                } => {
                    if var.is_none() {
                        var = Some((
                            pkg_id.clone(),
                            name.clone(),
                            dir.clone(),
                            asset.clone(),
                            backup.clone(),
                        ));
                    } else {
                        crate::log::info(format!("同类任务已在续传，忽略：{}", t.label()));
                        resume::clear(&self.root, &t);
                    }
                }
                resume::Task::Update { pkg_id, .. } => {
                    if !upd.contains(pkg_id) {
                        upd.push(pkg_id.clone());
                    }
                }
            }
        }

        let mut done: Vec<String> = Vec::new();
        for q in gh {
            let url = format!("https://github.com/{}", q.repo);
            let label = q.repo.clone();
            if self.start_gh_import_asset(ctx, &url, q.cat, q.asset, q.suffix) {
                done.push(format!("导入 {label}"));
            }
        }
        for (url, cat) in nets.clone() {
            let label = crate::netpkg::guess_name(&url);
            if self.start_net_import(ctx, &url, &cat) {
                done.push(format!("拉取 {label}"));
            }
        }
        if let Some((pkg_id, name, dir, asset, backup)) = var {
            if self.catalog.packages.iter().any(|p| p.id == pkg_id) {
                let d = self.root.join(&dir);
                let b = backup.map(|s| self.root.join(s));
                self.resume_var_task(pkg_id, name.clone(), d, asset.to_asset(), b);
                done.push(format!("下载 {name}"));
            } else {
                // 包在中断期间被删了：别把文件下到一个没人认领的目录里
                crate::log::warn(format!("续传跳过 {pkg_id}：清单里已经没有这个包"));
                resume::clear(
                    &self.root,
                    &resume::Task::Variant {
                        pkg_id,
                        name,
                        dir,
                        asset,
                        backup,
                    },
                );
            }
        }
        let upd: Vec<String> = upd
            .into_iter()
            .filter(|id| self.catalog.packages.iter().any(|p| &p.id == id))
            .collect();
        if !upd.is_empty() {
            let ids = upd.clone();
            self.start_apply(ctx, ids, 512 << 20, true);
            done.push(format!("更新 {} 个包", upd.len()));
        }

        if !done.is_empty() {
            let what = done.join("、");
            self.status = format!("检测到未完成下载，已自动续传：{what}");
            self.toast = Some(("已自动续传未完成的下载".to_string(), Instant::now()));
            self.show_dl = true;
            crate::log::info(format!("启动续传：{what}"));
        }
    }

    /// 收"其他版本"下载结果 + 平滑测速
    fn poll_var_dl(&mut self, ctx: &egui::Context) {
        if self.var.is_empty() {
            return;
        }
        let mut ready: Vec<(usize, Result<PathBuf, String>)> = Vec::new();
        for i in 0..self.var.len() {
            let j = &mut self.var[i];
            // v1.42：暂停中的任务线程已经退出，不再去收结果
            if j.paused || j.done.is_some() {
                continue;
            }
            let sn = j.live.snap();
            let dt = j.prev.0.elapsed().as_secs_f64();
            if dt > 0.35 {
                let db = sn.got.saturating_sub(j.prev.1) as f64;
                if db > 0.0 {
                    let inst = db / dt;
                    j.speed = if j.speed <= 0.0 {
                        inst
                    } else {
                        j.speed * 0.6 + inst * 0.4
                    };
                }
                j.prev = (Instant::now(), sn.got);
            }
            if sn.phase.running() {
                ctx.request_repaint_after(Duration::from_millis(120));
            }
            match j.rx.try_recv() {
                Ok(res) => ready.push((i, res)),
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    ready.push((i, Err("下载线程异常退出".to_string())))
                }
            }
        }
        for (i, res) in ready {
            let (name, pkg_id) = (self.var[i].name.clone(), self.var[i].pkg_id.clone());
            // v1.42：暂停——保留分片与记录，卡片挂成"已暂停"
            if res
                .as_ref()
                .err()
                .is_some_and(|e| e == crate::fetch::PAUSED)
            {
                if let Some(j) = self.var.get_mut(i) {
                    j.paused = true;
                    j.speed = 0.0;
                    j.live.set_phase(ghimport::Phase::Paused);
                }
                self.status = format!("已暂停：{name}（点「继续」从断点接着下）");
                self.toast = Some((format!("已暂停 {name}"), Instant::now()));
                crate::log::info(format!("版本下载已暂停：{name}"));
                continue;
            }
            if let Ok(p) = &res {
                self.status = format!(
                    "已保存 {} → {}",
                    name,
                    p.parent()
                        .map(|x| x.display().to_string())
                        .unwrap_or_default()
                );
                self.toast = Some((format!("已保存：{name}"), Instant::now()));
                crate::log::info(format!("其他版本下载完成 {pkg_id}：{}", p.display()));
                // v1.31：变体落盘后重算包真实占用，卡片上的体积不再和磁盘对不上
                self.refresh_pkg_size(&pkg_id);
                // v1.91：变体下载落盘，防抖刷新 apps 总大小
                self.request_apps_total_refresh();
                // v1.47：不保留旧版本的包，覆盖前那份备份没必要留着
                let keep = self
                    .catalog
                    .packages
                    .iter()
                    .find(|x| x.id == pkg_id)
                    .and_then(|x| x.extra.get("keep_old").and_then(|v| v.as_bool()))
                    .unwrap_or(self.prefs.keep_old);
                if !keep && let Some(b) = self.var.get(i).and_then(|j| j.backup.clone()) {
                    let _ = std::fs::remove_file(&b);
                    if let Some(par) = b.parent()
                        && std::fs::read_dir(par)
                            .map(|mut d| d.next().is_none())
                            .unwrap_or(false)
                    {
                        let _ = std::fs::remove_dir(par);
                    }
                }
            } else if let Err(e) = &res {
                self.status = format!("下载失败：{e}");
                crate::log::warn(format!("其他版本下载失败 {pkg_id}：{e}"));
            }
            if let Some(j) = self.var.get_mut(i) {
                j.done = Some(res);
                j.speed = 0.0;
                // v1.39：有结论就销掉续传记录（成功保存 / 下载失败都已处理完）
                if let Some(t) = j.journal.clone() {
                    resume::clear(&self.root, &t);
                }
            }
        }
        ctx.request_repaint();
        self.pump_jobs(ctx);
    }

    /// v1.31：重算这个包的真实占用（包目录 + 各平台兄弟目录），写回 `size_bytes`。
    ///
    /// 以前变体下到 `_macos` 之后 `size_bytes` 还是导入时的老值，卡片上的体积
    /// 和磁盘实际占用越差越多。删除包时兄弟目录会一起进回收站，所以算进来是自洽的。
    fn refresh_pkg_size(&mut self, pkg_id: &str) {
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            return;
        };
        let base = self.pkg_dir(idx);
        let mut total = dir_bytes(&base);
        for p in variant_dirs(&base) {
            total += dir_bytes(&p);
        }
        if total == 0 {
            return;
        }
        self.catalog.packages[idx]
            .extra
            .insert("size_bytes".to_string(), serde_json::json!(total));
        if self.readonly || self.shot.is_some() || !self.persist_prefs {
            return;
        }
        if let Err(e) = self.catalog.save(&self.root) {
            crate::log::warn(format!("包体积回写失败 {pkg_id}：{e}"));
        }
    }

    /// 新建笔记：写一个模板并用系统默认程序打开（FR-05.21 不做内置编辑器）
    fn new_note(&mut self, idx: usize) {
        let path = self.note_path(idx);
        if !path.exists() {
            let name = self.catalog.packages[idx].name.clone();
            let tpl = format!(
                "# {name} · 我的笔记\n\n> 这份笔记只在你自己的 U 盘里，不会被源更新覆盖。\n\n- 安装/配置要点：\n- 注意事项：\n"
            );
            if let Err(e) = std::fs::write(&path, tpl) {
                self.status = format!("创建笔记失败：{e}");
                return;
            }
        }
        match crate::shell::open_path(&path) {
            Ok(()) => self.status = format!("已用系统程序打开 {}", path.display()),
            Err(e) => self.status = format!("打开笔记失败：{e}"),
        }
        let note = self.read_note(idx);
        if let Some(d) = self.detail.as_mut() {
            d.note = note;
        }
    }

    fn detail_body(&mut self, ui: &mut egui::Ui) {
        let Some(d0) = self.detail.as_ref() else {
            return;
        };
        let pkg_id = d0.pkg_id.clone();
        let Some(idx) = self.catalog.packages.iter().position(|p| p.id == pkg_id) else {
            self.detail = None;
            return;
        };
        let pkg = self.catalog.packages[idx].clone();
        let base = self.pkg_dir(idx);
        let cat_name = self
            .catalog
            .categories
            .iter()
            .find(|c| c.id == pkg.category_id)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| pkg.category_id.clone());
        let p = theme::pal(ui);
        // v1.43：包绑定的 GitHub 仓库，meta 行的 ★ 和下面的「来源页」按钮共用
        let repo = pkg
            .extra
            .get("package_source")
            .and_then(|v| v.get("repo"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        // v1.93：第三方直链包没有 repo，「来源页」改打开 package_source.url（仅 http/https）
        let src_url = pkg
            .extra
            .get("package_source")
            .and_then(|v| v.get("url"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let src_page = if !repo.is_empty() {
            Some(format!("https://github.com/{repo}"))
        } else if src_url.starts_with("http://") || src_url.starts_with("https://") {
            Some(src_url.clone())
        } else {
            None
        };
        // v1.88：这个包有没有 GitHub 上游——「简介」能不能从仓库「关于」取，就看它
        let has_upstream = !pkg_asset_rules(&pkg).is_empty();

        let mut close = false;
        let mut start_prog: Option<usize> = None;
        let mut want_l2 = false;
        let mut reload_l2 = false;
        // v1.38：说明区的「继续查看 / 收起」，渲染完再动 self
        let mut l2_act: Option<L2Act> = None;
        // v1.47：收起后再展开（正文在内存里，不联网）
        let mut unfold_l2 = false;
        let mut make_note = false;
        let mut open_note = false;
        let mut open_dir = false;
        let mut reveal_exe = false;
        let mut open_src: Option<String> = None;
        let mut want_vars = false;
        let mut vars_force = false;
        // v1.49：Loading 超时后点「重新读取」——先把状态打回 Idle（否则 `start_var_list`
        // 开头的 `if matches!(d.vars, Vars::Loading) { return; }` 会把它挡回去）
        let mut vars_retry = false;
        let mut dl_var: Option<crate::variants::Variant> = None;

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(&pkg.name)
                    .size(theme::fs(15.0))
                    .strong()
                    .color(p.text),
            );
            // v1.94.0：详情头部的包级停止升级标记
            if pkg.stop_update() {
                ui.label(
                    egui::RichText::new("已停更")
                        .size(theme::fs(10.5))
                        .strong()
                        .color(p.warn),
                )
                .on_hover_text(STOP_UPDATE_HINT);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if close_x(ui, p, "关闭详情（Esc）").clicked() {
                    close = true;
                }
            });
        });
        // v1.43：meta 行尾巴上挂 ★ 12.4k（只限绑定了 GitHub 仓库的包）
        let star = if repo.is_empty() {
            None
        } else {
            match self.stars.get(&repo) {
                Some((StarsState::Ok(n), _)) => Some((
                    format!("★ {}", fmt_stars(*n)),
                    Some(format!(
                        "GitHub 仓库 {repo} 有 {n} 个 star（缓存 30 分钟，点「来源页」去仓库）"
                    )),
                )),
                Some((StarsState::Loading, _)) => Some((
                    "★ …".to_string(),
                    Some(format!("正在查 {repo} 的 star 数…")),
                )),
                Some((StarsState::Err(e), _)) => {
                    Some(("★ —".to_string(), Some(format!("star 数没查到：{e}"))))
                }
                None => None,
            }
        };
        let meta = format!(
            "{} · {} 个程序 · {}{}",
            cat_name,
            pkg.programs.len(),
            if pkg.version.is_empty() {
                "未标版本".to_string()
            } else {
                pkg.version.clone()
            },
            // FR-05.2b：版本后面紧跟更新时间，别让人再去列表里找那一列（只要年月日）
            match fmt_day(updated_of(&pkg)) {
                s if s == "—" => String::new(),
                s => format!(" · 更新于 {s}"),
            }
        );
        let meta_lbl = ui.label(
            egui::RichText::new(match &star {
                Some((s, _)) => format!("{meta} · {s}"),
                None => meta.clone(),
            })
            .size(theme::fs(10.8))
            .color(p.muted),
        );
        if let Some((_, Some(hint))) = &star {
            meta_lbl.on_hover_text(hint);
        }
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            // v1.37：主动作只给"启动"，其余按重要性分 Ghost / Subtle，
            // 每个按钮前面都有图标——不再是一排看不出差别的白框文字。
            if act_button(
                ui,
                p,
                Some(Icon::Play),
                "启动",
                ActKind::Primary,
                "启动默认程序（列表里 ★ 那个）",
            )
            .clicked()
            {
                start_prog = Some(pkg.programs.iter().position(|x| x.default).unwrap_or(0));
            }
            if act_button(
                ui,
                p,
                Some(Icon::Folder),
                "打开目录",
                ActKind::Tonal,
                "在资源管理器打开这个包的目录",
            )
            .clicked()
            {
                open_dir = true;
            }
            if act_button(
                ui,
                p,
                Some(Icon::Target),
                "定位程序",
                ActKind::Tonal,
                "在资源管理器里选中默认 exe",
            )
            .clicked()
            {
                reveal_exe = true;
            }
            if src_page.is_some()
                && act_button(
                    ui,
                    p,
                    Some(Icon::Link),
                    "来源页",
                    ActKind::Tonal,
                    if repo.is_empty() {
                        "用默认浏览器打开第三方直链地址"
                    } else {
                        "用默认浏览器打开这个包的 GitHub 仓库"
                    },
                )
                .clicked()
            {
                open_src = src_page.clone();
            }
            if pkg.programs.len() > 1
                && act_button(
                    ui,
                    p,
                    Some(Icon::Chevron),
                    &format!("看 {} 个程序", pkg.programs.len()),
                    ActKind::Link,
                    "跳到下面的程序列表",
                )
                .clicked()
            {
                // 只是滚动提示：把滚动粗略带到底部
                ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
            }
        });
        // 动作反馈：按钮行下方显示 3 秒。
        // 「打开目录 / 定位程序 / 来源页」点完界面自身没有任何变化（变化在别的窗口里），
        // 只写底部状态栏等于没反馈，这里给一条就地提示。
        if let Some((msg, at)) = self.toast.clone() {
            if at.elapsed().as_secs_f32() < 3.0 {
                ui.add_space(3.0);
                ui.label(
                    egui::RichText::new(msg)
                        .size(theme::fs(10.8))
                        .color(p.accent_dark),
                );
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(250));
            } else {
                self.toast = None;
            }
        }
        ui.add_space(6.0);
        ui.separator();

        // v1.38：浮动「收起说明」要贴着内容区右下角，先把滚动区域记下来
        let scroll_rect = ui.available_rect_before_wrap();
        // 说明已展开（且没被收起）时才需要那个浮动按钮；同时在内容尾部留出它的高度，
        // 免得滚到最底下时最后几行被按钮压住。
        // v1.47：不再要求"超过 300 行"——短文档展开后同样要能一键收起。
        let l2_fold = self
            .detail
            .as_ref()
            .map(|d| matches!(d.l2, L2::Ok(..)) && !d.l2_hidden)
            .unwrap_or(false);

        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .id_salt("detail_scroll")
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                // v1.38：收起说明后跳回顶部（说明开头就在简介下面）
                if std::mem::take(&mut self.doc_scroll_top) {
                    ui.scroll_to_cursor(Some(egui::Align::TOP));
                }
                // ---- L1 简介（v1.88：正文来自 GitHub 仓库的「关于」，可手动同步）
                let mut want_desc = false;
                let syncing = self.desc_sync.is_some();
                ui.horizontal(|ui| {
                    section(ui, p, "简介");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Refresh),
                            if syncing { "同步中…" } else { "同步简介" },
                            ActKind::Link,
                            "从 GitHub 重新读这个项目的「关于」文字，覆盖本地简介",
                        )
                        .clicked()
                        {
                            want_desc = true;
                        }
                    });
                });
                if want_desc {
                    self.desc_want_one = Some(pkg.id.clone());
                }
                if pkg.description.trim().is_empty() {
                    ui.label(
                        egui::RichText::new("（没有简介）")
                            .size(theme::fs(11.5))
                            .color(p.muted),
                    );
                    if has_upstream {
                        ui.label(
                            egui::RichText::new("点右上「同步简介」从 GitHub 读取项目「关于」")
                                .size(theme::fs(10.8))
                                .color(p.muted),
                        );
                    }
                } else {
                    ui.label(
                        egui::RichText::new(pkg.description.trim())
                            .size(theme::fs(11.8))
                            .color(p.text2),
                    );
                    // 占位简介（导入时留下的）再加一句提示，告诉用户这里本该是项目自述
                    if has_upstream && desc_is_placeholder(&pkg.description) {
                        ui.label(
                            egui::RichText::new("（这条是导入时自动填的，点右上「同步简介」换成 GitHub 项目自述）")
                                .size(theme::fs(10.5))
                                .color(p.muted),
                        );
                    }
                }
                ui.add_space(8.0);

                // ---- L2 完整说明
                ui.horizontal(|ui| {
                    section(ui, p, "完整说明");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Refresh),
                            "刷新",
                            ActKind::Link,
                            "重新从上游拉取（忽略本地那份）",
                        )
                        .clicked()
                        {
                            reload_l2 = true;
                        }
                    });
                });
                let Some(d) = self.detail.as_ref() else { return };
                match &d.l2 {
                    L2::Idle => {
                        if d.l2_local {
                            ui.label(
                                egui::RichText::new(
                                    "本地已存一份说明，打开很快；联网时会补充上游最新内容",
                                )
                                .size(theme::fs(10.3))
                                .color(p.muted),
                            );
                            ui.add_space(2.0);
                        }
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Doc),
                            "展开完整说明",
                            ActKind::Link,
                            "联网且网速快：直接从 GitHub 拉最新的 README（优先中文版）；\
                             断网或网速慢：立刻用本地那份。\
                             拉到的说明存在 <软件目录>\\_udisk-readme.md，之后拔盘也有。",
                        )
                        .clicked()
                        {
                            want_l2 = true;
                        }
                    }
                    L2::Loading => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new("加载中…")
                                    .size(theme::fs(11.5))
                                    .color(p.muted),
                            );
                        });
                    }
                    L2::Ok(text, from) => {
                        // v1.47：收起后回到"只有简介 + 一个展开按钮"的折叠态，正文仍留在内存
                        if d.l2_hidden {
                            ui.label(
                                egui::RichText::new(format!("{from}（已收起，点开立刻展开，不联网）"))
                                    .size(theme::fs(10.3))
                                    .color(p.muted),
                            );
                            ui.add_space(2.0);
                            if act_button(
                                ui,
                                p,
                                Some(Icon::Doc),
                                "展开完整说明",
                                ActKind::Link,
                                "正文还在内存里，不用再联网拉一次",
                            )
                            .clicked()
                            {
                                unfold_l2 = true;
                            }
                        } else {
                        ui.label(
                            egui::RichText::new(from)
                                .size(theme::fs(10.3))
                                .color(p.muted),
                        );
                        if let Some(n) = &d.l2_note {
                            ui.label(
                                egui::RichText::new(n)
                                    .size(theme::fs(10.3))
                                    .color(p.warn),
                            );
                        }
                        ui.add_space(2.0);
                        // v1.35：先画前 N 行，超长文档按需展开——几千行全量排版会让抽屉滚动掉帧
                        // v1.38：改成"继续查看"分页补行，一次 400 行；不再一点就把整份画出来
                        // v1.84：分页结果按 (包 id, 正文序号, 显示行数) 缓存，不再每帧
                        //        扫全文 + 拼一份 40 KB 字符串（正文没换就直接复用）
                        let hit = matches!(
                            &self.l2_page,
                            Some((pid, s, ser, _, _))
                                if pid == &d.pkg_id && *ser == d.l2_serial && *s == d.l2_shown
                        );
                        let total;
                        let body: &str;
                        if hit {
                            let (_, _, _, t, b) = self.l2_page.as_ref().unwrap();
                            total = *t;
                            body = b.as_str();
                        } else {
                            let t = text.lines().count();
                            let shown = d.l2_shown.min(t);
                            let cut: String =
                                text.lines().take(shown).collect::<Vec<_>>().join("\n");
                            self.l2_page =
                                Some((d.pkg_id.clone(), d.l2_shown, d.l2_serial, t, cut));
                            let (_, _, _, t, b) = self.l2_page.as_ref().unwrap();
                            total = *t;
                            body = b.as_str();
                        }
                        let shown = d.l2_shown.min(total);
                        crate::md::render(ui, body, &base);
                        if total > L2_PREVIEW_LINES {
                            ui.add_space(4.0);
                            if shown < total {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "已显示 {shown} / {total} 行，点一次再多 {L2_MORE_LINES} 行"
                                    ))
                                    .size(theme::fs(10.0))
                                    .color(p.muted),
                                );
                                if act_button(
                                    ui,
                                    p,
                                    Some(Icon::Chevron),
                                    &format!("继续查看（还有 {} 行）", total - shown),
                                    ActKind::Link,
                                    "这份说明已完整存在本地，继续加载不会再联网",
                                )
                                .clicked()
                                {
                                    l2_act = Some(L2Act::More);
                                }
                            } else if act_button(
                                ui,
                                p,
                                Some(Icon::Chevron),
                                "收起（只看开头）",
                                ActKind::Link,
                                "折回前 300 行，并跳回说明开头",
                            )
                            .clicked()
                            {
                                l2_act = Some(L2Act::Collapse);
                            }
                        }
                        }
                    }
                    L2::Err(e) => {
                        ui.label(
                            egui::RichText::new(e)
                                .size(theme::fs(11.3))
                                .color(p.warn),
                        );
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Refresh),
                            "重试",
                            ActKind::Tonal,
                            "再拉一次",
                        )
                        .clicked()
                        {
                            want_l2 = true;
                        }
                    }
                }
                ui.add_space(8.0);

                // ---- L3 我的笔记
                ui.horizontal(|ui| {
                    section(ui, p, "我的笔记");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Link),
                            "用系统程序打开",
                            ActKind::Link,
                            "用记事本等默认程序打开 _udisk.md",
                        )
                        .clicked()
                        {
                            open_note = true;
                        }
                    });
                });
                match &d.note {
                    Note::Missing => {
                        ui.label(
                            egui::RichText::new("还没有笔记。笔记存在软件目录的 _udisk.md 里，跟着 U 盘走，不会被更新覆盖。")
                                .size(theme::fs(11.3))
                                .color(p.muted),
                        );
                        if act_button(
                            ui,
                            p,
                            Some(Icon::Note),
                            "新建笔记",
                            ActKind::Tonal,
                            "写入一小段模板并用系统程序打开",
                        )
                        .clicked()
                        {
                            make_note = true;
                        }
                    }
                    Note::Ok(text) => crate::md::render(ui, text, &base),
                    Note::Err(e) => {
                        ui.label(
                            egui::RichText::new(e)
                                .size(theme::fs(11.3))
                                .color(p.warn),
                        );
                    }
                }
                ui.add_space(8.0);

                // ---- 程序列表（FR-06.2 / FR-06.3 的入口也在这里）
                section(ui, p, &format!("程序（{}）", pkg.programs.len()));
                if pkg.programs.is_empty() {
                    ui.label(
                        egui::RichText::new("这个包里还没有登记程序，把 exe 拖到窗口上即可")
                            .size(theme::fs(11.3))
                            .color(p.muted),
                    );
                }
                for (i, prog) in pkg.programs.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        if prog.default {
                            ui.label(
                                egui::RichText::new("★")
                                    .size(theme::fs(10.5))
                                    .color(p.accent),
                            )
                            .on_hover_text("默认程序：双击卡片启动的就是它");
                        }
                        let name = ui.add(
                            egui::Label::new(
                                egui::RichText::new(&prog.name)
                                    .size(theme::fs(11.8))
                                    .color(p.text2),
                            )
                            .sense(egui::Sense::click()),
                        );
                        if name.on_hover_text("点击启动这个程序").clicked() {
                            start_prog = Some(i);
                        }
                        chip(ui, source_label(prog), p.text2, p.line);
                        if prog.run_as_admin {
                            chip(ui, "管理员", p.accent_dark, p.accent_weak);
                        }
                    });
                }
                ui.add_space(6.0);

                // ---- v1.30 其他版本 / 其他平台（FR-08.17）
                ui.horizontal(|ui| {
                    section(ui, p, "其他版本 / 其他平台");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if matches!(d.vars, Vars::Ok(_))
                            && act_button(
                                ui,
                                p,
                                Some(Icon::Refresh),
                                "刷新",
                                ActKind::Link,
                                "忽略会话缓存，重新读取上游 release 资产清单",
                            )
                            .clicked()
                        {
                            want_vars = true;
                            vars_force = true;
                        }
                    });
                });
                let has_repo = pkg
                    .extra
                    .get("package_source")
                    .and_then(|v| v.get("repo"))
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                if !has_repo {
                    ui.label(
                        egui::RichText::new(
                            "这个包不是 GitHub 来源（手工 / 官网直链），没有可切换的上游版本。",
                        )
                        .size(theme::fs(11.3))
                        .color(p.muted),
                    );
                } else {
                    match &d.vars {
                        Vars::Idle => {
                            ui.label(
                                egui::RichText::new(
                                    "默认只装 Windows x64（优先安装版）。这里可以再取便携版、macOS、Linux、Android 等其它版本。",
                                )
                                .size(theme::fs(11.2))
                                .color(p.text2),
                            );
                            ui.add_space(2.0);
                            if act_button(
                                ui,
                                p,
                                Some(Icon::Refresh),
                                "获取版本列表",
                                ActKind::Tonal,
                                "只查上游 release 的资产清单，不下任何文件（需要联网）",
                            )
                            .clicked()
                            {
                                want_vars = true;
                            }
                        }
                        Vars::Loading => {
                            // v1.49：弱网下这里可能一挂十几秒，原来只有转圈 + "读取中…"，
                            // 用户只能干等、也没法重来。现在显示已等秒数，8 秒起提示"网络慢或限流"，
                            // 15 秒起给一个「重新读取」（先把状态打回 Idle 再排一次请求）。
                            let waited = d
                                .vars_t0
                                .map(|t| t.elapsed().as_secs())
                                .unwrap_or_default();
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0 * theme::scale();
                                ui.spinner();
                                ui.label(
                                    egui::RichText::new(format!("读取中… {waited} 秒"))
                                        .size(theme::fs(11.5))
                                        .color(p.muted),
                                );
                            });
                            if waited >= 8 {
                                ui.label(
                                    egui::RichText::new(
                                        "网络有点慢，或 GitHub API 在限流（匿名每小时 60 次）；\
                                         实在等不到就点下面重新读取",
                                    )
                                    .size(theme::fs(10.8))
                                    .color(p.muted),
                                );
                            }
                            if waited >= 15
                                && act_button(
                                    ui,
                                    p,
                                    Some(Icon::Refresh),
                                    "重新读取",
                                    ActKind::Tonal,
                                    "放弃这次请求，重新拉一次上游资产清单",
                                )
                                .clicked()
                            {
                                vars_retry = true;
                            }
                        }
                        Vars::Err(e) => {
                            ui.label(
                                egui::RichText::new(e).size(theme::fs(11.2)).color(p.warn),
                            );
                            if act_button(
                                ui,
                                p,
                                Some(Icon::Refresh),
                                "重试",
                                ActKind::Tonal,
                                "再读一次上游资产清单",
                            )
                            .clicked()
                            {
                                want_vars = true;
                            }
                        }
                        Vars::Ok(list) => {
                            if list.is_empty() {
                                ui.label(
                                    egui::RichText::new("上游这个 release 没有可下载的文件")
                                        .size(theme::fs(11.3))
                                        .color(p.muted),
                                );
                            }
                            // v1.37：一条版本 = 一张小卡（平台角标 + 文件名 + 说明 + 下载按钮），
                            // 竖排列表比原来"文件名 … 一行小字 … 无框文字按钮"更好扫读
                            for v in list {
                                let dest = crate::variants::dir_for(&base, v.platform, v.arch);
                                let dest_name = dest
                                    .file_name()
                                    .map(|s| s.to_string_lossy().to_string())
                                    .unwrap_or_default();
                                egui::Frame::new()
                                    .fill(p.inner)
                                    .corner_radius(egui::CornerRadius::same(9))
                                    .inner_margin(egui::Margin::symmetric(9, 7))
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            // 平台角标：Windows 用强调色，其它平台中性色
                                            let (pfg, pbg) = if v.platform
                                                == crate::variants::Platform::Win
                                            {
                                                (p.accent_dark, p.accent_weak)
                                            } else {
                                                (p.text2, p.line)
                                            };
                                            chip(ui, v.platform.label(), pfg, pbg);
                                            let arch = v.arch.label();
                                            if !arch.is_empty() {
                                                chip(ui, arch, p.text2, p.line);
                                            }
                                            chip(ui, v.form.label(), p.text2, p.line);
                                            ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::Center),
                                                |ui| {
                                                    if act_button(
                                                        ui,
                                                        p,
                                                        Some(Icon::Download),
                                                        "下载",
                                                        ActKind::Tonal,
                                                        &format!(
                                                            "保存到 {}（{}）",
                                                            dest_name,
                                                            if v.form.keep_archive() {
                                                                "原样保存不解压"
                                                            } else {
                                                                "单文件，直接可跑"
                                                            }
                                                        ),
                                                    )
                                                    .clicked()
                                                    {
                                                        dl_var = Some(v.clone());
                                                    }
                                                },
                                            );
                                        });
                                        ui.add_space(3.0);
                                        let nm = fit(
                                            &v.asset.name,
                                            ui.available_width() - 8.0,
                                            theme::fs(10.8),
                                        );
                                        ui.label(
                                            egui::RichText::new(&nm)
                                                .size(theme::fs(10.8))
                                                .color(p.text2),
                                        )
                                        .on_hover_text(format!("{} · {}", v.brief(), v.asset.name));
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{} · 落在 {}",
                                                crate::variants::human_size(v.asset.size),
                                                dest_name
                                            ))
                                            .size(theme::fs(9.8))
                                            .color(p.muted),
                                        );
                                    });
                                ui.add_space(4.0);
                            }
                        }
                    }
                }
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("目录：{}", base.display()))
                        .size(theme::fs(10.0))
                        .color(p.muted),
                );
                if l2_fold {
                    ui.add_space(32.0);
                }
            });

        // v1.38：说明已经展开时，右下角压一个固定不动的「收起说明」。
        // 内容一长，"收起"按钮就跟着滚到几千行之外了——那不叫能收起。
        // 这里用悬浮层（`Order::Foreground`）画在滚动区之上，不参与滚动。
        if l2_fold {
            let s = theme::scale();
            egui::Area::new(egui::Id::unique("detail_l2_fold"))
                .order(egui::Order::Foreground)
                .fixed_pos(scroll_rect.right_bottom() - egui::vec2(10.0 * s, 10.0 * s))
                .pivot(egui::Align2::RIGHT_BOTTOM)
                .show(ui.ctx(), |ui| {
                    egui::Frame::new()
                        .fill(p.card)
                        .stroke(egui::Stroke::new(1.0, p.line))
                        .corner_radius(egui::CornerRadius::same((10.0 * s) as u8))
                        .inner_margin(egui::Margin::symmetric((3.0 * s) as i8, (3.0 * s) as i8))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 3],
                            blur: 10,
                            spread: 0,
                            color: egui::Color32::from_black_alpha(if p.dark { 130 } else { 40 }),
                        })
                        .show(ui, |ui| {
                            if act_button(
                                ui,
                                p,
                                Some(Icon::Chevron),
                                "收起说明",
                                ActKind::Primary,
                                "折回前 300 行，并跳回说明开头",
                            )
                            .clicked()
                            {
                                l2_act = Some(L2Act::Collapse);
                            }
                        });
                });
        }

        // ---- 动作（渲染完成后再动 self，避免借用冲突）
        if close {
            self.detail = None;
            let w = self.detail_width;
            self.prefs
                .extra
                .insert("detail_width".to_string(), serde_json::json!(w));
            let _ = self.prefs.save(&self.root);
        }
        if vars_retry {
            if let Some(d) = self.detail.as_mut() {
                d.vars = Vars::Idle;
                d.vars_t0 = None;
            }
            self.start_var_list(true);
        }
        if want_vars {
            self.start_var_list(vars_force);
        }
        if let Some(v) = dl_var {
            self.start_var_dl(v);
        }
        if open_dir {
            self.open_pkg_dir(idx);
        }
        if reveal_exe {
            let i = pkg.programs.iter().position(|x| x.default).unwrap_or(0);
            if let Some(prog) = pkg.programs.get(i) {
                let path = base.join(prog.exe.trim_start_matches("./"));
                crate::log::info(format!("定位程序：{} → {}", prog.exe, path.display()));
                match crate::shell::reveal(&path) {
                    Ok(()) => {
                        self.status = format!("已定位 {}", prog.exe);
                        self.toast = Some((
                            format!("已在资源管理器选中 {}", prog.exe),
                            std::time::Instant::now(),
                        ));
                    }
                    Err(e) => {
                        crate::log::warn(format!("定位程序失败：{e}"));
                        self.status = e.clone();
                        self.toast = Some((e, std::time::Instant::now()));
                    }
                }
            } else {
                self.status = "这个包里还没有登记程序".to_string();
                self.toast = Some((self.status.clone(), std::time::Instant::now()));
            }
        }
        if let Some(url) = open_src {
            match crate::shell::open_url(&url) {
                Ok(()) => {
                    self.status = format!("已用浏览器打开 {url}");
                    self.toast = Some((
                        "已用默认浏览器打开来源页".to_string(),
                        std::time::Instant::now(),
                    ));
                }
                Err(e) => {
                    crate::log::warn(format!("打开来源页失败：{e}"));
                    self.status = e.clone();
                    self.toast = Some((e, std::time::Instant::now()));
                }
            }
        }
        if let Some(i) = start_prog
            && i < pkg.programs.len()
        {
            self.launch_program(idx, i);
        }
        if make_note {
            self.new_note(idx);
        }
        if open_note {
            let path = self.note_path(idx);
            match crate::shell::open_path(&path) {
                Ok(()) => self.status = format!("已打开 {}", path.display()),
                Err(e) => self.status = format!("{e}（还没有笔记的话先点「新建笔记」）"),
            }
        }
        // v1.38：分页 / 收起。收起时顺手把详情滚回顶部——说明折回首屏之后，
        // 用户视线还停在底下的"我的笔记 / 其他版本"会莫名其妙。
        if let Some(a) = l2_act {
            if let Some(d) = self.detail.as_mut() {
                match a {
                    L2Act::More => d.l2_shown = d.l2_shown.saturating_add(L2_MORE_LINES),
                    // v1.47：收起 = 真的折回折叠态（正文留在内存，再展开不联网）
                    L2Act::Collapse => {
                        d.l2_hidden = true;
                        d.l2_shown = L2_PREVIEW_LINES;
                    }
                }
            }
            if a == L2Act::Collapse {
                self.doc_scroll_top = true;
            }
        }
        // v1.47：收起后再展开——正文已在 `l2` 里，直接放出来
        if unfold_l2 && let Some(d) = self.detail.as_mut() {
            d.l2_hidden = false;
            self.doc_scroll_top = true;
        }
        if reload_l2 || want_l2 {
            self.load_l2();
        }
    }

    // ------------------------------------------------------------ 程序自更新（v1.56）

    /// 开一次自检：后台查本仓库最新 release，回来和本机版本比。
    fn begin_self_check(&mut self, ctx: &egui::Context) {
        let st = self.selfup.get_or_insert_with(SelfUp::default);
        if st.checking {
            return;
        }
        st.checking = true;
        st.err.clear();
        let root = self.root.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.selfup_rx = Some(rx);
        std::thread::spawn(move || {
            let token = crate::cred::load_token(&root);
            let _ = tx.send(crate::selfup::check(token.as_deref()));
        });
        ctx.request_repaint();
    }

    /// 收自检结果（每帧调）。
    fn poll_self_check(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.selfup_rx else { return };
        match rx.try_recv() {
            Ok(r) => {
                self.selfup_rx = None;
                let st = self.selfup.get_or_insert_with(SelfUp::default);
                st.checking = false;
                match r {
                    Ok(info) => {
                        self.status = if info.newer {
                            format!(
                                "发现新版本 {}（本机 v{}）",
                                info.version,
                                crate::selfup::VERSION
                            )
                        } else {
                            format!(
                                "已是最新：本机 v{} · 线上 {}",
                                crate::selfup::VERSION,
                                info.version
                            )
                        };
                        st.info = Some(info);
                    }
                    Err(e) => {
                        st.err = e.clone();
                        self.status = format!("检查新版本失败：{}", first_line(&e));
                    }
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.selfup_rx = None,
        }
    }

    /// 开下载：把新版本下到 `<程序目录>/UDiskTools.new.exe`。
    fn begin_self_download(&mut self, ctx: &egui::Context) {
        let Some(info) = self.selfup.as_ref().and_then(|s| s.info.clone()) else {
            return;
        };
        let live = crate::selfup::Live::new();
        let mirrors = self.prefs.mirrors.clone();
        let ver = info.version.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        self.selfup_dl_rx = Some(rx);
        let st = self.selfup.get_or_insert_with(SelfUp::default);
        st.dl_err.clear();
        st.staged = None;
        st.live = Some(live.clone());
        std::thread::spawn(move || {
            let r = crate::selfup::fetch_to_staging(&info, &mirrors, &live);
            let _ = tx.send(r);
        });
        self.status = format!("正在下载新版本 {ver}");
        ctx.request_repaint();
    }

    /// 收下载结果（每帧调）。下载中顺带把进度写进状态栏。
    fn poll_self_download(&mut self, ctx: &egui::Context) {
        // 进度先刷新：下载中哪怕还没结束也要能看到动
        if let Some(st) = self.selfup.as_ref()
            && let Some(live) = &st.live
            && st.staged.is_none()
            && st.dl_err.is_empty()
        {
            let got = live.got();
            let total = live.total.load(std::sync::atomic::Ordering::Relaxed);
            if got > 0 {
                self.status = format!(
                    "正在下载新版本：{} / {}（{}）",
                    human_bytes(got),
                    human_bytes(total),
                    live.hint()
                );
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        let Some(rx) = &self.selfup_dl_rx else { return };
        match rx.try_recv() {
            Ok(r) => {
                self.selfup_dl_rx = None;
                let st = self.selfup.get_or_insert_with(SelfUp::default);
                match r {
                    Ok(p) => {
                        let n = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                        self.status = format!("新版本已下载：{}", human_bytes(n));
                        st.staged = Some(p);
                    }
                    Err(e) => {
                        st.dl_err = e.clone();
                        self.status = format!("下载新版本失败：{}", first_line(&e));
                    }
                }
                ctx.request_repaint();
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.selfup_dl_rx = None,
        }
    }

    /// 把下载好的新版本换上来并重启；失败只提示，不回滚已就位的新文件。
    fn swap_self(&mut self) {
        let Some(staged) = self.selfup.as_ref().and_then(|s| s.staged.clone()) else {
            return;
        };
        if self.readonly {
            self.status = "只读模式：不能替换程序本身".to_string();
            return;
        }
        match crate::selfup::install(&staged) {
            Ok(()) => {
                // 新进程已经起来了，这边立刻退出，避免两个实例抢同一份清单
                self.prefs.save(&self.root).ok();
                std::process::exit(0);
            }
            Err(e) => {
                self.status = format!("替换失败：{}", first_line(&e));
                if let Some(st) = self.selfup.as_mut() {
                    st.dl_err = e;
                }
            }
        }
    }

    // ------------------------------------------------------------ 更新面板（M3）

    /// FR-09.4（v1.32）：与另一块 U 盘的清单对比。
    ///
    /// 只读——绝不写对方那块盘，也不动本地清单；纯展示四个桶。
    fn cmp_window(&mut self, ctx: &egui::Context) {
        // 先把面板所有权取出来：闭包里要读 self.catalog，同时改 panel 的字段，
        // 直接借 self.cmp 会和 &self.catalog 打架。
        let Some(mut panel) = self.cmp.take() else {
            return;
        };
        let screen = ctx.content_rect();
        let size = egui::vec2(
            (660.0f32).min((screen.width() - 24.0).max(380.0)),
            (580.0f32).min((screen.height() - 24.0).max(300.0)),
        );
        let pos = panel
            .pos
            .map(|p| {
                egui::pos2(
                    p.x.min(screen.max.x - size.x - 8.0).max(screen.min.x + 8.0),
                    p.y.min(screen.max.y - size.y - 8.0).max(screen.min.y + 8.0),
                )
            })
            .unwrap_or_else(|| {
                (screen.center() - size * 0.5).max(screen.min + egui::vec2(10.0, 10.0))
            });

        let mut close = false;
        let mut browse = false;
        let mut run = false;

        let area = egui::Area::new(egui::Id::unique("cmp_area"))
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

                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new("与另一块 U 盘对比")
                                    .size(theme::fs(14.5))
                                    .strong()
                                    .color(p.text),
                            );
                            if !panel.label.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("· {}", panel.label))
                                        .size(theme::fs(11.0))
                                        .color(p.muted),
                                );
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(10.0);
                                    if close_x(ui, p, "关闭").clicked()
                                    {
                                        close = true;
                                    }
                                },
                            );
                        });
                        ui.label(
                            egui::RichText::new(
                                "选另一块 U 盘的根目录，或者直接选对方目录里的清单文件。只读对比，两边都不改动。",
                            )
                            .size(theme::fs(10.5))
                            .color(p.muted),
                        );
                        ui.add_space(4.0);

                        ui.horizontal(|ui| {
                            let r = te_field(ui, &mut panel.path, None, |b| {
                                egui::TextEdit::singleline(b)
                                    .hint_text(r"D:\ 或 E:\ 另一块盘的根目录")
                                    .desired_width((size.x - 200.0).max(160.0))
                            });
                            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                run = true;
                            }
                            if ui
                                .button("浏览…")
                                .on_hover_text("挑另一块 U 盘的根目录")
                                .clicked()
                            {
                                browse = true;
                            }
                            let can = !panel.path.trim().is_empty();
                            if ui
                                .add_enabled(can, theme::primary("开始对比", p))
                                .on_hover_text("读对方清单，列出仅本地有 / 仅对方有 / 版本不同")
                                .clicked()
                            {
                                run = true;
                            }
                        });
                        ui.add_space(4.0);
                        ui.separator();

                        egui::ScrollArea::vertical()
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                match &panel.state {
                                    CmpState::Idle => {
                                        ui.add_space(10.0);
                                        ui.label(
                                            egui::RichText::new(
                                                "还没对比。选好对方盘的根目录后点「开始对比」。",
                                            )
                                            .size(theme::fs(11.5))
                                            .color(p.muted),
                                        );
                                    }
                                    CmpState::Err(e) => {
                                        ui.add_space(10.0);
                                        ui.label(
                                            egui::RichText::new(e.clone())
                                                .size(theme::fs(11.5))
                                                .color(p.warn),
                                        );
                                    }
                                    CmpState::Ok(d) => {
                                        if d.is_clean() {
                                            ui.add_space(10.0);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "两边完全一致：{} 个包版本都一样。",
                                                    d.same
                                                ))
                                                .size(theme::fs(11.5))
                                                .color(p.text2),
                                            );
                                        }
                                        cmp_group(ui, p, "仅本地有", &d.local_only, false);
                                        cmp_group(ui, p, "仅对方有", &d.remote_only, false);
                                        cmp_group(ui, p, "本地较新", &d.newer_local, true);
                                        cmp_group(ui, p, "对方较新", &d.newer_remote, true);
                                        if d.same > 0 {
                                            ui.add_space(4.0);
                                            ui.label(
                                                egui::RichText::new(format!(
                                                    "另有 {} 个包两边版本一致",
                                                    d.same
                                                ))
                                                .size(theme::fs(10.5))
                                                .color(p.muted),
                                            );
                                        }
                                    }
                                }
                            });
                    });
            });

        panel.pos = Some(area.response.rect.min);

        if browse && let Some(dir) = crate::picker::pick_dir("选择另一块 U 盘的根目录") {
            panel.path = dir.display().to_string();
            run = true;
        }
        if run {
            let path = panel.path.trim().to_string();
            if path.is_empty() {
                panel.state = CmpState::Err("先选对方盘的根目录".to_string());
            } else {
                match crate::compare::load_other(std::path::Path::new(&path)) {
                    Ok((other, label)) => {
                        let diff = crate::compare::compare(&self.catalog, &other);
                        self.status = format!("与「{label}」对比：{}", diff.summary());
                        panel.label = label;
                        panel.state = CmpState::Ok(diff);
                    }
                    Err(e) => panel.state = CmpState::Err(e),
                }
            }
        }

        if close {
            self.cmp = None;
        } else {
            self.cmp = Some(panel);
        }
    }

    /// v1.56：全局快捷键。只在"没有正在输入文字"时生效，避免抢输入框的按键。
    ///
    /// | 键 | 作用 |
    /// |---|---|
    /// | F5 | 重新扫描软件库更新（等同顶栏那个按钮） |
    /// | Ctrl+F | 光标跳到查询框 |
    /// | Ctrl+N | 新建软件包 |
    /// | Ctrl+, | 打开设置 |
    /// | Esc | 关掉最上层那层弹窗 |
    fn hotkeys(&mut self, ctx: &egui::Context) {
        // 输入法/输入框正在吃键时，除 Esc 交给 egui 自己失焦外一律不抢
        let typing = ctx.memory(|m| m.focused().is_some());
        let f5 = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::F5));
        let find = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F));
        let newp = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::N));
        let comma = ctx.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::Comma));
        let esc = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));

        if find && !typing {
            // 先把挡在前面的弹窗收掉，否则焦点给了查询框也看不见
            self.focus_search = true;
            ctx.request_repaint();
        }
        if newp && !typing {
            if let Some(why) = self.write_gate() {
                self.status = why;
            } else {
                self.open_new_editor();
            }
        }
        if comma && !typing {
            self.show_settings = true;
        }
        if f5 && !typing {
            let scanning = self.lib.as_ref().is_some_and(|l| l.done < l.total);
            if scanning {
                self.status = "正在检查软件库更新，稍等一下".to_string();
            } else {
                self.show_lib = true;
                self.start_lib_scan(ctx);
            }
        }
        // Esc：从最上层往下关一层。输入框有焦点时不动——那是 egui 的"取消输入"
        if esc && !typing {
            if self.pick.is_some() {
                self.pick = None;
                self.pick_rx = None;
            } else if self.cmp.is_some() {
                self.cmp = None;
            } else if self.editor.is_some() {
                self.editor = None;
            } else if self.cat_edit.is_some() {
                self.cat_edit = None;
            } else if self.show_settings {
                self.show_settings = false;
            } else if self.show_dl {
                self.show_dl = false;
            } else if self.show_lib {
                self.show_lib = false;
            } else if self.detail.is_some() {
                self.detail = None;
            }
            ctx.request_repaint();
        }
    }

    fn update_window(&mut self, ctx: &egui::Context) {
        // 先把状态复制出来，避免闭包里同时可变借用 self 的多个字段
        let (plan, note, failed, running, secs) = match &self.upd {
            UpdState::Idle => (
                None::<Plan>,
                Some("尚未检查。点「重新检查」从远程源拉取。".to_string()),
                None::<String>,
                false,
                0.0,
            ),
            UpdState::Running(t) => (
                None,
                Some("正在拉取远程源…".to_string()),
                None,
                true,
                t.elapsed().as_secs_f32(),
            ),
            UpdState::Done { plan, note, .. } => {
                (Some(plan.clone()), Some(note.clone()), None, false, 0.0)
            }
            UpdState::Failed(e) => (None, None, Some(e.clone()), false, 0.0),
        };

        let has_token = crate::cred::has_token(&self.root);
        // FR-13.12：附加源补进来的包 → 来源（复制一份，闭包里只读）
        let origins = self.src_origins.clone();
        let mut open = self.show_upd;
        let mut recheck = false;
        let mut save_token = false;
        let mut clear_token = false;

        // T4：应用更新状态
        let (apply_running, apply_label, apply_secs) = match &self.apply {
            ApplyState::Running { label, t } => (true, label.clone(), t.elapsed().as_secs_f32()),
            _ => (false, String::new(), 0.0),
        };
        // FR-08.8：进度快照与控制器（clone 出来用，避免闭包里和别的字段抢借用）
        let prog = self.apply_prog.clone();
        let apply_done = match &self.apply {
            ApplyState::Done { ok, fail, lines } => Some((*ok, *fail, lines.clone())),
            ApplyState::Failed(e) => Some((0usize, 1usize, vec![format!("失败：{e}")])),
            _ => None,
        };
        let mut apply_one: Option<String> = None;
        let mut apply_all = false;
        // v1.59：这一面板的批量也走「软件库更新」同一套任务队列——
        // 每包一条、各自的字节进度、各自能暂停/继续/取消
        let updatable: Vec<(String, String)> = plan
            .as_ref()
            .map(|p| {
                p.changes
                    .iter()
                    .filter(|c| matches!(c.kind, updater::Kind::Update))
                    .map(|c| (c.id.clone(), c.remote_version.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let mut pause_all2 = false;
        let mut resume_all2 = false;
        let mut cancel_all2 = false;
        let mut row_act2: Option<(u64, JobAct)> = None;
        // 每行：(包 id, 任务 id, 0..1, 在跑, 已暂停, 正在取消)
        let job_rows: Vec<(String, u64, f32, bool, bool, bool)> = self
            .upds
            .iter()
            .map(|j| {
                let sn = j.live.snap();
                let cancelling = j.done.is_none() && j.live.cancelled();
                let frac = match &j.done {
                    Some(r) => {
                        if r.is_ok() {
                            1.0
                        } else {
                            0.0
                        }
                    }
                    None => {
                        if sn.total > 0 {
                            (sn.got as f32 / sn.total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        }
                    }
                };
                (
                    j.pkg_id.clone(),
                    j.id,
                    frac,
                    j.done.is_none() && !j.paused && !cancelling,
                    j.paused,
                    cancelling,
                )
            })
            .collect();

        egui::Window::new("远程软件源 · 更新比对")
            .open(&mut open)
            .default_size([760.0, 470.0])
            .resizable(true)
            .show(ctx, |ui| {
                let weak = ui.visuals().weak_text_color();

                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("源").small().color(weak));
                    ui.label(
                        egui::RichText::new(&self.source_url)
                            .small()
                            .monospace()
                            .color(weak),
                    );
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !running,
                            theme::secondary("重新检查", theme::pal(ui))
                                .min_size(egui::vec2(0.0, 26.0)),
                        )
                        .clicked()
                    {
                        recheck = true;
                    }
                    ui.label(
                        egui::RichText::new(if has_token {
                            "凭据：已保存（DPAPI）"
                        } else {
                            "凭据：未配置"
                        })
                        .small()
                        .color(weak),
                    );
                    if running {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new(format!("{secs:.1}s"))
                                .small()
                                .color(weak),
                        );
                    }
                });
                ui.separator();

                // FR-08.8：更新进行中 → 进度区常驻（与是否已拉取计划无关）
                if apply_running {
                    ui.horizontal(|ui| match &prog {
                        Some(pr) => {
                            let sn = pr.snap();
                            let frac = if sn.total > 0 {
                                sn.done as f32 / sn.total as f32
                            } else {
                                0.0
                            };
                            let avg = if sn.spent.is_empty() {
                                0.0
                            } else {
                                sn.spent.iter().sum::<f32>() / sn.spent.len() as f32
                            };
                            let left = sn.total.saturating_sub(sn.done) as f32;
                            let eta = avg * left;
                            ui.add(
                                egui::ProgressBar::new(frac)
                                    .desired_width(260.0)
                                    .text(format!("{}/{}", sn.done, sn.total)),
                            );
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} · 已用 {:.0}s · 平均 {:.1}s/包 · 预计剩 {:.0}s",
                                    if sn.cur.is_empty() {
                                        "准备中"
                                    } else {
                                        &sn.cur
                                    },
                                    apply_secs,
                                    avg,
                                    eta
                                ))
                                .small()
                                .color(weak),
                            );
                            if pr.is_paused() {
                                ui.label(
                                    egui::RichText::new("已暂停（当前包做完才停）")
                                        .small()
                                        .color(Color32::from_rgb(225, 190, 100)),
                                );
                            }
                            if ui
                                .small_button(if pr.is_paused() { "继续" } else { "暂停" })
                                .clicked()
                            {
                                pr.toggle_pause();
                            }
                            if ui
                                .small_button("取消")
                                .on_hover_text("在包边界停下：已完成的包保留，未开始的跳过")
                                .clicked()
                            {
                                pr.cancel();
                            }
                        }
                        None => {
                            ui.spinner();
                            ui.label(
                                egui::RichText::new(format!(
                                    "正在更新 {} … {:.1}s",
                                    apply_label, apply_secs
                                ))
                                .small()
                                .color(weak),
                            );
                        }
                    });
                    ui.separator();
                }

                if let Some(msg) = &note {
                    ui.label(egui::RichText::new(msg).small().color(weak));
                }
                if let Some(err) = &failed {
                    if err.contains("404") && !has_token {
                        // 私有库最常踩的一步：GitHub 对无权访问的私有资源统一回 404，
                        // 用户看到的只是一句"404"，不知道该干什么。这里把状态、影响面、
                        // 下一步一次说清，且明确"不影响其它功能"。
                        ui.label(
                            egui::RichText::new(
                                "源读不到：HTTP 404。这是私有库，未配置 GitHub PAT 时 \
                                 GitHub 一律回 404（它不会告诉你「存在但没权限」）。",
                            )
                            .small()
                            .color(Color32::from_rgb(230, 120, 110)),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "当前用的是本地清单：{} 个包 / {} 个分类 —— 浏览、启动、导入都正常，\
                                 只有「检查更新」用不了。",
                                self.catalog.packages.len(),
                                self.catalog.categories.len()
                            ))
                            .small()
                            .color(weak),
                        );
                        ui.label(
                            egui::RichText::new(
                                "下一步：把只读 PAT（Contents: Read-only）填进下面的输入框保存 → 点「重新检查」；\
                                 或者把仓库改成公开，从此不需要令牌。",
                            )
                            .small()
                            .color(weak),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(format!("失败：{err}"))
                                .small()
                                .color(Color32::from_rgb(230, 120, 110)),
                        );
                        ui.label(
                            egui::RichText::new(
                                "私有库需要 GitHub PAT（Contents: Read）。填在下框保存后重试；\
                                 也可用 public raw 地址作为源。",
                            )
                            .small()
                            .color(weak),
                        );
                    }
                }

                if let Some(plan) = &plan {
                    ui.add_space(2.0);
                    ui.label(
                        egui::RichText::new(plan.summary())
                            .strong()
                            .size(theme::fs(13.0)),
                    );
                    ui.add_space(4.0);
                    let h = (ui.available_height() - 96.0).max(160.0);
                    egui::ScrollArea::vertical()
                        .max_height(h)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for c in &plan.changes {
                                let color = match c.kind {
                                    updater::Kind::Update => Color32::from_rgb(110, 190, 130),
                                    updater::Kind::New => Color32::from_rgb(90, 160, 230),
                                    updater::Kind::LocalOnly => weak,
                                    updater::Kind::LocalNewer => Color32::from_rgb(225, 190, 100),
                                    updater::Kind::Same => weak,
                                };
                                let head = format!(
                                    "{}  {}   {} → {}   写入 {} / 保留 {}{}",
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
                                    c.write_count(),
                                    c.keep_count(),
                                    // FR-13.12：这条是附加源补进来的就标出来
                                    match origins.get(&c.id) {
                                        Some(h) => format!("   〔来源 {h}〕"),
                                        None => String::new(),
                                    }
                                );
                                // v1.59：这一包的更新任务直接画在标题下面，
                                // 折叠着也能看到自己的进度条与暂停/继续/取消
                                let job = job_rows.iter().find(|r| r.0 == c.id).cloned();
                                let active = job
                                    .as_ref()
                                    .is_some_and(|(_, _, _, live, paused, _)| *live || *paused);
                                let cancelling = job
                                    .as_ref()
                                    .is_some_and(|(_, _, _, _, _, c)| *c);
                                if matches!(c.kind, updater::Kind::Update) && cancelling {
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new("正在取消…").small().color(weak),
                                        );
                                    });
                                } else if matches!(c.kind, updater::Kind::Update) && active {
                                    let (_, jid, frac, live, paused, _) = *job.as_ref().unwrap();
                                    ui.horizontal(|ui| {
                                        let p2 = theme::pal(ui);
                                        if paused
                                            && act_button(
                                                ui,
                                                p2,
                                                Some(Icon::Play),
                                                "继续",
                                                ActKind::Link,
                                                "从已下的部分接着下（断点续传）",
                                            )
                                            .clicked()
                                        {
                                            row_act2 = Some((jid, JobAct::Resume));
                                        }
                                        if live
                                            && act_button(
                                                ui,
                                                p2,
                                                Some(Icon::Pause),
                                                "暂停",
                                                ActKind::Link,
                                                "停在当前数据块，已下的部分保留，随时可以继续",
                                            )
                                            .clicked()
                                        {
                                            row_act2 = Some((jid, JobAct::Pause));
                                        }
                                        if act_button(
                                            ui,
                                            p2,
                                            Some(Icon::Close),
                                            "取消",
                                            ActKind::Link,
                                            "放弃这一包，清掉已下的分片",
                                        )
                                        .clicked()
                                        {
                                            row_act2 = Some((jid, JobAct::Cancel));
                                        }
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new(if paused {
                                                format!("已暂停 {:.0}%", frac * 100.0)
                                            } else if frac <= 0.0 {
                                                // 总量还没拿到，算不出百分比
                                                "下载中".to_string()
                                            } else {
                                                format!("下载中 {:.0}%", frac * 100.0)
                                            })
                                            .small()
                                            .color(weak),
                                        );
                                    });
                                    if live && frac <= 0.0 {
                                        let pal = theme::pal(ui);
                                        thin_bar_indet(
                                            ui,
                                            pal,
                                            Color32::from_rgb(110, 190, 130),
                                            ui.input(|i| i.time) as f32,
                                        );
                                        ui.ctx().request_repaint();
                                    } else {
                                        use egui::ProgressBar;
                                        ui.add(
                                            ProgressBar::new(frac)
                                                .desired_width(ui.available_width() - 20.0)
                                                .fill(if paused {
                                                    Color32::GRAY
                                                } else {
                                                    Color32::from_rgb(110, 190, 130)
                                                }),
                                        );
                                    }
                                }
                                if c.programs.is_empty() {
                                    ui.label(
                                        egui::RichText::new(head)
                                            .size(theme::fs(12.5))
                                            .color(color),
                                    );
                                    continue;
                                }
                                egui::CollapsingHeader::new(
                                    egui::RichText::new(head).size(theme::fs(12.5)).color(color),
                                )
                                .id_salt(("chg", &c.id))
                                .default_open(
                                    matches!(c.kind, updater::Kind::Update)
                                        && !active
                                        && !cancelling,
                                )
                                .show(ui, |ui| {
                                    if matches!(c.kind, updater::Kind::Update)
                                        && !active
                                        && !cancelling
                                    {
                                        if !apply_running
                                            && !running
                                            && act_button(
                                                ui,
                                                theme::pal(ui),
                                                Some(Icon::Download),
                                                "更新此包",
                                                ActKind::Tonal,
                                                "排进下载队列：下完接着把程序文件换掉，旧版进 .versions",
                                            )
                                            .clicked()
                                        {
                                            apply_one = Some(c.id.clone());
                                        }
                                        ui.add_space(2.0);
                                    }
                                    for p in &c.programs {
                                        let pc = if p.action.will_write() {
                                            ui.visuals().text_color()
                                        } else {
                                            weak
                                        };
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "{}  ·  {}  ({})",
                                                p.exe,
                                                p.action.label(),
                                                p.source
                                            ))
                                            .small()
                                            .monospace()
                                            .color(pc),
                                        );
                                    }
                                });
                            }
                        });
                    if !plan.has_work() {
                        ui.label(
                            egui::RichText::new("本地已与远程源一致，无待办。")
                                .small()
                                .color(weak),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new(
                                "Q14：源里新出现的条目只提示、不自动下载；\
                                 蓝色「可新增」需手动导入后才纳入管理。",
                            )
                            .small()
                            .color(weak),
                        );
                    }

                    // ---- T4：应用更新
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        let n = updatable.len();
                        // v1.59：批量在跑时，「全部更新」让位给「全部暂停/全部继续 + 全部取消」
                        let batch_running = self.batch_live();
                        let batch_paused = self.batch_paused_n();
                        if batch_paused > 0
                            && act_button(
                                ui,
                                theme::pal(ui),
                                Some(Icon::Play),
                                &format!("全部继续（{batch_paused}）"),
                                ActKind::Tonal,
                                "所有暂停中的更新一起接着下（断点续传）",
                            )
                            .clicked()
                        {
                            resume_all2 = true;
                        }
                        if batch_running
                            && act_button(
                                ui,
                                theme::pal(ui),
                                Some(Icon::Pause),
                                "全部暂停",
                                ActKind::Tonal,
                                "正在下的全部停在当前数据块，已下的部分保留",
                            )
                            .clicked()
                        {
                            pause_all2 = true;
                        }
                        if (batch_running || batch_paused > 0)
                            && act_button(
                                ui,
                                theme::pal(ui),
                                Some(Icon::Close),
                                "全部取消",
                                ActKind::Link,
                                "放弃这一批的全部更新，清掉已下的分片（已替换的包不回滚）",
                            )
                            .clicked()
                        {
                            cancel_all2 = true;
                        }
                        if !batch_running
                            && batch_paused == 0
                            && (n > 0 && !apply_running && !running)
                            && act_button(
                                ui,
                                theme::pal(ui),
                                Some(Icon::Download),
                                &format!("全部更新（{n}）"),
                                ActKind::Primary,
                                "每一包各起一条更新任务，按「同时下载数量」并发",
                            )
                            .clicked()
                        {
                            apply_all = true;
                        }
                        if n > 0 {
                            ui.label(
                                egui::RichText::new(
                                    "只覆盖 github / bundle 程序，旧版进 .versions",
                                )
                                .small()
                                .color(weak),
                            );
                        }
                    });
                    // 这一批的总进度单独占一行（整宽），窗口窄时也不会把文字挤没
                    if let Some((b_done, b_total, b_frac)) = self.batch_progress()
                        && (self.batch_live() || self.batch_paused_n() > 0)
                    {
                        let paused_n = self.batch_paused_n();
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!("更新总进度 {b_done}/{b_total} 包"))
                                    .size(theme::fs(10.5))
                                    .color(weak),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new(format!("{:.0}%", b_frac * 100.0))
                                            .size(theme::fs(10.5))
                                            .strong(),
                                    );
                                    if paused_n > 0 {
                                        ui.label(
                                            egui::RichText::new(format!("暂停 {paused_n}"))
                                                .size(theme::fs(10.0))
                                                .color(weak),
                                        );
                                    }
                                },
                            );
                        });
                        ui.add_space(2.0);
                        use egui::ProgressBar;
                        ui.add(
                            ProgressBar::new(b_frac)
                                .desired_width(ui.available_width())
                                .fill(Color32::from_rgb(110, 190, 130)),
                        );
                    }
                    if let Some((ok, fail, lines)) = &apply_done {
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(format!("更新结果：成功 {ok}，失败 {fail}"))
                                .size(theme::fs(12.5))
                                .strong()
                                .color(if *fail > 0 {
                                    Color32::from_rgb(230, 120, 110)
                                } else {
                                    Color32::from_rgb(110, 190, 130)
                                }),
                        );
                        for l in lines.iter().take(20) {
                            ui.label(egui::RichText::new(l).small().monospace().color(weak));
                        }
                    }
                }

                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("GitHub PAT").small().color(weak));
                    te_field(ui, &mut self.token_input, None, |b| {
                        egui::TextEdit::singleline(b)
                            .password(true)
                            .hint_text("ghp_…（仅本机 DPAPI 加密保存，不回显）")
                            .desired_width(300.0)
                    });
                    if (!self.token_input.trim().is_empty())
                        && act_button(
                            ui,
                            theme::pal(ui),
                            None,
                            "保存",
                            ActKind::Primary,
                            "用 DPAPI 加密存到 data/credentials.bin",
                        )
                        .clicked()
                    {
                        save_token = true;
                    }
                    if has_token
                        && act_button(
                            ui,
                            theme::pal(ui),
                            None,
                            "清除",
                            ActKind::Tonal,
                            "删掉本机保存的凭据",
                        )
                        .clicked()
                    {
                        clear_token = true;
                    }
                });
            });

        self.show_upd = open;
        if save_token {
            match crate::cred::save_token(&self.root, &self.token_input) {
                Ok(()) => {
                    self.status = format!("凭据已保存：{}", crate::cred::mask(&self.token_input));
                    self.token_input.clear();
                }
                Err(e) => self.status = format!("凭据保存失败：{e}"),
            }
        }
        if clear_token {
            match crate::cred::clear_token(&self.root) {
                Ok(()) => self.status = "已删除凭据".to_string(),
                Err(e) => self.status = format!("删除凭据失败：{e}"),
            }
        }
        if recheck {
            self.start_update_check(ctx);
        }
        if pause_all2 {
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
        if resume_all2 {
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
        if cancel_all2 {
            use std::sync::atomic::Ordering::Relaxed;
            let paused_ids: Vec<u64> = self
                .upds
                .iter()
                .filter(|j| j.paused && j.done.is_none())
                .map(|j| j.id)
                .collect();
            for j in &self.upds {
                if j.done.is_none() {
                    j.live.cancel.store(true, Relaxed);
                }
            }
            for id in paused_ids {
                self.discard_upd(id);
            }
            self.pend.retain(|p| !matches!(p, Pend::Upd { .. }));
            self.status = "正在取消这一批更新（已完成的包保留）…".to_string();
        }
        if let Some((id, act)) = row_act2 {
            self.apply_job_act(ctx, id, act);
        }
        if let Some(id) = apply_one {
            // v1.59：单包更新也走同一条队列，才有逐包进度与暂停/取消
            match updatable.iter().find(|(pid, _)| *pid == id) {
                Some((pid, to)) => self.queue_update(pid.clone(), to.clone(), ctx),
                None => self.start_apply(ctx, vec![id], 512 << 20, false),
            }
        } else if apply_all {
            // v1.59：批量同样进队列（每包一条任务），不再走"整包串行"那条无字节进度的老路
            let n = updatable.len();
            for (pid, to) in &updatable {
                if self.lib_row_state(pid).is_none() {
                    self.queue_update(pid.clone(), to.clone(), ctx);
                }
            }
            if n > 0 {
                self.status = format!("已把 {n} 个更新排进下载队列");
            }
        }
    }
}

// ------------------------------------------------------------ 视觉小部件（参考 LightC 的卡片风）

// v1.88：`brand_badge`（绿色圆角方块 + 白 U）已删除——顶栏第二行不再画 logo，
// 窗口/任务栏图标仍然由 `icon.rs` 现画（它按 `s * 0.29` 的圆角与这里原来的 7/24 对齐）。

#[derive(Clone, Copy)]
enum Glyph {
    Refresh,
    Settings,
    Theme,
    Plus,
}

/// 顶栏图标按钮：v1.48 起热区 32×32（`theme::HIT_ICON`），图标半尺寸 8 px 并全部随界面
/// 缩放——原来是 26 箱配 5 px 图标，150% 字号下字体变大、图标不变，看着更小更难点。
/// 图仍然纯几何绘制（不依赖字体里有没有符号字形）。
fn glyph_button(ui: &mut egui::Ui, p: theme::Palette, kind: Glyph, tip: &str) -> egui::Response {
    glyph_button_tinted(ui, p, kind, tip, false)
}

/// `tinted = true`：常显淡绿底 + 品牌绿图标（用于「新建软件包」这类主操作，
/// 一眼能和旁边几个次级图标区分开）。
fn glyph_button_tinted(
    ui: &mut egui::Ui,
    p: theme::Palette,
    kind: Glyph,
    tip: &str,
    tinted: bool,
) -> egui::Response {
    let z = theme::scale();
    let side = theme::hit(theme::HIT_ICON);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), Sense::click());
    let bg = if tinted {
        if resp.hovered() {
            theme::mix(p.accent_weak, p.accent, 0.28)
        } else {
            p.accent_weak
        }
    } else if resp.hovered() {
        p.hover
    } else {
        p.canvas
    };
    if tinted || resp.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(8), bg);
    }
    let c = if tinted {
        if resp.hovered() {
            p.accent_dark
        } else {
            p.accent
        }
    } else if resp.hovered() {
        p.text
    } else {
        p.text2
    };
    let painter = ui.painter();
    let ctr = rect.center();
    let r = side * 0.25;
    let st = Stroke::new(1.6 * z, c);
    match kind {
        Glyph::Refresh => {
            // 3/4 圆弧 + 箭头
            let rr = r * 0.72;
            let mut pts = Vec::new();
            let mut a = 0.6f32;
            while a < 5.6 {
                pts.push(egui::pos2(ctr.x + rr * a.cos(), ctr.y + rr * a.sin()));
                a += 0.25;
            }
            painter.add(egui::Shape::line(pts, st));
            let tip_pt = egui::pos2(ctr.x + rr * 0.6f32.cos(), ctr.y + rr * 0.6f32.sin());
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip_pt + egui::vec2(-3.2, 2.2) * z,
                    tip_pt + egui::vec2(3.2, 1.7) * z,
                    tip_pt + egui::vec2(-0.5, -1.7) * z,
                ],
                c,
                Stroke::NONE,
            ));
        }
        Glyph::Settings => {
            // v1.82：按用户给的参考图重画——**6 颗圆顶齿、齿间内凹圆弧、中心大轴孔**，
            // 整体是一条闭合轮廓。之前"细圆环 + 8 根短线"看着像圆盘上插了几根刺，
            // 不是齿轮该有的连续外形；v1.81 的 8 齿方顶则太"碎"，缩到 32 px 像花边。
            // 轮廓按极坐标采样成闭合折线，纯几何绘制，不依赖字体里有没有 ⚙。
            let teeth = 6usize;
            let tau = std::f32::consts::TAU;
            // 比例对着参考图量：齿深约 25%、轴孔约 31% 外径、描线约 7% 外径。
            // 外径取到 1.12r（直径约 18 px）是为了让 1.4 px 的线仍看得出齿形，
            // 线再细会发虚、再粗就把齿间的凹槽填平了。
            let ro = r * 1.12; // 齿顶半径
            let ri = r * 0.84; // 齿根半径
            let samples = teeth * 32;
            let mut pts = Vec::with_capacity(samples);
            for k in 0..samples {
                let phase = k as f32 / samples as f32; // 0..1 走完一整圈
                let in_tooth = (phase * teeth as f32).fract(); // 一个齿周期内的位置
                // 0 = 齿中心（顶），1 = 齿间（根）；两侧对称
                let t = (in_tooth - 0.5).abs() * 2.0;
                let rad = if t < 0.18 {
                    ro // 齿顶是一小段圆弧平台，两侧再圆滑下来（参考图的齿顶就是圆的）
                } else if t < 0.56 {
                    // 齿侧用 smoothstep 过渡，拐角自然圆一下，不会出现硬折角
                    let u = (t - 0.18) / 0.38;
                    let k = u * u * (3.0 - 2.0 * u);
                    ro + (ri - ro) * k
                } else {
                    ri // 齿根圆弧：留够宽度，齿间凹槽才看得出是齿轮
                };
                let ang = phase * tau - std::f32::consts::FRAC_PI_2; // 从正上方起笔
                pts.push(egui::pos2(ctr.x + rad * ang.cos(), ctr.y + rad * ang.sin()));
            }
            painter.add(egui::Shape::closed_line(pts, Stroke::new(1.4 * z, c)));
            painter.circle_stroke(ctr, r * 0.31, Stroke::new(1.4 * z, c));
        }
        Glyph::Plus => {
            painter.line_segment(
                [
                    ctr - egui::vec2(r * 0.80, 0.0),
                    ctr + egui::vec2(r * 0.80, 0.0),
                ],
                Stroke::new(1.8 * z, c),
            );
            painter.line_segment(
                [
                    ctr - egui::vec2(0.0, r * 0.80),
                    ctr + egui::vec2(0.0, r * 0.80),
                ],
                Stroke::new(1.8 * z, c),
            );
        }
        Glyph::Theme => {
            if p.dark {
                // 月亮：实心圆挖一个偏心的背景色圆
                painter.circle_filled(ctr - egui::vec2(0.10, 0.06) * r, r * 0.88, c);
                painter.circle_filled(ctr + egui::vec2(0.34, -0.34) * r, r * 0.80, bg);
            } else {
                // 太阳：小圆 + 八条射线
                painter.circle_stroke(ctr, r * 0.48, Stroke::new(1.5 * z, c));
                for i in 0..8 {
                    let a = i as f32 * std::f32::consts::FRAC_PI_4;
                    let d = egui::vec2(a.cos(), a.sin());
                    painter.line_segment(
                        [ctr + d * r * 0.74, ctr + d * r * 1.0],
                        Stroke::new(1.5 * z, c),
                    );
                }
            }
        }
    }
    resp.on_hover_text(tip)
}

// ---- v1.48：两个通用的小控件，替换掉散落各处的 `frame(false)` 裸文字 ----

/// 统一的「关闭」按钮（面板 / 抽屉 / 弹窗标题栏右上角）。
///
/// v1.47 及以前这 7 处都是 `Button::new("×").frame(false)`：字号 13，热区只有
/// 十来个像素高，鼠标稍偏就点空；而且没有任何悬停反馈，看不出是个按钮。
/// 这里给 `HIT_CLOSE` 30×30×缩放 的方形热区，悬停出灰底、图标由灰转白，
/// "×" 用几何描线画（不受字体影响，粗细与大小可控）。
fn close_x(ui: &mut egui::Ui, p: theme::Palette, tip: &str) -> egui::Response {
    let side = theme::hit(theme::HIT_CLOSE);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), Sense::click());
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(8), p.hover);
        }
        let c = if resp.hovered() { p.text } else { p.muted };
        paint_glyph(ui.painter(), rect.center(), side * 0.26, Icon::Close, c);
    }
    resp.on_hover_text(tip)
}

/// 行内「新建」小方块（侧栏里"软件分类 + "那种）。
///
/// 原来是 `frame(false)` 的 "+" 字，和右侧计数挤在同一行，既小又没有"可点"的样子。
/// 现在固定 `HIT_CHIP` 26×26×缩放，浅底 + 绿色加号，悬停加绿边——一眼能看出能点。
fn plus_chip(ui: &mut egui::Ui, p: theme::Palette, tip: &str) -> egui::Response {
    let side = theme::hit(theme::HIT_CHIP);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), Sense::click());
    if ui.is_rect_visible(rect) {
        let z = theme::scale();
        let r = CornerRadius::same(7);
        let bg = if resp.hovered() {
            p.accent_weak
        } else {
            p.inner
        };
        ui.painter().rect_filled(rect, r, bg);
        if resp.hovered() {
            ui.painter().rect_stroke(
                rect,
                r,
                Stroke::new(1.0, p.accent),
                egui::StrokeKind::Inside,
            );
        }
        let c = if resp.hovered() {
            p.accent_dark
        } else {
            p.accent
        };
        let arm = side * 0.24;
        let st = Stroke::new((1.9 * z).clamp(1.5 * z, 2.4 * z), c);
        ui.painter().line_segment(
            [
                rect.center() - egui::vec2(arm, 0.0),
                rect.center() + egui::vec2(arm, 0.0),
            ],
            st,
        );
        ui.painter().line_segment(
            [
                rect.center() - egui::vec2(0.0, arm),
                rect.center() + egui::vec2(0.0, arm),
            ],
            st,
        );
    }
    resp.on_hover_text(tip)
}

/// 行内次要动作：浅底小方块（v1.48）。
///
/// 编辑器里「+ 浏览 exe / + 手填一行 / 扫描目录」原来是 `frame(false)` 纯文字，
/// 字号 10.5 混在一堆灰说明里，根本看不出能点。给一层 `inner` 底 + 6 px 圆角，
/// 热区固定不低于 22 px（随界面缩放），既保持"轻"又不至于点不中。
/// 行内小按钮（「+ 浏览 exe」「+ 手填一行」「扫描目录」这类）：v1.74 起统一浅绿底 + 深绿字，
/// 与普通按钮一个长相，不再用灰底小方块（那样和输入框的边框分不清谁是可点的）。
fn link_chip(
    ui: &mut egui::Ui,
    p: theme::Palette,
    text: egui::RichText,
    tip: &str,
) -> egui::Response {
    ui.add(
        egui::Button::new(text.color(p.accent_dark))
            .fill(p.accent_weak)
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(0.0, 24.0 * theme::scale())),
    )
    .on_hover_text(tip)
}

// ================================================================ v1.37 视觉控件
//
// 详情抽屉里原来是一排长得一模一样的纯文字按钮（"打开目录""定位程序""来源页"），
// 用户要求"点击元素有明确的视觉元素区别"。这里不引图标字体、不引 SVG/PNG（零新增依赖，
// 缩放不失真），统一用几何绘制一套 12 px 图标，按钮按重要性分四档：
//   Primary 绿底白字（每屏只给一个主动作）· Tonal 浅绿底绿字（次要但重要）
//   Ghost 白底细边（普通动作）· Subtle 无底灰字（工具栏式，如"刷新"）

/// 动作图标（全部几何绘制，`paint_icon` 统一画法，按钮与列表行共用）
#[derive(Clone, Copy, PartialEq, Eq)]
enum Icon {
    Play,
    Pause,
    Close,
    Folder,
    Target,
    Link,
    Download,
    Refresh,
    Note,
    Doc,
    Chevron,
    /// v1.87：右键菜单用
    Star,
    Trash,
    Minus,
    Gear,
}

/// 细进度条（4 px 自绘）：Edge 下载面板那种"贴着文字的轻量条"，
/// 比 `ProgressBar` 少一圈留白与描边，一屏能多塞两条任务。
fn thin_bar(ui: &mut egui::Ui, p: theme::Palette, frac: f32, fill: Color32) {
    let s = theme::scale();
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0 * s), Sense::hover());
    let r = CornerRadius::same(2);
    ui.painter().rect_filled(rect, r, p.line);
    if frac > 0.0 {
        let mut got = rect;
        got.set_width((rect.width() * frac.clamp(0.0, 1.0)).max(3.0 * s));
        ui.painter().rect_filled(got, r, fill);
    }
}

/// 总量未知时的"不确定"细条：一段光带匀速滑过，表示"正在动、但算不出百分比"。
/// 尾部和槽两端按矩形求交裁掉，滑出边界的那一截不会画到外面去。
fn thin_bar_indet(ui: &mut egui::Ui, p: theme::Palette, fill: Color32, t: f32) {
    let s = theme::scale();
    let (rect, _) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 4.0 * s), Sense::hover());
    let r = CornerRadius::same(2);
    ui.painter().rect_filled(rect, r, p.line);
    let w = (rect.width() * 0.26).max(26.0 * s).min(rect.width());
    // 2.0 s 走一遍：从左外侧滑到右外侧，回卷靠 fract 取小数部分
    let cyc = (t / 2.0).fract();
    let x = rect.left() + (rect.width() + w) * cyc - w;
    let band = egui::Rect::from_min_size(egui::pos2(x, rect.top()), egui::vec2(w, rect.height()));
    let band = band.intersect(rect);
    if band.width() > 0.5 {
        ui.painter().rect_filled(band, r, fill);
    }
}

/// 把图标画在 `ctr` 为中心、半尺寸 `r` 的位置
fn paint_glyph(painter: &egui::Painter, ctr: egui::Pos2, r: f32, kind: Icon, c: Color32) {
    // v1.48：线宽也跟着界面缩放走。原来固定 clamp(1.1, 1.9)，150% 字号下图标变大
    // 但描边还是 1.1 px，看着"虚"；下限跟着 `scale` 抬，上限也放开一点。
    let z = theme::scale();
    let st = Stroke::new((r * 0.17).clamp(1.1 * z, 2.4 * z), c);
    match kind {
        Icon::Play => {
            painter.add(egui::Shape::convex_polygon(
                vec![
                    ctr + egui::vec2(-r * 0.50, -r * 0.80),
                    ctr + egui::vec2(-r * 0.50, r * 0.80),
                    ctr + egui::vec2(r * 0.88, 0.0),
                ],
                c,
                Stroke::NONE,
            ));
        }
        Icon::Pause => {
            for dx in [-r * 0.42, r * 0.42] {
                painter.line_segment(
                    [
                        ctr + egui::vec2(dx, -r * 0.85),
                        ctr + egui::vec2(dx, r * 0.85),
                    ],
                    Stroke::new((r * 0.42).max(1.6), c),
                );
            }
        }
        Icon::Close => {
            let d = r * 0.72;
            painter.line_segment([ctr + egui::vec2(-d, -d), ctr + egui::vec2(d, d)], st);
            painter.line_segment([ctr + egui::vec2(d, -d), ctr + egui::vec2(-d, d)], st);
        }
        Icon::Folder => {
            let body = Rect::from_center_size(
                ctr + egui::vec2(0.0, r * 0.18),
                egui::vec2(r * 1.9, r * 1.4),
            );
            painter.rect_stroke(body, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            // 顶部"耳朵"：一条横线 + 两条竖线
            let top = body.top();
            painter.line_segment(
                [
                    egui::pos2(body.left(), top - r * 0.40),
                    egui::pos2(body.left() + r * 0.85, top - r * 0.40),
                ],
                st,
            );
            painter.line_segment(
                [
                    egui::pos2(body.left(), top - r * 0.40),
                    egui::pos2(body.left(), top),
                ],
                st,
            );
            painter.line_segment(
                [
                    egui::pos2(body.left() + r * 0.85, top - r * 0.40),
                    egui::pos2(body.left() + r * 0.85, top),
                ],
                st,
            );
        }
        Icon::Target => {
            painter.circle_stroke(ctr, r * 0.86, st);
            painter.circle_filled(ctr, r * 0.24, c);
            for (dx, dy) in [(1.0f32, 0.0f32), (-1.0, 0.0), (0.0, 1.0), (0.0, -1.0)] {
                let d = egui::vec2(dx, dy);
                painter.line_segment([ctr + d * r * 0.9, ctr + d * r * 1.25], st);
            }
        }
        Icon::Link => {
            // 外链：一个方框缺右上角 + 一根斜向箭头
            let body = Rect::from_min_max(
                ctr + egui::vec2(-r * 0.95, -r * 0.35),
                ctr + egui::vec2(r * 0.35, r * 0.95),
            );
            painter.line_segment([body.left_top(), body.left_bottom()], st);
            painter.line_segment([body.left_bottom(), body.right_bottom()], st);
            painter.line_segment([body.right_bottom(), body.right_top()], st);
            let (a, b) = (
                ctr + egui::vec2(-r * 0.05, r * 0.10),
                ctr + egui::vec2(r * 1.05, -r * 1.00),
            );
            painter.line_segment([a, b], st);
            painter.line_segment([b, b + egui::vec2(-r * 0.62, 0.0)], st);
            painter.line_segment([b, b + egui::vec2(0.0, r * 0.62)], st);
        }
        Icon::Download => {
            painter.line_segment(
                [ctr + egui::vec2(0.0, -r), ctr + egui::vec2(0.0, r * 0.30)],
                st,
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    ctr + egui::vec2(-r * 0.52, r * 0.02),
                    ctr + egui::vec2(r * 0.52, r * 0.02),
                    ctr + egui::vec2(0.0, r * 0.62),
                ],
                c,
                Stroke::NONE,
            ));
            // 托盘
            painter.line_segment(
                [
                    ctr + egui::vec2(-r * 0.82, r * 0.98),
                    ctr + egui::vec2(r * 0.82, r * 0.98),
                ],
                st,
            );
        }
        Icon::Refresh => {
            let rad = r * 0.92;
            let mut pts = Vec::new();
            let mut a = 0.6f32;
            while a < 5.6 {
                pts.push(egui::pos2(ctr.x + rad * a.cos(), ctr.y + rad * a.sin()));
                a += 0.25;
            }
            painter.add(egui::Shape::line(pts, st));
            let tip_pt = egui::pos2(ctr.x + rad * 0.6f32.cos(), ctr.y + rad * 0.6f32.sin());
            painter.add(egui::Shape::convex_polygon(
                vec![
                    tip_pt + egui::vec2(-r * 0.46, r * 0.32),
                    tip_pt + egui::vec2(r * 0.46, r * 0.25),
                    tip_pt + egui::vec2(-r * 0.07, -r * 0.25),
                ],
                c,
                Stroke::NONE,
            ));
        }
        Icon::Note => {
            let body = Rect::from_center_size(ctr, egui::vec2(r * 1.5, r * 1.9));
            painter.rect_stroke(body, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            for i in 0..3 {
                let y = body.top() + body.height() * (0.28 + 0.22 * i as f32);
                painter.line_segment(
                    [
                        egui::pos2(body.left() + r * 0.28, y),
                        egui::pos2(body.right() - r * 0.28, y),
                    ],
                    Stroke::new(st.width * 0.8, c),
                );
            }
        }
        Icon::Doc => {
            let body = Rect::from_center_size(ctr, egui::vec2(r * 1.5, r * 1.9));
            painter.rect_stroke(body, CornerRadius::same(2), st, egui::StrokeKind::Inside);
            // 右上折角
            painter.line_segment(
                [
                    egui::pos2(body.right() - r * 0.55, body.top()),
                    egui::pos2(body.right(), body.top() + r * 0.55),
                ],
                Stroke::new(st.width * 0.8, c),
            );
            for i in 0..2 {
                let y = body.top() + body.height() * (0.55 + 0.22 * i as f32);
                painter.line_segment(
                    [
                        egui::pos2(body.left() + r * 0.28, y),
                        egui::pos2(body.right() - r * 0.30, y),
                    ],
                    Stroke::new(st.width * 0.8, c),
                );
            }
        }
        Icon::Chevron => {
            painter.add(egui::Shape::line(
                vec![
                    ctr + egui::vec2(-r * 0.62, -r * 0.30),
                    ctr + egui::vec2(0.0, r * 0.34),
                    ctr + egui::vec2(r * 0.62, -r * 0.30),
                ],
                st,
            ));
        }
        Icon::Star => {
            // 五角星：十个顶点轮流在外半径 / 内半径上
            let mut pts = Vec::with_capacity(10);
            for i in 0..10 {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let rad = if i % 2 == 0 { r * 1.0 } else { r * 0.44 };
                pts.push(ctr + egui::vec2(rad * a.cos(), rad * a.sin()));
            }
            painter.add(egui::Shape::closed_line(pts, st));
        }
        Icon::Trash => {
            // 桶盖 + 提手 + 桶身 + 两道竖纹
            painter.line_segment(
                [
                    ctr + egui::vec2(-r * 0.95, -r * 0.62),
                    ctr + egui::vec2(r * 0.95, -r * 0.62),
                ],
                st,
            );
            painter.line_segment(
                [
                    ctr + egui::vec2(-r * 0.34, -r * 0.62),
                    ctr + egui::vec2(-r * 0.34, -r * 0.92),
                ],
                st,
            );
            painter.line_segment(
                [
                    ctr + egui::vec2(r * 0.34, -r * 0.62),
                    ctr + egui::vec2(r * 0.34, -r * 0.92),
                ],
                st,
            );
            painter.line_segment(
                [
                    ctr + egui::vec2(-r * 0.34, -r * 0.92),
                    ctr + egui::vec2(r * 0.34, -r * 0.92),
                ],
                st,
            );
            let body = Rect::from_min_max(
                ctr + egui::vec2(-r * 0.74, -r * 0.40),
                ctr + egui::vec2(r * 0.74, r * 0.98),
            );
            painter.line_segment([body.left_top(), body.left_bottom()], st);
            painter.line_segment([body.left_bottom(), body.right_bottom()], st);
            painter.line_segment([body.right_bottom(), body.right_top()], st);
            for dx in [-r * 0.24, r * 0.24] {
                painter.line_segment(
                    [
                        ctr + egui::vec2(dx, -r * 0.12),
                        ctr + egui::vec2(dx, r * 0.66),
                    ],
                    Stroke::new(st.width * 0.8, c),
                );
            }
        }
        Icon::Minus => {
            // 圆圈里一道横线 = "移出清单"
            painter.circle_stroke(ctr, r * 0.88, st);
            painter.line_segment(
                [
                    ctr + egui::vec2(-r * 0.46, 0.0),
                    ctr + egui::vec2(r * 0.46, 0.0),
                ],
                st,
            );
        }
        Icon::Gear => {
            painter.circle_stroke(ctr, r * 0.50, st);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::PI / 4.0;
                let d = egui::vec2(a.cos(), a.sin());
                painter.line_segment([ctr + d * r * 0.66, ctr + d * r * 1.02], st);
            }
        }
    }
}

/// 两色线性混合（hover / 按下态用，避免在绘制处写死颜色）
fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let t = t.clamp(0.0, 1.0);
    let f = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        f(a.r(), b.r()),
        f(a.g(), b.g()),
        f(a.b(), b.b()),
        f(a.a(), b.a()),
    )
}

/// 按钮层级（v1.74 起只有三档，且圆角统一 8 px）
#[derive(Clone, Copy, PartialEq, Eq)]
enum ActKind {
    /// 重要按钮：品牌绿实底 + 白字（顶栏「软件库更新」、空态「新建软件包…」）
    Primary,
    /// 普通按钮：浅绿底 + 深绿字（保存 / 取消 / 浏览 / 扫描 / 对比 …）
    Tonal,
    /// 链接型按钮：无底淡绿字，悬停加深一档（「展开完整说明」、下载中心的行内动作）
    Link,
}

/// 链接型按钮悬停时的字色：浅色主题往深绿压一档，深色主题往白提一档——都只是"略微加深"。
fn link_hot(p: theme::Palette) -> Color32 {
    if p.dark {
        mix(p.accent, Color32::WHITE, 0.30)
    } else {
        p.accent_dark
    }
}

/// 带图标的动作按钮：图标 + 文字一体绘制，按 `ActKind` 分视觉层级
/// v1.55：下载清单里的一行——自绘勾选框 + 资产名 + 「推荐」角标 + 形态/体积。
///
/// 整行可点（不用 Tiny 的 checkbox），因为资产名很长，只点那个小方块太费劲。
fn pick_row(
    ui: &mut egui::Ui,
    p: theme::Palette,
    c: &ghimport::Cand,
    on: bool,
    rec: bool,
) -> egui::Response {
    let s = theme::scale();
    let h = 30.0 * s;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), h), Sense::click());
    if !ui.is_rect_visible(rect) {
        return resp;
    }
    let bg = if on {
        p.accent_weak
    } else if resp.hovered() {
        p.hover
    } else {
        p.inner
    };
    ui.painter().rect_filled(rect, CornerRadius::same(8), bg);

    // 勾选框
    let bx = rect.left() + 10.0 * s;
    let box_r = Rect::from_center_size(
        egui::pos2(bx + 7.5 * s, rect.center().y),
        egui::vec2(15.0 * s, 15.0 * s),
    );
    if on {
        ui.painter()
            .rect_filled(box_r, CornerRadius::same(4), p.accent);
        let cx = box_r.center();
        let pts = vec![
            egui::pos2(cx.x - 3.2 * s, cx.y + 0.2 * s),
            egui::pos2(cx.x - 0.9 * s, cx.y + 2.8 * s),
            egui::pos2(cx.x + 3.4 * s, cx.y - 2.8 * s),
        ];
        ui.painter()
            .add(egui::Shape::line(pts, Stroke::new(1.9 * s, Color32::WHITE)));
    } else {
        ui.painter()
            .rect_filled(box_r, CornerRadius::same(4), p.card);
        ui.painter().rect_stroke(
            box_r,
            CornerRadius::same(4),
            Stroke::new(1.3, p.muted),
            egui::StrokeKind::Inside,
        );
    }

    // 右侧：形态 · 体积（先量宽度，好算左边名称能占多少）
    let meta = format!("{} · {}", c.form_label(), human_bytes(c.size));
    let meta_font = FontId::proportional(theme::fs(10.5));
    let meta_gal = ui.painter().layout_no_wrap(meta, meta_font, p.muted);
    let meta_w = meta_gal.size().x;
    ui.painter().galley(
        egui::pos2(
            rect.right() - 12.0 * s - meta_w,
            rect.center().y - meta_gal.size().y * 0.5,
        ),
        meta_gal,
        p.muted,
    );

    // 左中：资产名（按可用宽度截断）
    let name_x = box_r.right() + 8.0 * s;
    let mut name_right = rect.right() - 16.0 * s - meta_w;
    let mut name = fit_text(&c.name, name_right - name_x, theme::fs(12.0));
    // 「推荐」角标：给名称再让出位置
    if rec {
        let tag = "推荐";
        let tag_font = FontId::proportional(theme::fs(9.8));
        let tag_gal = ui
            .painter()
            .layout_no_wrap(tag.to_string(), tag_font, p.accent_dark);
        let tw = tag_gal.size().x + 10.0 * s;
        let tag_x = rect.right() - 12.0 * s - meta_w - 8.0 * s - tw;
        let tag_rect = Rect::from_min_size(
            egui::pos2(tag_x, rect.center().y - 8.0 * s),
            egui::vec2(tw, 16.0 * s),
        );
        ui.painter()
            .rect_filled(tag_rect, CornerRadius::same(4), p.accent);
        ui.painter().galley(
            egui::pos2(tag_x + 5.0 * s, rect.center().y - tag_gal.size().y * 0.5),
            tag_gal,
            Color32::WHITE,
        );
        name_right = tag_x - 8.0 * s;
        name = fit_text(&c.name, name_right - name_x, theme::fs(12.0));
    }
    let name_gal = ui
        .painter()
        .layout_no_wrap(name, FontId::proportional(theme::fs(12.0)), p.text);
    ui.painter().galley(
        egui::pos2(name_x, rect.center().y - name_gal.size().y * 0.5),
        name_gal,
        p.text,
    );
    resp.on_hover_text(&c.name)
}

/// 按像素宽度把长文本截断并补省略号（画布上没法让 painter 自己换行）
fn fit_text(s: &str, px: f32, font_px: f32) -> String {
    if px <= 0.0 {
        return String::new();
    }
    let mut w = 0.0f32;
    let mut out = String::new();
    for ch in s.chars() {
        let cw = if ch.is_ascii() {
            font_px * 0.56
        } else {
            font_px
        };
        if w + cw > px {
            out.push('…');
            return out;
        }
        w += cw;
        out.push(ch);
    }
    out
}
fn act_button(
    ui: &mut egui::Ui,
    p: theme::Palette,
    icon: Option<Icon>,
    label: &str,
    kind: ActKind,
    tip: &str,
) -> egui::Response {
    act_button_in(ui, p, icon, label, kind, tip, 0.0, 26.0 * theme::scale())
}

/// 固定尺寸版：弹窗底部那一排「取消 / 保存」要对齐成一样宽，用这个。
fn act_button_sized(
    ui: &mut egui::Ui,
    p: theme::Palette,
    label: &str,
    kind: ActKind,
    tip: &str,
    w: f32,
    h: f32,
) -> egui::Response {
    act_button_in(ui, p, None, label, kind, tip, w, h)
}

#[allow(clippy::too_many_arguments)]
fn act_button_in(
    ui: &mut egui::Ui,
    p: theme::Palette,
    icon: Option<Icon>,
    label: &str,
    kind: ActKind,
    tip: &str,
    min_w: f32,
    h: f32,
) -> egui::Response {
    let s = theme::scale();
    let fg0 = match kind {
        ActKind::Primary => Color32::WHITE,
        ActKind::Tonal => p.accent_dark,
        ActKind::Link => p.accent,
    };
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        FontId::proportional(theme::fs(12.0)),
        fg0,
    );
    let icon_r = theme::fs(6.2);
    let gap = 6.0 * s;
    let icon_w = if icon.is_some() {
        icon_r * 2.0 + gap
    } else {
        0.0
    };
    let pad = if kind == ActKind::Link {
        7.0 * s
    } else {
        11.0 * s
    };
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(
            (galley.size().x + icon_w + pad * 2.0).max(min_w),
            h.max(22.0 * s),
        ),
        Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let (mut bg, mut fg, stroke) = match kind {
            ActKind::Primary => (p.accent, Color32::WHITE, Stroke::NONE),
            ActKind::Tonal => (p.accent_weak, p.accent_dark, Stroke::NONE),
            ActKind::Link => (Color32::TRANSPARENT, p.accent, Stroke::NONE),
        };
        if resp.is_pointer_button_down_on() {
            match kind {
                ActKind::Primary => bg = mix(p.accent_dark, Color32::BLACK, 0.12),
                ActKind::Tonal => bg = mix(p.accent_weak, p.accent, 0.30),
                ActKind::Link => fg = link_hot(p),
            }
        } else if resp.hovered() {
            match kind {
                ActKind::Primary => bg = p.accent_dark,
                ActKind::Tonal => bg = mix(p.accent_weak, p.accent, 0.18),
                ActKind::Link => fg = link_hot(p),
            }
        }
        let radius = CornerRadius::same((8.0 * s) as u8);
        if bg.a() > 0 {
            ui.painter().rect_filled(rect, radius, bg);
        }
        if stroke.width > 0.0 {
            ui.painter()
                .rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);
        }
        // 内容整体居中（固定尺寸的按钮里字不会偏左）
        let content_w = galley.size().x + icon_w;
        let mut x = rect.left() + ((rect.width() - content_w) * 0.5).max(pad * 0.5);
        if let Some(ic) = icon {
            paint_glyph(
                ui.painter(),
                egui::pos2(x + icon_r, rect.center().y),
                icon_r,
                ic,
                fg,
            );
            x += icon_r * 2.0 + gap;
        }
        // galley 的颜色在布局时烘焙，所以按最终前景色重排一次（hover 时字会变深）
        let text = ui.painter().layout_no_wrap(
            label.to_string(),
            FontId::proportional(theme::fs(12.0)),
            fg,
        );
        ui.painter().galley(
            egui::pos2(x, rect.center().y - text.size().y * 0.5),
            text,
            fg,
        );
    }
    resp.on_hover_text(tip)
}

/// 小标签（平台 / 形式 / 管理员 这类一到四个字的角标）
fn chip(ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) {
    let galley =
        ui.painter()
            .layout_no_wrap(text.to_string(), FontId::proportional(theme::fs(9.8)), fg);
    let pad = 5.0 * theme::scale();
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(galley.size().x + pad * 2.0, theme::fs(15.5)),
        Sense::hover(),
    );
    ui.painter().rect_filled(rect, CornerRadius::same(4), bg);
    ui.painter().galley(
        egui::pos2(rect.left() + pad, rect.center().y - galley.size().y * 0.5),
        galley,
        fg,
    );
}

/// 单选 / 复选统一自绘成胶囊 chip（设置面板专用）。
///
/// 为什么不用原生 `ui.radio_value` / `ui.checkbox`：egui 的勾选框底取自
/// `widget_visuals.bg_fill`，而这个值**与是否勾选无关**，选中态只有勾线换个颜色，
/// 浅色主题下几乎看不出来（用户反馈"颜色太淡，视觉效果差"）。要做出
/// 「选中 = 浅绿底 + 绿边 + 深绿字」只能自绘。`radio = true` 画圆点，否则画方框 + 白勾。
fn toggle_chip(ui: &mut egui::Ui, on: bool, label: &str, radio: bool, tip: &str) -> egui::Response {
    let p = theme::pal(ui);
    let s = theme::scale();
    let fs = theme::fs(12.5);
    let mark = 13.0 * s;
    let gap = 6.0 * s;
    let pad = 10.0 * s;
    let fg0 = if on { p.accent_dark } else { p.text2 };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), FontId::proportional(fs), fg0);
    let (rect, resp) = ui.allocate_exact_size(
        egui::vec2(galley.size().x + mark + gap + pad * 2.0, 26.0 * s),
        Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let brd_off = mix(p.line, p.text2, 0.62);
        let (mut bg, mut stroke, mut fg) = if on {
            (p.accent_weak, Stroke::new(1.5 * s, p.accent), p.accent_dark)
        } else {
            (p.card, Stroke::new(1.0 * s, brd_off), p.text2)
        };
        if resp.is_pointer_button_down_on() {
            bg = if on {
                mix(p.accent_weak, p.accent, 0.30)
            } else {
                p.hover
            };
            fg = p.text;
        } else if resp.hovered() {
            bg = if on {
                mix(p.accent_weak, p.accent, 0.15)
            } else {
                p.hover
            };
            stroke = Stroke::new(
                1.0 * s,
                if on {
                    p.accent_dark
                } else {
                    mix(p.line, p.text2, 0.70)
                },
            );
            fg = p.text;
        }
        let rr = CornerRadius::same(13);
        ui.painter().rect_filled(rect, rr, bg);
        ui.painter()
            .rect_stroke(rect, rr, stroke, egui::StrokeKind::Inside);
        let c = egui::pos2(rect.left() + pad + mark * 0.5, rect.center().y);
        if radio {
            ui.painter().circle_stroke(
                c,
                mark * 0.5 - 0.5,
                Stroke::new(1.4 * s, if on { p.accent } else { brd_off }),
            );
            if on {
                ui.painter()
                    .circle_filled(c, mark * 0.5 - 3.4 * s, p.accent);
            }
        } else {
            let boxed = egui::Rect::from_center_size(c, egui::vec2(mark, mark));
            let br = CornerRadius::same(4);
            ui.painter()
                .rect_filled(boxed, br, if on { p.accent } else { p.card });
            ui.painter().rect_stroke(
                boxed,
                br,
                Stroke::new(1.4 * s, if on { p.accent } else { brd_off }),
                egui::StrokeKind::Inside,
            );
            if on {
                let h = mark * 0.5;
                ui.painter().add(egui::Shape::line(
                    vec![
                        egui::pos2(boxed.left() + h * 0.42, boxed.center().y),
                        egui::pos2(boxed.center().x - h * 0.08, boxed.bottom() - h * 0.55),
                        egui::pos2(boxed.right() - h * 0.35, boxed.top() + h * 0.52),
                    ],
                    Stroke::new(2.0 * s, Color32::WHITE),
                ));
            }
        }
        let txt = ui
            .painter()
            .layout_no_wrap(label.to_string(), FontId::proportional(fs), fg);
        ui.painter().galley(
            egui::pos2(
                rect.left() + pad + mark + gap,
                rect.center().y - txt.size().y * 0.5,
            ),
            txt,
            fg,
        );
    }
    if tip.is_empty() {
        resp
    } else {
        resp.on_hover_text(tip)
    }
}

/// 选区 → `text` 的字节区间；空选区返回 `None`。`insert_at` 是"插入点"（无选区时的光标处）。
///
/// 不用 `CharIndex` 换算：`CCursorRange::slice_str` 返回的本来就是 `text` 的一个子切片，
/// 直接拿两个指针相减就是字节偏移，中文 / emoji 也不会错。
fn sel_bytes(text: &str, r: &egui::text::CCursorRange) -> (Option<(usize, usize)>, usize) {
    let s = r.slice_str(text);
    let start = s.as_ptr() as usize - text.as_ptr() as usize;
    let end = start + s.len();
    let span = if start < end {
        Some((start, end))
    } else {
        None
    };
    (span, start)
}

/// 带鼠标右键菜单的文本输入框（单行 / 多行都用这个）。
///
/// egui 0.38 的 `TextEdit` 已经没有自带右键菜单了（早年的 `context_menu` 字段被移除），
/// 不自己挂菜单就只剩 Ctrl+C / Ctrl+V 可用。菜单项：剪切 / 复制 / 粘贴 / 全选 / 清空，
/// 可用性与系统标准菜单一致（无选区时剪切、复制灰掉；剪贴板读不到时粘贴灰掉）。
fn text_field(
    ui: &mut egui::Ui,
    text: &mut String,
    single_line: bool,
    width: f32,
    rows: usize,
    hint: &str,
) -> egui::Response {
    let p = theme::pal(ui);
    te_field(ui, text, None, |b| {
        let te = if single_line {
            egui::TextEdit::singleline(b)
        } else {
            egui::TextEdit::multiline(b).desired_rows(rows)
        };
        te.desired_width(width)
            .background_color(p.inner)
            .hint_text(hint)
    })
}

/// `add_sized([available_width() - minus, height])` 那条最常见路径的便捷包装
/// （自己先算宽度，避免调用点 `ui` 被二次借用）。
fn te_full(
    ui: &mut egui::Ui,
    text: &mut String,
    height: f32,
    minus: f32,
    build: impl for<'a> FnOnce(&'a mut String) -> egui::TextEdit<'a>,
) -> egui::Response {
    let w = (ui.available_width() - minus).max(60.0);
    te_field(ui, text, Some(egui::vec2(w, height)), build)
}

/// 任意 `TextEdit` + 右键菜单 + 可选固定尺寸（`add_sized` 那条路）。
///
/// `build` 负责构造控件本身（单行/多行、password、hint…都能走），菜单只在
/// `te_field` 里实现一份，避免十几个调用点各写一遍。
fn te_field(
    ui: &mut egui::Ui,
    text: &mut String,
    size: Option<egui::Vec2>,
    build: impl for<'a> FnOnce(&'a mut String) -> egui::TextEdit<'a>,
) -> egui::Response {
    let resp = match size {
        Some(sz) => ui.add_sized(sz, build(text)),
        None => ui.add(build(text)),
    };
    let id = resp.id;

    // 剪贴板每帧在菜单里读一次（菜单只活一帧，代价可忽略）
    let clip = crate::clip::read_text();

    resp.context_menu(|ui| {
        ui.set_min_width(96.0);
        // 选区存在 TextEdit 的 own memory 里（每帧 store），这里 load 出来即当前态
        let st = egui::widgets::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
        let (span, insert_at) = match st.cursor.char_range() {
            Some(r) => sel_bytes(text, &r),
            None => (None, text.len()),
        };
        // 每次改动后把光标放到"插入内容末尾"，再存回 state 让本帧之后的输入接着走。
        // `TextEditState::store` 是消耗 self 的，所以先 clone 再存，保留本地 st 供后续分支用。
        let put_cursor = |st: &egui::widgets::text_edit::TextEditState,
                          text: &str,
                          at: usize,
                          ctx: &egui::Context| {
            let mut ns = st.clone();
            ns.cursor.set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(text[..at].chars().count()),
            )));
            ns.store(ctx, id);
        };

        if ui
            .add_enabled(span.is_some(), egui::Button::new("剪切"))
            .clicked()
            && let Some((a, b)) = span
        {
            ui.ctx().copy_text(text[a..b].to_string());
            text.replace_range(a..b, "");
            put_cursor(&st, text, a, ui.ctx());
            ui.close();
        }
        if ui
            .add_enabled(span.is_some(), egui::Button::new("复制"))
            .clicked()
            && let Some((a, b)) = span
        {
            ui.ctx().copy_text(text[a..b].to_string());
            ui.close();
        }
        let can_paste = clip.as_deref().map(|s| !s.is_empty()).unwrap_or(false);
        if ui
            .add_enabled(can_paste, egui::Button::new("粘贴"))
            .clicked()
            && let Some(paste) = clip.as_deref().filter(|s| !s.is_empty())
        {
            let (a, b) = span.unwrap_or((insert_at, insert_at));
            text.replace_range(a..b, paste);
            put_cursor(&st, text, a + paste.len(), ui.ctx());
            ui.close();
        }
        ui.separator();
        if ui.button("全选").clicked() {
            let mut ns = st.clone();
            ns.cursor
                .set_char_range(Some(egui::text::CCursorRange::select_all_str(
                    text.as_str(),
                )));
            ns.store(ui.ctx(), id);
            ui.ctx().memory_mut(|m| m.request_focus(id));
            ui.close();
        }
        if ui
            .add_enabled(!text.is_empty(), egui::Button::new("清空"))
            .clicked()
        {
            text.clear();
            put_cursor(&st, text, 0, ui.ctx());
            ui.close();
        }
    });
    resp
}

/// 顶栏"下载"按钮：有任务时浅绿底 + 底部细进度 + 右上角数字角标，点开下载中心。
///
/// v1.46：角标只表示"还没落地的事"——进行中显示进行中数（绿），全部结束但有失败时
/// 显示失败数（警示色），都成功就**不显示数字**（以前这时显示已完成条数，下完了数字不动）。
fn download_button(
    ui: &mut egui::Ui,
    p: theme::Palette,
    active: usize,
    bad: usize,
    frac: f32,
    tip: &str,
) -> egui::Response {
    let s = theme::scale();
    // v1.77：热区与旁边几个图标按钮同为 `HIT_ICON`（32×32）——原来是 30×26，
    // 比同行矮 6 px，`right_to_left + Align::Center` 只在放置时按当行高居中，
    // 行高后来被 32 高的图标撑大，先放的它就一直偏上，看着跟别的按钮不在一条线上。
    let side = theme::hit(theme::HIT_ICON);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), Sense::click());
    if ui.is_rect_visible(rect) {
        let live = active > 0;
        let bg = if resp.hovered() {
            if live {
                mix(p.accent_weak, p.accent, 0.16)
            } else {
                p.hover
            }
        } else if live {
            p.accent_weak
        } else {
            Color32::TRANSPARENT
        };
        if bg.a() > 0 {
            ui.painter()
                .rect_filled(rect, CornerRadius::same((8.0 * s) as u8), bg);
        }
        let c = if live {
            p.accent_dark
        } else if resp.hovered() {
            p.text
        } else {
            p.text2
        };
        // v1.77：图标在热区里垂直居中（原来固定上移 1.2 px，是为了给底部进度条让位，
        // 但没任务时进度条并不画，白挪一格，跟旁边几个图标对不齐）；这里的 1.0 px
        // 只是抵消 `Icon::Download` 形状本身偏下的视觉重心。
        paint_glyph(
            ui.painter(),
            egui::pos2(rect.center().x, rect.center().y - 1.0 * s),
            6.6 * s,
            Icon::Download,
            c,
        );
        if live {
            let track = Rect::from_min_max(
                egui::pos2(rect.left() + 7.0 * s, rect.bottom() - 4.2 * s),
                egui::pos2(rect.right() - 7.0 * s, rect.bottom() - 2.8 * s),
            );
            ui.painter().rect_filled(track, 1.0, p.line);
            if frac > 0.0 {
                let mut got = track;
                got.set_width((track.width() * frac.clamp(0.0, 1.0)).max(1.5));
                ui.painter().rect_filled(got, 1.0, p.accent);
            }
        }
        // v1.46：进行中 → 绿角标显示进行中数；结束但有失败 → 警示色显示失败数；否则不显示
        let n = if live { active } else { bad };
        if n > 0 {
            let galley = ui.painter().layout_no_wrap(
                n.to_string(),
                FontId::proportional(theme::fs(8.6)),
                Color32::WHITE,
            );
            let rad = (galley.size().x.max(galley.size().y) * 0.5 + 3.0 * s).max(7.0 * s);
            let ctr = egui::pos2(rect.right() - rad * 0.55, rect.top() + rad * 0.6);
            ui.painter()
                .circle_filled(ctr, rad, if live { p.accent } else { p.warn });
            // 一圈底色描边：角标压在顶栏按钮边上时不会和旁边的绿胶囊糊在一起
            ui.painter()
                .circle_stroke(ctr, rad, Stroke::new(1.4 * s, p.canvas));
            ui.painter().galley(
                egui::pos2(ctr.x - galley.size().x * 0.5, ctr.y - galley.size().y * 0.5),
                galley,
                Color32::WHITE,
            );
        }
    }
    resp.on_hover_text(tip)
}

/// 对比面板的一组（v1.32）：标题 + 计数 + 逐行
fn cmp_group(
    ui: &mut egui::Ui,
    p: theme::Palette,
    title: &str,
    rows: &[crate::compare::Row],
    show_ver: bool,
) {
    if rows.is_empty() {
        return;
    }
    ui.add_space(7.0);
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(title)
                .size(theme::fs(11.5))
                .strong()
                .color(p.text),
        );
        ui.label(
            egui::RichText::new(rows.len().to_string())
                .size(theme::fs(10.5))
                .color(p.muted),
        );
    });
    for r in rows {
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.label(
                egui::RichText::new(&r.name)
                    .size(theme::fs(11.0))
                    .color(p.text2),
            );
            if show_ver {
                ui.label(
                    egui::RichText::new(format!("{} → {}", r.ver_local, r.ver_remote))
                        .size(theme::fs(10.0))
                        .monospace()
                        .color(p.muted),
                );
            } else {
                let v = if r.ver_local.is_empty() {
                    &r.ver_remote
                } else {
                    &r.ver_local
                };
                if !v.is_empty() {
                    ui.label(
                        egui::RichText::new(format!("v{v}"))
                            .size(theme::fs(10.0))
                            .monospace()
                            .color(p.muted),
                    );
                }
                if !r.cat.is_empty() {
                    ui.label(
                        egui::RichText::new(&r.cat)
                            .size(theme::fs(9.5))
                            .color(p.muted),
                    );
                }
            }
        });
    }
}

/// 侧栏分组小标题
fn group_label(ui: &mut egui::Ui, p: theme::Palette, text: &str) {
    ui.add_space(2.0);
    ui.label(
        egui::RichText::new(text)
            .size(theme::fs(10.5))
            .color(p.muted),
    );
    ui.add_space(2.0);
}

/// 侧栏一项：图标 + 名称 + 右侧计数；选中是浅绿胶囊 + 绿字。
/// `count = None` 表示这一项不带数字（如「硬件信息」）。
fn side_item(
    ui: &mut egui::Ui,
    p: theme::Palette,
    kind: &str,
    label: &str,
    count: Option<usize>,
    selected: bool,
    // 可更新的包数（0 = 不显示角标）
    badge: usize,
) -> egui::Response {
    let s = theme::scale();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 29.0 * s), Sense::click());
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(9), p.accent_weak);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(9), p.hover);
        }
        let icon_rect = Rect::from_center_size(
            egui::pos2(rect.left() + 15.0 * s, rect.center().y),
            Vec2::splat(15.0 * s),
        );
        let icon_color = if selected { p.accent_dark } else { p.text2 };
        cat_glyph(ui.painter(), icon_rect, kind, icon_color);
        ui.painter().text(
            egui::pos2(rect.left() + 29.0 * s, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(theme::fs(12.5)),
            if selected { p.accent_dark } else { p.text },
        );
        // 角标优先占右侧，计数让位（避免两个数字叠在一起）
        let cnt_right = if badge > 0 {
            rect.right() - 30.0 * s
        } else {
            rect.right() - 6.0 * s
        };
        if let Some(n) = count {
            // v1.51：数字改成圆圈徽章（绿底白字），与顶栏同一套视觉；
            // 0 个包时退成浅灰圈，免得零值分类也挂绿点。
            let sz = badge_size(n, 17.0 * s);
            let cr =
                Rect::from_center_size(egui::pos2(cnt_right - sz.x * 0.5, rect.center().y), sz);
            paint_badge(ui.painter(), cr, n, p, 9.6);
        }
        if badge > 0 {
            // 实心上三角 + 数字，绿底浅色语义与"有新版本"一致
            let tri = 4.0 * s;
            let cx = rect.right() - 22.0 * s;
            let cy = rect.center().y - 1.0 * s;
            ui.painter().add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(cx - tri, cy + tri * 0.7),
                    egui::pos2(cx + tri, cy + tri * 0.7),
                    egui::pos2(cx, cy - tri * 0.9),
                ],
                if selected { p.accent_dark } else { p.accent },
                Stroke::NONE,
            ));
            ui.painter().text(
                egui::pos2(rect.right() - 8.0 * s, rect.center().y),
                Align2::RIGHT_CENTER,
                badge.to_string(),
                FontId::proportional(theme::fs(10.0)),
                if selected { p.accent_dark } else { p.accent },
            );
        }
    }
    resp
}

/// 分类线性图标：16×16 格子里用最基本的几何图形拼，保证任何 DPI 都清晰且零字体依赖
fn cat_glyph(painter: &egui::Painter, r: Rect, kind: &str, c: Color32) {
    let st = Stroke::new(1.3, c);
    let p = |x: f32, y: f32| egui::pos2(r.left() + x * r.width(), r.top() + y * r.height());
    let rr = CornerRadius::same(2);
    match kind {
        "~fav" => {
            // 五角星
            let mut pts = Vec::with_capacity(11);
            for i in 0..11 {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 5.0;
                let rad = if i % 2 == 0 { 0.5 } else { 0.21 };
                pts.push(p(0.5 + rad * a.cos(), 0.5 + rad * a.sin()));
            }
            painter.add(egui::Shape::line(pts, st));
        }
        "~recent" => {
            // 时钟：圆 + 两根指针
            painter.circle_stroke(r.center(), r.width() * 0.46, st);
            painter.line_segment([r.center(), p(0.5, 0.24)], st);
            painter.line_segment([r.center(), p(0.72, 0.58)], st);
        }
        "~hw" => {
            // 芯片：方框 + 四边引脚 + 中间小方块
            painter.rect_stroke(
                Rect::from_min_max(p(0.18, 0.18), p(0.82, 0.82)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            painter.rect_filled(
                Rect::from_min_max(p(0.38, 0.38), p(0.62, 0.62)),
                CornerRadius::same(1),
                c,
            );
            for k in [0.32f32, 0.5, 0.68] {
                painter.line_segment([p(k, 0.0), p(k, 0.18)], st);
                painter.line_segment([p(k, 0.82), p(k, 1.0)], st);
                painter.line_segment([p(0.0, k), p(0.18, k)], st);
                painter.line_segment([p(0.82, k), p(1.0, k)], st);
            }
        }
        "all" => {
            // 四宫格
            let g = 0.12;
            let s = (1.0 - g) / 2.0;
            for (i, j) in [(0.0f32, 0.0f32), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)] {
                let x = i * (s + g);
                let y = j * (s + g);
                painter.rect_filled(
                    Rect::from_min_max(p(x, y), p(x + s, y + s)),
                    CornerRadius::same(1),
                    c,
                );
            }
        }
        "cat_system" => {
            // 显示器 + 底座
            painter.rect_stroke(
                Rect::from_min_max(p(0.02, 0.12), p(0.98, 0.74)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            painter.line_segment([p(0.5, 0.74), p(0.5, 0.9)], st);
            painter.line_segment([p(0.28, 0.92), p(0.72, 0.92)], st);
        }
        "cat_optimize" => {
            // 闪电
            painter.add(egui::Shape::line(
                vec![
                    p(0.58, 0.02),
                    p(0.24, 0.54),
                    p(0.48, 0.54),
                    p(0.42, 0.98),
                    p(0.78, 0.44),
                    p(0.52, 0.44),
                ],
                st,
            ));
        }
        "cat_hardware" => {
            // 芯片：方框 + 四边引脚
            painter.rect_stroke(
                Rect::from_min_max(p(0.22, 0.22), p(0.78, 0.78)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            for t in [0.36f32, 0.64] {
                painter.line_segment([p(t, 0.02), p(t, 0.22)], st);
                painter.line_segment([p(t, 0.78), p(t, 0.98)], st);
                painter.line_segment([p(0.02, t), p(0.22, t)], st);
                painter.line_segment([p(0.78, t), p(0.98, t)], st);
            }
        }
        "cat_file" => {
            // 文件夹
            painter.rect_stroke(
                Rect::from_min_max(p(0.04, 0.28), p(0.96, 0.9)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            painter.add(egui::Shape::line(
                vec![
                    p(0.04, 0.44),
                    p(0.04, 0.2),
                    p(0.4, 0.2),
                    p(0.5, 0.28),
                    p(0.04, 0.28),
                ],
                st,
            ));
        }
        "cat_network" => {
            // 地球：圆 + 赤道 + 经线
            painter.circle_stroke(r.center(), r.width() * 0.47, st);
            painter.line_segment([p(0.04, 0.5), p(0.96, 0.5)], st);
            painter.add(egui::Shape::line(
                vec![
                    p(0.5, 0.03),
                    p(0.28, 0.5),
                    p(0.5, 0.97),
                    p(0.72, 0.5),
                    p(0.5, 0.03),
                ],
                Stroke::new(1.1, c),
            ));
        }
        "cat_media" => {
            // 播放三角 + 圆环
            painter.circle_stroke(r.center(), r.width() * 0.47, st);
            painter.add(egui::Shape::convex_polygon(
                vec![p(0.4, 0.3), p(0.4, 0.7), p(0.72, 0.5)],
                c,
                Stroke::NONE,
            ));
        }
        "cat_image" => {
            // 画框 + 小山 + 太阳
            painter.rect_stroke(
                Rect::from_min_max(p(0.04, 0.14), p(0.96, 0.86)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            painter.circle_filled(p(0.72, 0.34), r.width() * 0.08, c);
            painter.add(egui::Shape::line(
                vec![
                    p(0.1, 0.78),
                    p(0.36, 0.48),
                    p(0.56, 0.7),
                    p(0.68, 0.58),
                    p(0.9, 0.78),
                ],
                Stroke::new(1.1, c),
            ));
        }
        "cat_dev" => {
            // 尖括号 < >
            painter.add(egui::Shape::line(
                vec![p(0.34, 0.18), p(0.08, 0.5), p(0.34, 0.82)],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![p(0.66, 0.18), p(0.92, 0.5), p(0.66, 0.82)],
                st,
            ));
            painter.line_segment([p(0.56, 0.2), p(0.44, 0.8)], Stroke::new(1.1, c));
        }
        "cat_office" => {
            // 文档 + 三行字
            painter.rect_stroke(
                Rect::from_min_max(p(0.16, 0.04), p(0.84, 0.96)),
                rr,
                st,
                egui::StrokeKind::Inside,
            );
            for y in [0.3f32, 0.5, 0.7] {
                let right = if y > 0.6 { 0.62 } else { 0.7 };
                painter.line_segment([p(0.3, y), p(right, y)], Stroke::new(1.1, c));
            }
        }
        "cat_security" => {
            // 盾 + 勾
            painter.add(egui::Shape::line(
                vec![
                    p(0.5, 0.03),
                    p(0.9, 0.2),
                    p(0.9, 0.52),
                    p(0.5, 0.97),
                    p(0.1, 0.52),
                    p(0.1, 0.2),
                    p(0.5, 0.03),
                ],
                st,
            ));
            painter.add(egui::Shape::line(
                vec![p(0.32, 0.5), p(0.46, 0.65), p(0.7, 0.36)],
                Stroke::new(1.3, c),
            ));
        }
        "cat_other" => {
            // 三点
            for y in [0.24f32, 0.5, 0.76] {
                painter.circle_filled(p(0.5, y), r.width() * 0.09, c);
            }
        }
        _ => {
            painter.circle_stroke(r.center(), r.width() * 0.42, st);
        }
    }
}

/// 首页的一张信息卡
fn hw_card(ui: &mut egui::Ui, title: &str, min_h: f32, body: impl FnOnce(&mut egui::Ui)) {
    let p = theme::pal(ui);
    theme::card(p).show(ui, |ui| {
        ui.set_width(ui.available_width());
        if min_h > 0.0 {
            ui.set_min_height(min_h);
        }
        ui.horizontal(|ui| {
            // 标题前一个小色块，替代参考图里的绿色图标块，零额外资源
            let (r, _) = ui.allocate_exact_size(Vec2::splat(4.0), Sense::hover());
            ui.painter().rect_filled(r, CornerRadius::same(2), p.accent);
            ui.label(
                egui::RichText::new(title)
                    .strong()
                    .size(theme::fs(13.0))
                    .color(p.text),
            );
        });
        ui.add_space(4.0);
        body(ui);
    });
}

/// v1.50：`hw_pair` 的一栏——标题、内容高度、内容闭包
type HwCard<'a> = (&'a str, f32, &'a dyn Fn(&mut egui::Ui));

/// v1.51：圆圈数字徽章——"这个分类下有几个软件"用绿底白字的圆角胶囊回答，
/// 比一行灰字数字醒目得多（需求方：数字用圆圈包围、用鲜艳颜色）。
/// 一位数是正圆，两位及以上会长成胶囊，不把数字挤到边。
fn badge_size(n: usize, base: f32) -> Vec2 {
    let d = base;
    let digits = n.to_string().len() as f32;
    let w = if digits >= 2.0 {
        (d * 0.60 * digits + d * 0.55).max(d)
    } else {
        d
    };
    Vec2::new(w, d)
}

/// v1.51：顶栏那枚徽章（尺寸大一档，配 13.5 号分类名）
fn count_badge(ui: &mut egui::Ui, p: theme::Palette, n: usize, big: bool) -> egui::Response {
    let s = theme::scale();
    let base = if big { 21.0 } else { 17.0 } * s;
    let (rect, resp) = ui.allocate_exact_size(badge_size(n, base), Sense::hover());
    paint_badge(ui.painter(), rect, n, p, if big { 11.0 } else { 9.6 });
    resp
}

/// v1.51：画一枚数字徽章。有内容就是绿底白字的圆（鲜艳），
/// 0 个包时退成浅灰圈 + 灰字，免得一排"0"也挂满绿点抢注意力。
fn paint_badge(painter: &egui::Painter, rect: Rect, n: usize, p: theme::Palette, font: f32) {
    let r = CornerRadius::same((rect.height() * 0.5) as u8);
    let (bg, fg) = if n > 0 {
        (p.accent, egui::Color32::WHITE)
    } else {
        (p.canvas, p.muted)
    };
    painter.rect_filled(rect, r, bg);
    if n == 0 {
        painter.rect_stroke(
            rect,
            r,
            Stroke::new(1.0 * theme::scale(), p.line),
            egui::StrokeKind::Inside,
        );
    }
    painter.text(
        rect.center(),
        Align2::CENTER_CENTER,
        n.to_string(),
        FontId::proportional(theme::fs(font)),
        fg,
    );
}

/// v1.51：查询框前面那枚放大镜（纯几何绘制，不依赖字体里的符号字形）
fn paint_search_icon(painter: &egui::Painter, r: Rect, c: egui::Color32) {
    let s = theme::scale();
    let rad = r.width() * 0.30;
    let ctr = egui::pos2(
        r.center().x - r.width() * 0.06,
        r.center().y - r.height() * 0.06,
    );
    painter.circle_stroke(ctr, rad, Stroke::new(1.5 * s, c));
    let a = std::f32::consts::FRAC_PI_4;
    painter.line_segment(
        [
            egui::pos2(ctr.x + rad * a.cos(), ctr.y + rad * a.sin()),
            egui::pos2(
                ctr.x + (rad + 3.2 * s) * a.cos(),
                ctr.y + (rad + 3.2 * s) * a.sin(),
            ),
        ],
        Stroke::new(1.5 * s, c),
    );
}

/// v1.50：硬件信息页的一行两卡。两卡等宽、共用同一个内容高度，
/// 否则左右两列各行行数不一样时会一路错位成锯齿。
fn hw_pair(ui: &mut egui::Ui, l: HwCard, r: HwCard) {
    let gap = 8.0;
    let w = ((ui.available_width() - gap) / 2.0).max(160.0);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = gap;
        for (title, h, body) in [l, r] {
            ui.allocate_ui_with_layout(
                Vec2::new(w, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(w);
                    hw_card(ui, title, h, |ui| body(ui));
                },
            );
        }
    });
}

/// v1.50：一条分区容量（盘符 + 空闲/总量 + 占用条）。分区多，两个挤一行。
fn disk_row(ui: &mut egui::Ui, letter: char, free_gb: f64, total_gb: f64) {
    let p = theme::pal(ui);
    let s = theme::scale();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.add_sized(
            [16.0 * s, 16.0],
            egui::Label::new(
                egui::RichText::new(format!("{letter}:"))
                    .size(theme::fs(11.0))
                    .strong()
                    .monospace()
                    .color(p.text2),
            ),
        );
        ui.add_sized(
            [98.0 * s, 16.0],
            egui::Label::new(
                egui::RichText::new(format!("{free_gb:.0}/{total_gb:.0} GB"))
                    .size(theme::fs(10.6))
                    .color(p.muted),
            ),
        );
        let bw = (ui.available_width() - 2.0).clamp(16.0, 96.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(bw, 6.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, 3.0, p.line);
        let frac = if total_gb > 0.0 {
            (1.0 - free_gb / total_gb) as f32
        } else {
            0.0
        };
        if frac > 0.0 {
            let mut fg = rect;
            fg.set_width((rect.width() * frac).max(3.0));
            painter.rect_filled(fg, 3.0, p.accent);
        }
    });
}

/// v1.50：硬件信息页专用的键值行。左边标签定宽（56×scale），右边值自己换行，
/// 不会被长串（主板型号、物理盘名）顶到下一行错位——`kv()` 用的是
/// `horizontal_wrapped`，长值一换行就与标签分家，两列布局里特别难看。
fn kv_row(ui: &mut egui::Ui, key: &str, val: &str) {
    let p = theme::pal(ui);
    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing = Vec2::new(0.0, 0.0);
        ui.add_sized(
            [56.0 * theme::scale(), 17.0],
            egui::Label::new(
                egui::RichText::new(key)
                    .size(theme::fs(11.2))
                    .color(p.muted),
            ),
        );
        ui.add(
            egui::Label::new(egui::RichText::new(val).size(theme::fs(12.2)).color(p.text)).wrap(),
        );
    });
}

/// v1.50：显卡名去重。同一块 GPU 常被两条驱动各报一次
/// （实测 `AMD Radeon(TM) Graphics` 与 `AMD Radeon 780M Graphics`），
/// 词集是另一条子集的就丢掉——`AMD`/`Radeon`/`Graphics` 都在长名字里，
/// 短名字没有独有信息，留着只会让人以为插了两块卡。
fn dedupe_gpus(list: &[String]) -> Vec<String> {
    fn words(s: &str) -> Vec<String> {
        s.replace("(TM)", " ")
            .replace("(R)", " ")
            .split_whitespace()
            .map(|w| w.to_ascii_lowercase())
            .collect()
    }
    let mut out: Vec<String> = Vec::new();
    // 先按"词多的优先"排，这样 780M 这种带型号的留下、笼统的通用名被丢
    let mut cand: Vec<&String> = list.iter().collect();
    cand.sort_by_key(|s| std::cmp::Reverse(words(s).len()));
    for s in cand {
        let ws = words(s);
        if ws.is_empty() {
            continue;
        }
        let dup = out.iter().any(|o| {
            let ow = words(o);
            ws.iter().all(|w| ow.contains(w)) || ow.iter().all(|w| ws.contains(w))
        });
        if !dup {
            out.push(s.clone());
        }
    }
    out
}

/// 视图交互结果（渲染阶段只读，动作回到 App 里执行）
enum WallAction {
    Select(usize),
    Launch(usize),
    /// FR-05.24 展开模式：直接启动某个包里的具体程序（包下标, 程序下标）
    LaunchProg(usize, usize),
    Sort(Sort),
    /// FR-08.10：右键菜单改条目级更新策略（pos 为 visible 下标，key 为策略值）
    SetPolicy(usize, &'static str),
    /// v1.87：删除 / 仅移出清单——先弹二次确认，确认后才真动手
    AskDelete(usize, bool),
    /// 右键打开包所在目录
    OpenDir(usize),
    /// FR-09.3：为这个包记录 SHA256 聚合摘要
    Stamp(usize),
    /// FR-14.3：编辑此包
    Edit(usize),
    /// FR-05.21：打开详情抽屉
    Detail(usize),
    /// FR-05.13：收藏 / 取消收藏
    ToggleFav(usize),
    /// FR-05.6：空状态卡上的动作
    ClearSearch,
    GotoAll,
    NewPkg,
    /// v1.52 迁移：从云端拉软件包清单（appsource.json）并登记
    PullList,
    /// v1.52 迁移：从本地 json 文件导入清单
    ImportList,
    /// v1.56：把这个包挪到另一个分类（包下标, 目标分类 id）
    MoveTo(usize, String),
    /// v1.83：右键只检查并更新当前这一个包，不触发全部包更新
    CheckUpdate(usize),
}

/// FR-05.6：空状态引导卡要按"为什么空"给不同的下一步
#[derive(Clone, Copy, PartialEq)]
enum EmptyHint {
    /// 清单本身是空的（首次运行 / 只读预览）
    All,
    /// 当前分类下没有包
    Cat,
    /// 收藏视图为空
    Fav,
    /// 最近使用视图为空（一次都没启动过）
    Recent,
    /// 搜索没有命中
    Search,
}

/// FR-05.13 / FR-03.5：侧栏的两个虚拟视图（收藏 / 最近使用）。
/// 分类 id 由 `model::slug` 生成，不可能以 `~` 开头，故用前缀区分"这不是分类"。
const VIEW_FAV: &str = "~fav";
const VIEW_RECENT: &str = "~recent";
/// v1.50：硬件信息页（原「首页」）。挂在侧栏最上面的固定项，同样用 `~` 前缀，
/// 这样 `cat` 仍然是"当前看的是哪一屏"的唯一事实来源，不用再多一个 page 状态。
const VIEW_HW: &str = "~hw";

/// 条目级更新策略（缺省跟随全局）
fn policy_of(p: &Package) -> &str {
    p.extra
        .get("update_policy")
        .and_then(|v| v.as_str())
        .unwrap_or("inherit")
}

fn policy_label(key: &str) -> &'static str {
    match key {
        "auto" => "总是自动静默",
        "manual" => "只提示，不自动",
        "ignore" => "忽略，不再检查",
        _ => "跟随全局设置",
    }
}

/// FR-03.1：分类编辑弹窗（新建 / 重命名共用）
struct CatEdit {
    /// `None` = 新建；`Some(id)` = 改这个分类的名字
    id: Option<String>,
    name: String,
    /// 仅新建时用（目录编号一经落盘不再重排，改名不动它）
    dir: String,
    err: String,
}

/// 侧栏分类项上能发起的动作（先收集、出闭包再执行，避免和 `cats` 抢借用）
enum CatAct {
    New,
    Rename(String),
    Up(String),
    Down(String),
    Delete(String),
}

/// v1.87：右键菜单的一行 = 左侧几何图标 + 右侧菜单按钮。
///
/// 菜单项多了以后纯文字不好扫，所以每项前面带一个固定尺寸的图标槽位；
/// 槽位宽度一致，图标就能在纵向严格对齐。返回整行是否被点击。
fn menu_row(
    ui: &mut egui::Ui,
    p: theme::Palette,
    icon: Icon,
    label: &str,
    w: f32,
    hint: Option<&str>,
) -> bool {
    let s = theme::scale();
    let g = 20.0 * s;
    let row_h = 23.0 * s;
    // 整行自绘：图标槽固定 20，文字固定从 30 起——button 居中排版会让文字跑偏，
    // 图标和文字之间留一大块空白，看着很散
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, row_h), Sense::click());
    if ui.is_rect_visible(rect) {
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(5), p.hover);
        }
        let ic = egui::pos2(rect.left() + 6.0 * s + g / 2.0, rect.center().y);
        paint_glyph(ui.painter(), ic, 6.4 * s, icon, p.text2);
        ui.painter().text(
            egui::pos2(rect.left() + 30.0 * s, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            FontId::proportional(theme::fs(12.5)),
            p.text,
        );
    }
    if let Some(h) = hint {
        let resp = resp.clone().on_hover_text(h);
        return resp.clicked();
    }
    resp.clicked()
}

/// v1.87：右键菜单里"展开子菜单"的一行（更新策略 / 移动到分类）。
///
/// 和普通菜单项用同一套坐标：图标槽固定 20、文字从 30 起。egui 的 `menu_button`
/// 在菜单里会铺满整宽并把文字居中，所以这里把它的可用宽度压到"文字宽 + 内边距"，
/// 按钮就贴着图标，视觉上和左对齐的普通项一致，点击/悬停展开仍用原生行为。
fn menu_sub(
    ui: &mut egui::Ui,
    p: theme::Palette,
    icon: Icon,
    label: &str,
    _w: f32,
    add: impl FnOnce(&mut egui::Ui),
) {
    let s = theme::scale();
    let fs = theme::fs(12.5);
    let tw = text_w(label, fs);
    ui.horizontal(|ui| {
        let (ir, _) = ui.allocate_exact_size(egui::vec2(20.0 * s, 20.0 * s), Sense::hover());
        paint_glyph(ui.painter(), ir.center(), 6.4 * s, icon, p.text2);
        // 宽度刚好装下文字 + 按钮内边距 + 右端箭头，居中就等于靠左
        ui.scope(|ui| {
            ui.set_max_width(tw + 34.0 * s);
            ui.menu_button(egui::RichText::new(label).size(fs), add);
        });
    });
}

/// FR-08.10 + FR-14.5 的界面入口：任意视图右键一张卡片/一行，
/// 可打开包目录、改条目级更新策略、删除（进回收站 / 只清清单）。
fn card_menu(
    resp: egui::Response,
    pos: usize,
    pkg: &Package,
    cats: &[model::Category],
    action: &mut Option<WallAction>,
) {
    let cur = policy_of(pkg);
    let s = theme::scale();
    // 菜单统一宽度：图标槽 + 文字，行与行之间才对得齐
    let mw = 250.0 * s;
    resp.context_menu(|ui| {
        let p = theme::pal(ui);
        if menu_row(
            ui,
            p,
            Icon::Refresh,
            "检测更新",
            mw,
            Some("仅检查并更新这一个软件包，不影响其它包"),
        ) {
            *action = Some(WallAction::CheckUpdate(pos));
            ui.close();
        }
        ui.separator();
        if menu_row(
            ui,
            p,
            Icon::Star,
            if pkg.favorite {
                "取消收藏"
            } else {
                "加入收藏"
            },
            mw,
            None,
        ) {
            *action = Some(WallAction::ToggleFav(pos));
            ui.close();
        }
        if menu_row(
            ui,
            p,
            Icon::Folder,
            "打开所在目录",
            mw,
            Some("在资源管理器打开这个软件包所在的目录"),
        ) {
            *action = Some(WallAction::OpenDir(pos));
            ui.close();
        }
        if menu_row(
            ui,
            p,
            Icon::Target,
            if pkg.extra.get("sha256").is_some() {
                "重算校验值（SHA256）"
            } else {
                "记录校验值（SHA256）"
            },
            mw,
            Some("对包目录里所有文件算一个聚合摘要，之后可用「扫描损坏文件」发现改动或缺失"),
        ) {
            *action = Some(WallAction::Stamp(pos));
            ui.close();
        }
        ui.separator();
        // 子菜单标题也用 menu_sub：图标/文字与普通菜单项同一套坐标，
        // 里面的子菜单按钮留空标签、铺满整行，所以文字是左对齐的
        menu_sub(ui, p, Icon::Gear, "更新策略", mw, |ui| {
            for key in ["inherit", "auto", "manual", "ignore"] {
                if ui.selectable_label(cur == key, policy_label(key)).clicked() {
                    *action = Some(WallAction::SetPolicy(pos, key));
                    ui.close();
                }
            }
        });
        // v1.56：分类记错了（或新建时选错）不用重建包——直接挪，文件也跟着走
        menu_sub(ui, p, Icon::Folder, "移动到分类", mw, |ui| {
            let mut shown = 0;
            for c in cats {
                if c.id == pkg.category_id {
                    continue;
                }
                if ui.button(&c.name).clicked() {
                    *action = Some(WallAction::MoveTo(pos, c.id.clone()));
                    ui.close();
                }
                shown += 1;
            }
            if shown == 0 {
                ui.label(egui::RichText::new("还没有别的分类").small());
            }
        });
        if menu_row(ui, p, Icon::Doc, "查看详情", mw, None) {
            *action = Some(WallAction::Detail(pos));
            ui.close();
        }
        if menu_row(ui, p, Icon::Note, "编辑…", mw, None) {
            *action = Some(WallAction::Edit(pos));
            ui.close();
        }
        ui.separator();
        if menu_row(ui, p, Icon::Trash, "删除（移入回收站，可撤销）", mw, None) {
            *action = Some(WallAction::AskDelete(pos, false));
            ui.close();
        }
        if menu_row(ui, p, Icon::Minus, "仅从清单移除（保留文件）", mw, None) {
            *action = Some(WallAction::AskDelete(pos, true));
            ui.close();
        }
    });
}

/// 统一 exe 路径写法，用来判重（大小写、分隔符、前导 ./ 都不算差别）
fn norm_exe(s: &str) -> String {
    s.trim()
        .trim_start_matches("./")
        .replace('\\', "/")
        .to_ascii_lowercase()
}

/// 扫描包目录里的 exe/msi，返回相对路径（`bin/app.exe` 这种写法，最多往下四层，
/// 跳过 `_` / `.` 开头的隐藏目录——`_backup`、`_win-arm64` 变体里的东西不算主程序）
///
/// v1.84：遍历与后缀判定都交给 `payload::collect`，这里只负责"绝对路径 → 相对写法 + 排序"。
fn scan_exes(dir: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = crate::payload::collect(dir, 4, true)
        .iter()
        .map(|p| {
            p.strip_prefix(dir)
                .unwrap_or(p)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    out.sort();
    out
}

/// 程序来源的中文名（下拉框用）
fn src_name(t: &str) -> &'static str {
    match t {
        "github" => "GitHub 上游",
        "direct" => "第三方直链",
        "bundle" => "随包更新",
        "manual" => "手工添加",
        _ => "无源（孤本）",
    }
}

/// FR-01.4：探测数据目录能否写（用一个临时文件试，不长期占盘）
fn probe_writable(root: &std::path::Path) -> bool {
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

/// 详情面板里的小节标题
fn section(ui: &mut egui::Ui, p: theme::Palette, text: &str) {
    // v1.37：分区标题左侧一条 3 px 绿色竖条——抽屉里小节一多，
    // 光靠字号区分层次不够，一眼扫过去要能看出"这里是新的一段"。
    let s = theme::scale();
    let galley = ui.painter().layout_no_wrap(
        text.to_string(),
        FontId::proportional(theme::fs(13.0)),
        p.text,
    );
    let bar_w = 3.0 * s;
    let gap = 6.0 * s;
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(bar_w + gap + galley.size().x, galley.size().y.max(13.0 * s)),
        Sense::hover(),
    );
    let bar = Rect::from_center_size(
        egui::pos2(rect.left() + bar_w * 0.5, rect.center().y),
        egui::vec2(bar_w, galley.size().y * 1.05),
    );
    ui.painter()
        .rect_filled(bar, CornerRadius::same(2), p.accent);
    ui.painter().galley(
        egui::pos2(
            rect.left() + bar_w + gap,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        p.text,
    );
}

/// 程序来源的中文短标签（FR-14.4：每个 exe 必须有显式来源）
fn source_label(prog: &Program) -> &'static str {
    match prog
        .extra
        .get("source")
        .and_then(|v| v.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("none")
    {
        "github" => "GitHub 上游",
        "bundle" => "随包更新",
        "manual" => "手工",
        _ => "无源",
    }
}

/// 启动参数切分：空格分隔，双引号内的空格保留（`--path "C:/a b"` → 2 个参数）
fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut touched = false;
    for c in s.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                touched = true;
            }
            ' ' | '\t' if !quoted => {
                if touched || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    touched = false;
                }
            }
            _ => {
                cur.push(c);
                touched = true;
            }
        }
    }
    if touched || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 详情抽屉宽度（默认 320，落 `settings.extra.detail_width`）
fn prefs_detail_width(prefs: &Settings) -> f32 {
    prefs
        .extra
        .get("detail_width")
        .and_then(|v| v.as_f64())
        .map(|v| v as f32)
        .unwrap_or(320.0)
}

/// 详细列表的数据列（名称列宽按窗口自适应，不计入这里）
const DETAIL_COLS: [(&str, f32); 7] = [
    ("版本", 82.0),
    ("分类", 94.0),
    ("程序", 52.0),
    ("大小", 88.0),
    ("来源", 78.0),
    ("更新时间", 92.0),
    ("最近启动", 92.0),
];
/// 各列是否可点排序：分类/来源不是可比值，只做展示
const DETAIL_SORT: [Option<Sort>; 7] = [
    Some(Sort::Version),
    None,
    Some(Sort::Programs),
    Some(Sort::Size),
    None,
    Some(Sort::Updated),
    Some(Sort::Launched),
];
const ROW_PAD_L: f32 = 8.0;

/// 四种视图的只读渲染：不碰 `&mut App`，动作通过返回值交给调用方
/// FR-05.6：空状态引导卡。空列表最容易让人不知道下一步干什么，
/// 所以这里不光是"没东西"，而是给出和当前视图对得上的两个动作。
fn empty_state(ui: &mut egui::Ui, hint: EmptyHint, action: &mut Option<WallAction>) {
    let p = theme::pal(ui);
    let s = theme::scale();
    let (title, desc) = match hint {
        // v1.52：空库最常见的原因不再是"忘了拖 exe"，而是**换了台电脑**——
        // 主文案直接指向迁移（只拷 exe + 一份清单就能整库回来）。
        EmptyHint::All => (
            "清单是空的：把旧电脑的软件带过来",
            "只拷了 exe 也没关系：拉取云端清单，或导入离线清单文件即可。",
        ),
        EmptyHint::Cat => (
            "这个分类下还没有软件",
            "拖入 exe 会登记到当前分类；已有条目右键「编辑」可改分类。",
        ),
        EmptyHint::Fav => (
            "还没有收藏的软件",
            "在卡片上右键「加入收藏」，收藏是跨分类的快捷入口。",
        ),
        EmptyHint::Recent => (
            "还没有启动记录",
            "双击卡片启动一次，这里就按最近使用倒序排列。",
        ),
        EmptyHint::Search => (
            "没有匹配的软件",
            "名称、标签、说明都能搜，中文名支持拼音首字母（如 wlgj）。",
        ),
    };

    ui.add_space(28.0 * s);
    ui.vertical_centered(|ui| {
        let w = 420.0 * s;
        let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 150.0 * s), egui::Sense::hover());
        ui.painter().rect_filled(rect, 14.0, p.card);
        ui.painter().rect_stroke(
            rect,
            14.0,
            Stroke::new(1.0, p.line),
            egui::StrokeKind::Inside,
        );
        // 图标：一个虚线框里的加号，暗示"这里能放东西"
        let ic = Rect::from_center_size(
            egui::pos2(rect.center().x, rect.top() + 38.0 * s),
            Vec2::splat(26.0 * s),
        );
        ui.painter().rect_stroke(
            ic,
            7.0,
            Stroke::new(1.4, p.accent),
            egui::StrokeKind::Inside,
        );
        ui.painter().line_segment(
            [
                egui::pos2(ic.center().x - 6.0 * s, ic.center().y),
                egui::pos2(ic.center().x + 6.0 * s, ic.center().y),
            ],
            Stroke::new(1.4, p.accent),
        );
        ui.painter().line_segment(
            [
                egui::pos2(ic.center().x, ic.center().y - 6.0 * s),
                egui::pos2(ic.center().x, ic.center().y + 6.0 * s),
            ],
            Stroke::new(1.4, p.accent),
        );
        ui.painter().text(
            egui::pos2(rect.center().x, rect.top() + 66.0 * s),
            Align2::CENTER_CENTER,
            title,
            FontId::proportional(theme::fs(13.5)),
            p.text,
        );
        ui.painter().text(
            egui::pos2(rect.center().x, rect.top() + 88.0 * s),
            Align2::CENTER_CENTER,
            desc,
            FontId::proportional(theme::fs(11.0)),
            p.muted,
        );

        // 动作按钮：压在卡片底部中间
        let by = rect.top() + 116.0 * s;
        let bw = 96.0 * s;
        let bh = 26.0 * s;
        let labels: Vec<(&str, WallAction)> = match hint {
            EmptyHint::Search => vec![("清空搜索", WallAction::ClearSearch)],
            EmptyHint::Fav | EmptyHint::Recent => vec![("看全部软件", WallAction::GotoAll)],
            EmptyHint::Cat => vec![("新建软件包…", WallAction::NewPkg)],
            EmptyHint::All => vec![
                ("拉取清单", WallAction::PullList),
                ("导入清单…", WallAction::ImportList),
                ("新建软件包…", WallAction::NewPkg),
            ],
        };
        let total = labels.len() as f32 * bw + (labels.len() as f32 - 1.0) * 8.0 * s;
        let mut x = rect.center().x - total * 0.5;
        // v1.73：只有一个动作时它就是这个页面的主操作（分类为空 →「新建软件包…」），
        // 多个动作并存时仍只让「拉取清单 / 清空搜索」当主按钮，保持层级。
        let solo = labels.len() == 1;
        for (label, act) in labels {
            let r = Rect::from_min_size(egui::pos2(x, by), egui::vec2(bw, bh));
            let id = ui.scope_id().with(("empty_act", label));
            let resp = ui.interact(r, id, Sense::click());
            // v1.52：空库时"拉取清单"才是主推动作（一次把整库搬回来），
            // 新建单个包退成次级——空清单上最常见的意图是"恢复"，不是"加一个新的"。
            let primary = matches!(act, WallAction::PullList | WallAction::ClearSearch)
                || (solo && matches!(act, WallAction::NewPkg));
            // v1.74：次级也走浅绿底 + 深绿字（与普通按钮同一套），白底灰字不再出现
            ui.painter().rect_filled(
                r,
                8.0,
                if resp.hovered() {
                    if primary {
                        p.accent_dark
                    } else {
                        mix(p.accent_weak, p.accent, 0.18)
                    }
                } else if primary {
                    p.accent
                } else {
                    p.accent_weak
                },
            );
            ui.painter().text(
                r.center(),
                Align2::CENTER_CENTER,
                label,
                FontId::proportional(theme::fs(11.5)),
                if primary {
                    Color32::WHITE
                } else {
                    p.accent_dark
                },
            );
            if resp.clicked() {
                *action = Some(act);
            }
            x += bw + 8.0 * s;
        }
    });
    ui.add_space(20.0 * s);
}

#[allow(clippy::too_many_arguments)]
fn draw_wall(
    ui: &mut egui::Ui,
    catalog: &Catalog,
    icons: &HashMap<(usize, u32), Option<egui::TextureHandle>>,
    visible: &[usize],
    view: View,
    sort: Sort,
    sort_desc: bool,
    disp: f32,
    px: u32,
    sel: Option<usize>,
    updated: &std::collections::HashSet<String>,
    // FR-05.24 展开模式：多程序包按程序平铺
    expand: bool,
    empty: EmptyHint,
) -> Option<WallAction> {
    let mut action: Option<WallAction> = None;
    // 字号缩放：卡片、列宽、行高跟着长，图标仍是用户选的物理像素
    let s = theme::scale();

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.add_space(6.0);

            if visible.is_empty() {
                empty_state(ui, empty, &mut action);
                return;
            }

            match view {
                // ① 大图标：网格，仅名称（FR-05.15 三档尺寸）
                View::Large => {
                    let card_w = (match disp.round() as u32 {
                        64 => 88.0,
                        32 => 64.0,
                        _ => 76.0,
                    } * s)
                        .max(disp + 24.0);
                    let card_h = disp + 32.0 * s;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(16.0 * s, 20.0 * s);
                        for (pos, &idx) in visible.iter().enumerate() {
                            let pkg = &catalog.packages[idx];
                            // FR-05.24 展开模式：多程序包把每个程序平铺成独立图标，双击直接启动它
                            if expand && pkg.programs.len() > 1 {
                                for (pi, prog) in pkg.programs.iter().enumerate() {
                                    let tex = icons.get(&(idx, px)).and_then(|o| o.as_ref());
                                    let resp = icon_card(
                                        ui,
                                        card_w,
                                        card_h,
                                        disp,
                                        &prog.name,
                                        &pkg.id,
                                        0,
                                        false,
                                        sel == Some(pos),
                                        tex,
                                        updated.contains(&pkg.id),
                                        pkg.stop_update(),
                                    );
                                    if resp.double_clicked() {
                                        action = Some(WallAction::LaunchProg(pos, pi));
                                    } else if resp.clicked() {
                                        action = Some(WallAction::Select(pos));
                                    }
                                    paint_ref_badge(ui, resp.rect, pkg);
                                    card_menu(resp, pos, pkg, &catalog.categories, &mut action);
                                }
                                continue;
                            }
                            let tex = icons.get(&(idx, px)).and_then(|o| o.as_ref());
                            let resp = icon_card(
                                ui,
                                card_w,
                                card_h,
                                disp,
                                &pkg.name,
                                &pkg.id,
                                pkg.programs.len(),
                                pkg.favorite,
                                sel == Some(pos),
                                tex,
                                updated.contains(&pkg.id),
                                pkg.stop_update(),
                            );
                            if resp.double_clicked() {
                                action = Some(WallAction::Launch(pos));
                            } else if resp.clicked() {
                                action = Some(WallAction::Select(pos));
                            }
                            paint_ref_badge(ui, resp.rect, pkg);
                            card_menu(resp, pos, pkg, &catalog.categories, &mut action);
                        }
                    });
                }

                // ② 小图标 + 简介：横向卡片，名称 + 两行简介
                View::Small => {
                    let card_w = 236.0 * s;
                    let card_h = 66.0 * s;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(12.0 * s, 12.0 * s);
                        for (pos, &idx) in visible.iter().enumerate() {
                            let pkg = &catalog.packages[idx];
                            let tex = icons.get(&(idx, px)).and_then(|o| o.as_ref());
                            let resp = desc_card(
                                ui,
                                card_w,
                                card_h,
                                disp,
                                &pkg.name,
                                &pkg.id,
                                &pkg.description,
                                pkg.programs.len(),
                                pkg.favorite,
                                sel == Some(pos),
                                tex,
                                updated.contains(&pkg.id),
                                pkg.stop_update(),
                            );
                            if resp.double_clicked() {
                                action = Some(WallAction::Launch(pos));
                            } else if resp.clicked() {
                                action = Some(WallAction::Select(pos));
                            }
                            paint_ref_badge(ui, resp.rect, pkg);
                            card_menu(resp, pos, pkg, &catalog.categories, &mut action);
                        }
                    });
                }

                // ③ 详细列表：多列，表头可点排序
                View::Detail => {
                    let total = ui.available_width();
                    // 与 list_row 同源：左边距 + 图标宽（用的是已按视图取到的 disp=ICON_ROW_DETAIL）+ 图标后 8px
                    let left = (ROW_PAD_L + 8.0) * s + ICON_ROW_DETAIL;
                    let fixed: f32 = DETAIL_COLS.iter().map(|c| c.1 * s).sum();
                    // 名称列吃剩余宽度，但设上限，避免超宽窗口下各列被拉得过散
                    let name_w = (total - fixed - left - 8.0 * s).clamp(110.0 * s, 360.0 * s);
                    // 高缩放下逻辑宽度变小，放不下的列直接不画，避免截断
                    let mut avail = total - left - name_w - 8.0 * s;
                    let mut n_cols = 0usize;
                    for c in DETAIL_COLS.iter() {
                        // 列宽按字号放大：放不下的列直接不画（200% 时通常只剩两三列）
                        if c.1 * s <= avail {
                            avail -= c.1 * s;
                            n_cols += 1;
                        } else {
                            break;
                        }
                    }

                    // 表头：整行一次性占位，然后按与 list_row **完全相同**的 x 偏移自绘。
                    // v1.87：以前用 ui.horizontal 每列 allocate 一次，列间会被 item_spacing（8px）顶开，
                    // 再加上文本 +2.0 的偏移，表头就整体和数据行错位；现在两边共用同一套坐标。
                    let heads: Vec<(Option<Sort>, &str, f32)> =
                        std::iter::once((Some(Sort::Name), "名称", name_w))
                            .chain(
                                DETAIL_COLS
                                    .iter()
                                    .zip(DETAIL_SORT.iter())
                                    .take(n_cols)
                                    .map(|((l, w), sk)| (*sk, *l, *w * s)),
                            )
                            .collect();
                    let (hdr, _) =
                        ui.allocate_exact_size(Vec2::new(total, 22.0 * s), Sense::hover());
                    let mut hx = hdr.left() + left;
                    for (key, label, w) in heads {
                        let mark = match key {
                            Some(k) if k == sort => {
                                if sort_desc {
                                    " ▼"
                                } else {
                                    " ▲"
                                }
                            }
                            _ => "",
                        };
                        let rect = Rect::from_min_size(
                            egui::pos2(hx, hdr.top()),
                            Vec2::new(w, hdr.height()),
                        );
                        hx += w;
                        let hp = theme::pal(ui);
                        let color = match key {
                            Some(k) if k == sort => hp.accent_dark,
                            Some(_) => hp.text2,
                            None => hp.muted,
                        };
                        if let Some(k) = key {
                            let r = ui.interact(
                                rect,
                                ui.scope_id().with(("head", label)),
                                Sense::click(),
                            );
                            if r.hovered() {
                                ui.painter()
                                    .rect_filled(rect, CornerRadius::same(6), hp.hover);
                            }
                            if r.clicked() {
                                action = Some(WallAction::Sort(k));
                            }
                        }
                        ui.painter().text(
                            egui::pos2(rect.left(), rect.center().y),
                            Align2::LEFT_CENTER,
                            format!("{label}{mark}"),
                            FontId::proportional(theme::fs(11.5)),
                            color,
                        );
                    }
                    ui.separator();

                    for (pos, &idx) in visible.iter().enumerate() {
                        let pkg = &catalog.packages[idx];
                        let tex = icons.get(&(idx, px)).and_then(|o| o.as_ref());
                        let cat = catalog
                            .categories
                            .iter()
                            .find(|c| c.id == pkg.category_id)
                            .map(|c| c.name.as_str())
                            .unwrap_or("—");
                        let cols = [
                            if pkg.version.is_empty() {
                                "—".to_string()
                            } else {
                                pkg.version.clone()
                            },
                            cat.to_string(),
                            pkg.programs.len().to_string(),
                            fmt_size(pkg_size(pkg)),
                            pkg_source(pkg),
                            fmt_updated(pkg),
                            fmt_launched(pkg),
                        ];
                        let resp = list_row(
                            ui,
                            26.0 * s,
                            disp,
                            &pkg.name,
                            &pkg.id,
                            tex,
                            &cols[..n_cols.min(cols.len())],
                            name_w,
                            sel == Some(pos),
                            updated.contains(&pkg.id),
                            pkg.stop_update(),
                        );
                        if resp.double_clicked() {
                            action = Some(WallAction::Launch(pos));
                        } else if resp.clicked() {
                            action = Some(WallAction::Select(pos));
                        }
                        paint_ref_badge(ui, resp.rect, pkg);
                        card_menu(resp, pos, pkg, &catalog.categories, &mut action);
                    }
                }
            }

            ui.add_space(10.0);
        });

    action
}

/// 大图标视图的一张卡
#[allow(clippy::too_many_arguments)]
fn icon_card(
    ui: &mut egui::Ui,
    card_w: f32,
    card_h: f32,
    icon: f32,
    name: &str,
    id: &str,
    prog_n: usize,
    fav: bool,
    selected: bool,
    tex: Option<&egui::TextureHandle>,
    _updated: bool,
    stopped: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());
    if ui.is_rect_visible(rect) {
        let v = ui.visuals();
        let p = theme::pal(ui);
        let bg = if selected {
            p.card
        } else if resp.hovered() {
            p.hover
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, CornerRadius::same(12), bg);
        }
        if selected || resp.hovered() {
            ui.painter().rect_stroke(
                rect,
                CornerRadius::same(12),
                Stroke::new(
                    if selected { 1.5 } else { 1.0 },
                    if selected { p.accent } else { p.line },
                ),
                egui::StrokeKind::Inside,
            );
        }

        let s = theme::scale();
        let center = egui::pos2(rect.center().x, rect.top() + 6.0 * s + icon / 2.0);
        let icon_rect = Rect::from_center_size(center, Vec2::splat(icon));
        paint_icon(ui, icon_rect, name, id, tex);

        // v1.94.0：名称后可挂「停更」胶囊，先为它预留宽度，再把"名称+胶囊"整体居中
        let name_font = theme::fs(12.0);
        let tag_w = if stopped { stop_tag_width(s) } else { 0.0 };
        let label = fit(name, (card_w - 6.0 * s - tag_w).max(20.0), name_font);
        let label_w = text_w(&label, name_font);
        let gap = if stopped { 4.0 * s } else { 0.0 };
        let group_w = label_w + gap + tag_w;
        let name_y = rect.bottom() - 12.0 * s;
        let name_x = rect.center().x - group_w / 2.0;
        ui.painter().text(
            egui::pos2(name_x, name_y),
            Align2::LEFT_CENTER,
            &label,
            FontId::proportional(name_font),
            v.text_color(),
        );
        if stopped {
            paint_stop_tag_at(ui, name_x + label_w + gap, name_y, s);
        }

        if prog_n > 1 {
            let badge = egui::pos2(rect.right() - 10.0 * s, rect.top() + 10.0 * s);
            ui.painter().circle_filled(badge, 8.0 * s, p.accent);
            ui.painter().text(
                badge,
                Align2::CENTER_CENTER,
                prog_n.to_string(),
                FontId::proportional(theme::fs(10.0)),
                Color32::WHITE,
            );
        }
        if fav {
            ui.painter().text(
                egui::pos2(rect.left() + 9.0 * s, rect.top() + 10.0 * s),
                Align2::CENTER_CENTER,
                "★",
                FontId::proportional(theme::fs(11.0)),
                Color32::from_rgb(240, 190, 60),
            );
        }
        // v1.87：原先在这里给刚更新过的包画一行「已更新」小字，压住了名称。
        // 需求方要求取消这行字样——更新结果在状态行与下载中心里看得见，卡片保持干净。
    }
    if stopped {
        resp.on_hover_text(STOP_UPDATE_HINT)
    } else {
        resp
    }
}

/// FR-04.6：引用包在卡片/行上打标。路径在 → 灰字「引」；路径不在（盘没插/目录移走）→ 警示色「离线」。
fn paint_ref_badge(ui: &egui::Ui, rect: egui::Rect, pkg: &Package) {
    let Some(dir) = pkg.ref_path() else { return };
    let s = theme::scale();
    let p = theme::pal(ui);
    let here = dir.exists();
    ui.painter().text(
        egui::pos2(rect.right() - 9.0 * s, rect.bottom() - 8.0 * s),
        Align2::CENTER_CENTER,
        if here { "引" } else { "离线" },
        FontId::proportional(theme::fs(9.0)),
        if here { p.muted } else { p.warn },
    );
}

/// v1.94.0：名称后「停更」小胶囊的悬停说明（三种视图与详情共用同一口径）
const STOP_UPDATE_HINT: &str =
    "已设置停止升级：检查更新时跳过此软件；如需更新，请在编辑软件包中取消勾选并保存。";

/// 「停更」胶囊占用的总宽（含右侧间距），名称行据此预留位置，避免压住后面的列。
fn stop_tag_width(s: f32) -> f32 {
    text_w("停更", theme::fs(9.5)) + 10.0 * s + 4.0 * s
}

/// 在左缘 `left_x`、垂直中线 `cy` 处画一个「停更」小胶囊（警示色底 + 白字）。
fn paint_stop_tag_at(ui: &egui::Ui, left_x: f32, cy: f32, s: f32) {
    let p = theme::pal(ui);
    let font_px = theme::fs(9.5);
    let tw = text_w("停更", font_px);
    let w = tw + 10.0 * s;
    let h = 15.0 * s;
    let r = Rect::from_min_size(egui::pos2(left_x, cy - h / 2.0), egui::vec2(w, h));
    ui.painter().rect_filled(r, CornerRadius::same(4), p.warn);
    ui.painter().text(
        egui::pos2(left_x + 5.0 * s, cy),
        Align2::LEFT_CENTER,
        "停更",
        FontId::proportional(font_px),
        Color32::WHITE,
    );
}

/// 图标 + 简介视图的一张横向卡
#[allow(clippy::too_many_arguments)]
fn desc_card(
    ui: &mut egui::Ui,
    card_w: f32,
    card_h: f32,
    icon: f32,
    name: &str,
    id: &str,
    desc: &str,
    prog_n: usize,
    fav: bool,
    selected: bool,
    tex: Option<&egui::TextureHandle>,
    _updated: bool,
    stopped: bool,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), Sense::click());
    if ui.is_rect_visible(rect) {
        let v = ui.visuals();
        let p = theme::pal(ui);
        let bg = if selected {
            p.card
        } else if resp.hovered() {
            p.hover
        } else {
            p.card
        };
        ui.painter().rect_filled(rect, CornerRadius::same(12), bg);
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(12),
            Stroke::new(
                if selected { 1.5 } else { 1.0 },
                if selected { p.accent } else { p.line },
            ),
            egui::StrokeKind::Inside,
        );

        let s = theme::scale();
        let icon_rect = Rect::from_min_size(
            egui::pos2(rect.left() + 10.0 * s, rect.center().y - icon / 2.0),
            Vec2::splat(icon),
        );
        paint_icon(ui, icon_rect, name, id, tex);

        let text_x = icon_rect.right() + 10.0 * s;
        let text_max_w = (rect.right() - 10.0 * s - text_x).max(40.0);
        // v1.94.0：名称后可挂「停更」胶囊，先为它预留宽度
        let name_font = theme::fs(13.0);
        let tag_w = if stopped { stop_tag_width(s) } else { 0.0 };
        let name_y = rect.top() + 14.0 * s;
        let name_txt = fit(name, (text_max_w - tag_w).max(20.0), name_font);
        let name_drawn = text_w(&name_txt, name_font);
        ui.painter().text(
            egui::pos2(text_x, name_y),
            Align2::LEFT_CENTER,
            &name_txt,
            FontId::proportional(name_font),
            v.text_color(),
        );
        if stopped {
            paint_stop_tag_at(ui, text_x + name_drawn + 4.0 * s, name_y, s);
        }
        let d = if desc.is_empty() {
            "未填写简介"
        } else {
            desc
        };
        let (l1, l2) = wrap2(d, text_max_w, theme::fs(11.0));
        let weak = v.weak_text_color();
        ui.painter().text(
            egui::pos2(text_x, rect.top() + 36.0 * s),
            Align2::LEFT_CENTER,
            l1,
            FontId::proportional(theme::fs(11.0)),
            weak,
        );
        if !l2.is_empty() {
            ui.painter().text(
                egui::pos2(text_x, rect.top() + 50.0 * s),
                Align2::LEFT_CENTER,
                l2,
                FontId::proportional(theme::fs(11.0)),
                weak,
            );
        }

        if prog_n > 1 {
            let badge = egui::pos2(rect.right() - 10.0 * s, rect.top() + 10.0 * s);
            ui.painter().circle_filled(badge, 8.0 * s, p.accent);
            ui.painter().text(
                badge,
                Align2::CENTER_CENTER,
                prog_n.to_string(),
                FontId::proportional(theme::fs(10.0)),
                Color32::WHITE,
            );
        }
        if fav {
            ui.painter().text(
                egui::pos2(rect.left() + 4.0 * s, rect.top() + 6.0 * s),
                Align2::CENTER_CENTER,
                "★",
                FontId::proportional(theme::fs(9.0)),
                Color32::from_rgb(240, 190, 60),
            );
        }
        // v1.87：右下角的「已更新」小字一并取消，避免与简介/名称打架
    }
    if stopped {
        resp.on_hover_text(STOP_UPDATE_HINT)
    } else {
        resp
    }
}

/// 列表视图的一行（详细 / 紧凑共用）
#[allow(clippy::too_many_arguments)]
fn list_row(
    ui: &mut egui::Ui,
    row_h: f32,
    icon: f32,
    name: &str,
    id: &str,
    tex: Option<&egui::TextureHandle>,
    cols: &[String],
    name_w: f32,
    selected: bool,
    _updated: bool,
    stopped: bool,
) -> egui::Response {
    let s = theme::scale();
    let w = ui.available_width();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, row_h), Sense::click());
    if ui.is_rect_visible(rect) {
        let v = ui.visuals();
        if selected {
            ui.painter().rect_filled(rect, 3.0, v.selection.bg_fill);
        } else if resp.hovered() {
            ui.painter()
                .rect_filled(rect, 3.0, v.widgets.hovered.weak_bg_fill);
        }

        let icon_rect = Rect::from_min_size(
            egui::pos2(rect.left() + ROW_PAD_L * s, rect.center().y - icon / 2.0),
            Vec2::splat(icon),
        );
        paint_icon(ui, icon_rect, name, id, tex);

        let mut x = icon_rect.right() + 8.0 * s;
        let font = theme::fs(13.0);
        // v1.94.0：名称后挂「停更」胶囊，先预留宽度，避免顶到右侧列
        let tag_w = if stopped { stop_tag_width(s) } else { 0.0 };
        let name_txt = fit(name, (name_w - 4.0 - tag_w).max(20.0), font);
        let name_drawn = text_w(&name_txt, font);
        ui.painter().text(
            egui::pos2(x, rect.center().y),
            Align2::LEFT_CENTER,
            &name_txt,
            FontId::proportional(font),
            v.text_color(),
        );
        if stopped {
            paint_stop_tag_at(ui, x + name_drawn + 4.0 * s, rect.center().y, s);
        }
        // v1.87：名称后面的「已更新」字样取消（会压住名称列，与右侧列也不齐）
        x += name_w;

        let col_font = theme::fs(11.5);
        for (i, c) in cols.iter().enumerate() {
            // 多列按固定列宽（同样按字号放大，才能和表头对齐），最后一列吃掉剩余空间
            let cw = DETAIL_COLS
                .get(i)
                .map(|d| d.1 * s)
                .unwrap_or((rect.right() - x - 8.0 * s).max(40.0));
            ui.painter().text(
                egui::pos2(x, rect.center().y),
                Align2::LEFT_CENTER,
                fit(c, cw - 6.0 * s, col_font),
                FontId::proportional(col_font),
                v.weak_text_color(),
            );
            x += cw;
        }
    }
    if stopped {
        resp.on_hover_text(STOP_UPDATE_HINT)
    } else {
        resp
    }
}

/// 图标绘制：有纹理等比居中，无纹理回落首字母色块（色相按 id 散列）
fn paint_icon(ui: &egui::Ui, rect: Rect, name: &str, id: &str, tex: Option<&egui::TextureHandle>) {
    match tex {
        Some(t) => {
            let [tw, th] = t.resolution();
            let scale = (rect.width() / tw as f32).min(rect.height() / th as f32);
            let draw = Vec2::new(tw as f32 * scale, th as f32 * scale);
            let r = Rect::from_center_size(rect.center(), draw);
            ui.painter().image(
                t.id(),
                r,
                Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        }
        None => {
            // 没有可提取的图标时用"浅绿底 + 绿色首字"的占位块，与整体强调色一致
            // （旧版是按 id 哈希出蓝色系，混在绿色主题里很跳）
            let p = theme::pal(ui);
            let seed = id
                .bytes()
                .fold(7u32, |a, b| a.wrapping_mul(31).wrapping_add(b as u32));
            // 同一 id 稳定地取三档浅绿之一，既不跳又能区分
            let tint = match seed % 3 {
                0 => p.accent_weak,
                1 => {
                    if p.dark {
                        Color32::from_rgb(0x1C, 0x33, 0x27)
                    } else {
                        Color32::from_rgb(0xEC, 0xF6, 0xE4)
                    }
                }
                _ => {
                    if p.dark {
                        Color32::from_rgb(0x22, 0x30, 0x38)
                    } else {
                        Color32::from_rgb(0xE8, 0xF2, 0xF6)
                    }
                }
            };
            ui.painter().rect_filled(rect, CornerRadius::same(10), tint);
            let initial: String = name.chars().take(1).collect();
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                initial,
                FontId::proportional(rect.height() * 0.5),
                p.accent_dark,
            );
        }
    }
}

/// 提取边长：显示边长 × DPI，取 8 的倍数（避免重复提取，也让纹理不虚）
fn extract_px(disp: f32, ppp: f32) -> u32 {
    let want = (disp * ppp).round() as u32;
    (want.div_ceil(8) * 8).clamp(16, 192)
}

/// 递归统计一个目录占用的字节数（回收站显示用；失败就按 0 算）
fn dir_bytes(dir: &std::path::Path) -> u64 {
    /// 递归深度上限：正常软件包里不会有几十层目录，
    /// 但"库目录里放个 junction 指回上层"就会无限深——给个硬顶止损。
    const MAX_DEPTH: u32 = 24;
    /// `FILE_ATTRIBUTE_REPARSE_POINT`：符号链接 / junction / 目录挂载点都带这一位
    #[cfg(windows)]
    const REPARSE: u32 = 0x400;

    fn walk(dir: &std::path::Path, depth: u32, sum: &mut u64) {
        if depth > MAX_DEPTH {
            return;
        }
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            // 用 symlink_metadata（lstat 语义）而不是 metadata：
            // 后者会跟随链接，junction 指到哪儿就把哪儿的字节算进来，
            // 指回上层还会无限递归。`unpack::copy_tree` 早就是这么跳的，这里对齐。
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.file_type().is_symlink() {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if md.file_attributes() & REPARSE != 0 {
                    continue;
                }
            }
            if md.is_dir() {
                walk(&p, depth + 1, sum);
            } else {
                *sum += md.len();
            }
        }
    }

    let mut sum = 0u64;
    walk(dir, 0, &mut sum);
    sum
}

/// 包目录旁边的变体目录（`<包>_win-arm64` / `_macos` / `_linux` …），只返回**已存在**的。
///
/// v1.31：删包时要一并移走、算占用时要一并加上，两处共用这一份口径。
fn variant_dirs(base: &std::path::Path) -> Vec<PathBuf> {
    crate::variants::sibling_dirs(base)
}

/// 包大小（字节）：取自 `size_bytes`，没有则为 0
fn pkg_size(p: &Package) -> u64 {
    p.extra
        .get("size_bytes")
        .and_then(|v| v.as_u64())
        .unwrap_or(0)
}

/// 一个包的落地目录：引用模式用外部路径，否则 `apps/<id>` 兜底 / `dir` 优先。
///
/// v1.83：从 `App::pkg_dir` 抽出来的自由函数——「刷新」要在没有 `&self` 的地方
/// 重扫全部包（见 `rescan_pkg_sizes`），两边必须是同一份路径口径。
fn pkg_dir_of(root: &std::path::Path, pkg: &Package) -> PathBuf {
    if let Some(p) = pkg.ref_path() {
        return p;
    }
    if pkg.dir.is_empty() {
        // v1.87：apps 根可配置，这里必须走统一解析（会按设置里的目录替换 `apps/` 前缀）
        crate::paths::resolve(root, &format!("apps/{}", pkg.id))
    } else {
        crate::paths::resolve(root, &pkg.dir)
    }
}

/// v1.93.1：把拼出来的路径在 Windows 上统一成反斜杠。
///
/// 清单 `dir` 按 `paths.rs` 约定存正斜杠逻辑路径（如 `apps/02-optimize/geek`），
/// 与盘符根、文件名 join 后会出现 `D:\...\apps/02-optimize/geek\geek.exe` 混用。
/// 这里只用 `Path::components()` 做纯词法重建（Windows 下 push 组件以 `\` 连接，
/// 折叠重复分隔符，并保留盘符 / UNC 的 Prefix 前缀），不访问文件系统、不 canonicalize，
/// 因此尚不存在的路径也能规范化；非 Windows 平台原样返回。
fn normalize_separators(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let mut out = PathBuf::new();
        for comp in p.components() {
            out.push(comp.as_os_str());
        }
        out
    }
    #[cfg(not(windows))]
    {
        p
    }
}

/// 把程序登记的 exe（绝对路径，或相对包目录的路径）解析成实际路径。
/// 启动（`launch_program`）与编辑器「完整位置」提示共用，保证所见即所启；
/// v1.93.1 起返回值统一为反斜杠，避免与逻辑路径里的 `/` 混用。
fn resolve_exe_path(base: &std::path::Path, exe: &str) -> PathBuf {
    let p = PathBuf::from(exe.trim());
    let full = if p.is_absolute() { p } else { base.join(p) };
    normalize_separators(full)
}

/// 解析启动工作目录：显式 `workdir` 支持绝对路径或相对包目录；留空时取 exe 所在目录
/// （exe 没有父目录时退回包目录）。与启动逻辑、编辑器「实际工作目录」提示共用；
/// v1.93.1 起返回值统一为反斜杠。
fn resolve_workdir(base: &std::path::Path, exe_path: &std::path::Path, workdir: &str) -> PathBuf {
    let w = workdir.trim();
    let full = if w.is_empty() {
        exe_path.parent().unwrap_or(base).to_path_buf()
    } else {
        let p = PathBuf::from(w);
        if p.is_absolute() { p } else { base.join(p) }
    };
    normalize_separators(full)
}

/// v1.93.1：编辑器「浏览…」文件对话框的初始目录与预填文件名。
///
/// 优先定位到当前 exe 解析后的父目录（并预填 exe 文件名）；exe 为空、或推导出的
/// 父目录在磁盘上不存在（例如填了尚未创建的子目录）时，回退到包目录且不预填文件名。
/// 返回目录已经过反斜杠规范化。纯计算 + 一次目录存在性判断，便于单测。
fn browse_target(base: &std::path::Path, exe: &str) -> (PathBuf, Option<String>) {
    let exe = exe.trim();
    let (parent, file) = if exe.is_empty() {
        (base.to_path_buf(), None)
    } else {
        let exe_path = resolve_exe_path(base, exe);
        let parent = exe_path
            .parent()
            .map(|pp| pp.to_path_buf())
            .unwrap_or_else(|| base.to_path_buf());
        let file = std::path::Path::new(exe)
            .file_name()
            .map(|f| f.to_string_lossy().to_string());
        (parent, file)
    };
    let dir = if parent.is_dir() {
        parent
    } else {
        base.to_path_buf()
    };
    (normalize_separators(dir), file)
}

/// Windows `ERROR_ELEVATION_REQUIRED`（740）：exe 内嵌清单要求管理员，普通进程 CreateProcess 被拒。
/// 仅 Windows 可能出现该错误码；其他平台恒为 false。
fn is_elevation_required(e: &std::io::Error) -> bool {
    #[cfg(windows)]
    {
        e.raw_os_error() == Some(740)
    }
    #[cfg(not(windows))]
    {
        let _ = e;
        false
    }
}

/// v1.83：重扫每个包在磁盘上的真实占用，写回 `size_bytes`。
///
/// 返回 `(体积有变化的包数, 目录不见了但清单里还有文件的包数)`。
/// 「刷新」按钮靠它真正干点活：只重读 json 时，界面上不会有任何变化，
/// 用户点完只会以为按钮坏了。跳过引用包（指向外部目录，不归这里管）。
fn rescan_pkg_sizes(packages: &mut [Package], root: &std::path::Path) -> (usize, usize) {
    let mut resized = 0usize;
    let mut missing = 0usize;
    for p in packages.iter_mut() {
        if p.is_reference() {
            continue;
        }
        let base = pkg_dir_of(root, p);
        let mut total = dir_bytes(&base);
        for sib in variant_dirs(&base) {
            total += dir_bytes(&sib);
        }
        if total == 0 {
            if !p.programs.is_empty() && !base.is_dir() {
                missing += 1;
            }
            continue;
        }
        if total != pkg_size(p) {
            p.extra
                .insert("size_bytes".to_string(), serde_json::json!(total));
            resized += 1;
        }
    }
    (resized, missing)
}

/// FR-05.2a：最近一次从本程序启动的时间（ISO 串，空 = 从没启动过）
fn launched_of(p: &Package) -> &str {
    p.extra
        .get("last_launched_at")
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

/// 详细列表里的短格式：`2026-12-20T23:14:05+08:00` → `12-20 23:14`
fn fmt_stamp(s: &str) -> String {
    if s.is_empty() {
        return "—".to_string();
    }
    match (s.get(5..10), s.get(11..16)) {
        (Some(d), Some(t)) => format!("{d} {t}"),
        _ => s.to_string(),
    }
}

fn fmt_launched(p: &Package) -> String {
    fmt_stamp(launched_of(p))
}

/// FR-05.2b：最近一次"导入 / 更新落盘"的时间。
///
/// 优先 `updated_at`（每次导入、整包更新、变体落盘都会刷新）；老条目没有这个
/// 字段，退回 `added_at`——那本来就是它进库的时刻，比显示「—」有用。
fn updated_of(p: &Package) -> &str {
    p.extra
        .get("updated_at")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| p.extra.get("added_at").and_then(|v| v.as_str()))
        .unwrap_or("")
}

fn fmt_updated(p: &Package) -> String {
    fmt_stamp(updated_of(p))
}

/// v1.71：详情页只用年月日——`2026-12-23T09:53:29+08:00` → `2026-12-23`。
///
/// 详情里那行 meta 是横向排的（分类 · 程序数 · 版本 · 更新于 … · ★），
/// 带上时分秒会把尾巴挤到换行；更新时间到"天"就够判断新旧了。
fn fmt_day(s: &str) -> String {
    if s.is_empty() {
        return "—".to_string();
    }
    s.get(0..10)
        .map(str::to_string)
        .unwrap_or_else(|| s.to_string())
}

/// 卡片代表程序的来源类型（github / bundle / none / url …）
fn pkg_source(p: &Package) -> String {
    let t = p
        .programs
        .iter()
        .find(|x| x.default)
        .or_else(|| p.programs.first())
        .and_then(|g| g.extra.get("source"))
        .and_then(|s| s.get("type"))
        .and_then(|t| t.as_str());
    match t {
        Some("github") => "github".to_string(),
        Some("bundle") => "bundle".to_string(),
        Some("url") => "url".to_string(),
        Some("none") => "本地".to_string(),
        Some(other) => other.to_string(),
        None => "—".to_string(),
    }
}

fn fmt_size(b: u64) -> String {
    if b == 0 {
        "—".to_string()
    } else if b >= 1 << 30 {
        format!("{:.1} GB", b as f64 / (1u64 << 30) as f64)
    } else if b >= 1 << 20 {
        format!("{:.1} MB", b as f64 / (1u64 << 20) as f64)
    } else {
        format!("{} KB", b / 1024)
    }
}

/// v1.91：软件库总大小专用格式——GB 保留两位小数（与批准的「软件库 2.45GB」口径一致），
/// MB 仍一位小数，KB 取整。包级体积列继续用 [`fmt_size`]，避免全表格式变动。
fn fmt_size_total(b: u64) -> String {
    if b == 0 {
        "—".to_string()
    } else if b >= 1 << 30 {
        format!("{:.2} GB", b as f64 / (1u64 << 30) as f64)
    } else if b >= 1 << 20 {
        format!("{:.1} MB", b as f64 / (1u64 << 20) as f64)
    } else {
        format!("{} KB", b / 1024)
    }
}

/// v1.91.1：状态栏与硬件页「软件库」统一的悬停说明。
/// 只直接说明功能与操作，不写盘型识别、延迟、防抖、缓存等开发备注。
const APPS_SIZE_TIP: &str =
    "软件库目录占用的磁盘空间大小（只统计大小，不统计文件数量）。\n点击可立即重新统计。";

/// v1.91：apps 总大小缓存（data/apps_size.json），按 apps 绝对路径校验，
/// 迁移目录后旧缓存自动失效，不会把旧盘数字套到新目录上。
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct AppsSizeCache {
    apps_root: String,
    bytes: u64,
    updated_at: String,
}

fn apps_size_cache_file(root: &std::path::Path) -> PathBuf {
    root.join("data").join("apps_size.json")
}

/// 读缓存；文件缺失 / 损坏 / 字节为 0 / apps 路径不一致时返回 None。
fn load_apps_size_cache(root: &std::path::Path, apps_root: &std::path::Path) -> Option<u64> {
    let txt = std::fs::read_to_string(apps_size_cache_file(root)).ok()?;
    let c: AppsSizeCache = serde_json::from_str(&txt).ok()?;
    if c.bytes == 0 || c.apps_root != apps_root.to_string_lossy() {
        return None;
    }
    Some(c.bytes)
}

/// 写缓存；调用方负责只读 / 截图 / 不持久化等守卫。失败只记日志，不影响主流程。
fn save_apps_size_cache(root: &std::path::Path, apps_root: &std::path::Path, bytes: u64) {
    let path = apps_size_cache_file(root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let c = AppsSizeCache {
        apps_root: apps_root.to_string_lossy().to_string(),
        bytes,
        updated_at: crate::model::now_local_iso(),
    };
    if let Ok(s) = serde_json::to_string_pretty(&c)
        && let Err(e) = std::fs::write(&path, s)
    {
        crate::log::warn(format!("写 apps 总大小缓存失败：{e}"));
    }
}

/// v1.43：star 数按 GitHub 自己的习惯缩写（1.2k / 35k / 1.2m）。
///
/// 详情页那行 meta 本来就有"分类 · N 个程序 · 版本"，再塞一个 `12437` 容易把行挤换行，
/// 缩成 `12.4k` 才放得下；hover 里给的是精确值。
fn fmt_stars(n: u64) -> String {
    if n < 1000 {
        n.to_string()
    } else if n < 1_000_000 {
        let v = n as f64 / 1000.0;
        if v < 10.0 {
            format!("{v:.1}k")
        } else {
            format!("{}k", v.round() as u64)
        }
    } else {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    }
}

/// 下载进度用的字节数：0 显示 0 B 而不是 "—"
pub(crate) fn human_bytes(b: u64) -> String {
    if b < 1024 {
        format!("{b} B")
    } else {
        fmt_size(b)
    }
}

/// 剩余时间：`45s` / `3m20s` / `1h05m`
fn human_dur(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h{:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// 长错误只取第一行放状态栏/提示（完整内容进日志）
fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or(s).to_string()
}

/// v1.52：把一份远端清单**只补缺**地并进 `dst`（界面导入与命令行共用这一份语义）。
///
/// 规则：分类按 id 补、包按 id 去重且**本地优先**（本地已有的条目一个字段都不动，
/// 免得把用户改过的分类/备注/备注路径冲掉）；新补的包在 `extra.source_origin` 里记下
/// 来源（`github` / `local`），方便以后排查"这个条目哪来的"。
///
/// 返回 `(新增包数, 已有跳过数, 新增分类数)`。
pub(crate) fn merge_catalog_into(
    dst: &mut crate::model::Catalog,
    remote: crate::model::Catalog,
    origin: &str,
) -> (usize, usize, usize) {
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut new_cats = 0usize;
    for c in remote.categories {
        if !dst.categories.iter().any(|x| x.id == c.id) {
            dst.categories.push(c);
            new_cats += 1;
        }
    }
    for p in remote.packages {
        if dst.packages.iter().any(|x| x.id == p.id) {
            skipped += 1;
            continue;
        }
        let mut q = p;
        q.extra.insert(
            "source_origin".to_string(),
            serde_json::Value::String(origin.to_string()),
        );
        dst.packages.push(q);
        added += 1;
    }
    dst.categories.sort_by_key(|c| c.order);
    (added, skipped, new_cats)
}

/// v1.52：读一份"软件包清单"文件（`appsource.json` 同一格式）。
///
/// 容忍三件现实中都会遇到的事：
///   ① **UTF-8 BOM**——从 Windows 记事本另存、或被人用 Excel/PowerShell 转过一道的 json
///      十有八九带 BOM，`serde_json` 见到 BOM 直接报"expected value"；
///   ② **外层包一层**——有人手工整理成 `{"catalog": {...}}` 或 `{"packages": [...]}`；
///   ③ 纯 BOM/空文件——给一句人话，而不是 serde 的行列号。
pub(crate) fn read_list_file(path: &Path) -> Result<crate::model::Catalog, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读不到文件：{e}"))?;
    if bytes.is_empty() {
        return Err("文件是空的".to_string());
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Err("文件里只有空白".to_string());
    }
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("不是合法的 JSON：{e}"))?;
    // ① 标准形态：顶层就是 {categories, packages}
    if let Ok(c) = serde_json::from_value::<crate::model::Catalog>(v.clone())
        && (!c.packages.is_empty() || !c.categories.is_empty())
    {
        return Ok(fill_missing_categories(c));
    }
    // ② 被包了一层：catalog / data / source 三选一
    for key in ["catalog", "data", "source"] {
        if let Some(inner) = v.get(key)
            && let Ok(c) = serde_json::from_value::<crate::model::Catalog>(inner.clone())
            && (!c.packages.is_empty() || !c.categories.is_empty())
        {
            return Ok(fill_missing_categories(c));
        }
    }
    // ③ 只有 packages 数组：自己补分类（按包里出现的 category_id 生成最小分类）
    if let Some(list) = v.get("packages").and_then(|x| x.as_array()) {
        let pkgs: Vec<crate::model::Package> =
            serde_json::from_value(serde_json::Value::Array(list.clone()))
                .map_err(|e| format!("packages 数组解析失败：{e}"))?;
        if pkgs.is_empty() {
            return Err("清单里一个软件包都没有".to_string());
        }
        let mut cat = crate::model::Catalog::empty_with_categories();
        cat.packages = pkgs;
        return Ok(fill_missing_categories(cat));
    }
    Err("认不出这份清单：既不是软件包清单，也没有 catalog / packages 字段".to_string())
}

/// v1.52：给"包里引用了、分类表里却没有"的 `category_id` 补一个最小分类。
///
/// 换电脑时最常见的畸形清单就是"有包没分类"（有人手工裁过 json，或者只导出了
/// `packages` 数组）。分类缺失会让包在界面上直接不显示——比名字难看严重得多，
/// 所以这里一律按 id 兜底补一个，让包至少能出现在"其他"里被看到。
fn fill_missing_categories(mut cat: crate::model::Catalog) -> crate::model::Catalog {
    let mut i = 0;
    while i < cat.packages.len() {
        let cid = cat.packages[i].category_id.clone();
        if !cid.is_empty() && !cat.categories.iter().any(|c| c.id == cid) {
            let order = cat.categories.len() as i32 + 50;
            cat.categories.push(crate::model::Category {
                id: cid.clone(),
                name: cid,
                dir: String::new(),
                order,
                extra: crate::model::Extra::new(),
            });
        }
        i += 1;
    }
    cat
}

/// v1.39：把路径写成"相对数据根"的形式，供续传记录落盘。
///
/// U 盘的盘符会变（今天 E:、明天 F:），记绝对路径下次就找不到文件了；
/// 不在 root 下面的路径原样返回（`Path::join` 遇到绝对路径会直接用绝对值，不影响使用）。
fn rel_to_root(root: &std::path::Path, p: &std::path::Path) -> String {
    match p.strip_prefix(root) {
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => p.to_string_lossy().to_string(),
    }
}

/// 粗估文本宽度（中文/全角 1em，ASCII 0.55em），用于按像素截断而不是按字数
fn text_w(s: &str, font_px: f32) -> f32 {
    s.chars()
        .map(|c| {
            if (c as u32) < 0x2E80 {
                font_px * 0.55
            } else {
                font_px
            }
        })
        .sum()
}

/// 超宽则截断并加省略号，保证不溢出卡/列
fn fit(s: &str, max_w: f32, font_px: f32) -> String {
    if text_w(s, font_px) <= max_w {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = font_px; // 预留省略号
    for c in s.chars() {
        let cw = if (c as u32) < 0x2E80 {
            font_px * 0.55
        } else {
            font_px
        };
        if w + cw > max_w {
            break;
        }
        out.push(c);
        w += cw;
    }
    out.push('…');
    out
}

/// 版本号比较：按非数字切段，数字段按数值比
fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
    let mut ai = a
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    let mut bi = b
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty());
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) => {
                let (xn, yn) = (x.parse::<u64>().unwrap_or(0), y.parse::<u64>().unwrap_or(0));
                match xn.cmp(&yn) {
                    std::cmp::Ordering::Equal => continue,
                    o => return o,
                }
            }
        }
    }
}

/// 能不能当"程序"登记：`.exe` 可执行、`.msi` 安装包 —— 两者双击都能起来，
/// 判断口径统一交给 `payload::is_exe_or_msi`，别再各写一份后缀表。
fn is_launchable(p: &std::path::Path) -> bool {
    p.file_name()
        .map(|n| crate::payload::is_exe_or_msi(&n.to_string_lossy()))
        .unwrap_or(false)
}

/// 按像素宽度切成最多两行（第二行超宽再截断加省略号）
fn wrap2(s: &str, max_w: f32, font_px: f32) -> (String, String) {
    let mut line1 = String::new();
    let mut rest = String::new();
    let mut w = 0.0;
    let mut full = false;
    for c in s.chars() {
        let cw = if (c as u32) < 0x2E80 {
            font_px * 0.55
        } else {
            font_px
        };
        if full || w + cw > max_w {
            full = true;
            rest.push(c);
        } else {
            line1.push(c);
            w += cw;
        }
    }
    (line1, fit(&rest, max_w, font_px))
}

/// 写 32bpp 无压缩 BMP（不引第三方编码库，仅调试参数 `--shot` 使用）
fn save_bmp(path: &std::path::Path, img: &egui::ColorImage) -> std::io::Result<()> {
    let (w, h) = (img.resolution()[0], img.resolution()[1]);
    let px = w * h * 4;
    let file_size = 14 + 40 + px;
    let mut out: Vec<u8> = Vec::with_capacity(file_size);

    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 4]);
    out.extend_from_slice(&54u32.to_le_bytes()); // 像素数据偏移

    out.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(px as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);

    // BMP 行序自下而上
    let pixels = img.pixels();
    for y in (0..h).rev() {
        for x in 0..w {
            let c = pixels[y * w + x];
            out.push(c.b());
            out.push(c.g());
            out.push(c.r());
            out.push(c.a());
        }
    }
    std::fs::write(path, out)
}

/// 视图切换按钮：扁平线性图标 + 选中淡绿底 + 悬停提示。
///
/// 全手绘（只用 `Painter::rect_filled` 拼方块与横线），**不引图标字体、不引 SVG/PNG 解码**——
/// 与项目"零新增依赖"的约束一致。四个图形骨架差异明显，16 px 下仍可分辨：
/// 大图标 = 2×2 大方块；图标+简介 = 上方两块 + 下方两条长短横（文字行）；
/// 详细列表 = 3 行「小方点 + 长横线」（表格列）；紧凑列表 = 4 条等长短横线。
fn view_btn(ui: &mut egui::Ui, v: View, on: bool) -> egui::Response {
    let p = theme::pal(ui);
    let side = theme::fs(28.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::click());
    let hovered = resp.hovered();
    let painter = ui.painter();

    if on || hovered {
        let fill = if on { p.accent_weak } else { p.hover };
        painter.rect_filled(rect, CornerRadius::same(7), fill);
    }
    let ink = if on {
        p.accent_dark
    } else if hovered {
        p.text
    } else {
        p.text2
    };

    // 16 px 图标区，居中于按钮
    let s = 16.0 * theme::scale();
    let x0 = rect.center().x - s / 2.0;
    let y0 = rect.center().y - s / 2.0;
    let bar = |x: f32, y: f32, w: f32, h: f32| {
        let r = if h >= 6.0 { 2 } else { 1 };
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(x0 + x, y0 + y), egui::vec2(w, h)),
            CornerRadius::same(r),
            ink,
        );
    };
    match v {
        View::Large => {
            for (x, y) in [(0.0, 0.0), (9.0, 0.0), (0.0, 9.0), (9.0, 9.0)] {
                bar(x, y, 7.0, 7.0);
            }
        }
        View::Small => {
            // 两列，每列「图标 + 两行文字」——避免和"详细列表"的「点 + 线」撞脸
            for x in [0.0, 9.0] {
                bar(x, 0.0, 7.0, 6.0);
                bar(x, 9.0, 7.0, 2.0);
                bar(x, 13.0, 5.0, 2.0);
            }
        }
        View::Detail => {
            for y in [0.0, 6.5, 13.0] {
                bar(0.0, y + 0.5, 2.5, 2.5);
                bar(5.0, y, 11.0, 2.2);
            }
        }
    }
    // 提示文字：不只重复按钮名，顺手说清这个视图长什么样
    resp.on_hover_text(match v {
        View::Large => "大图标\n只显示图标与名称（尺寸在设置里调）",
        View::Small => "图标+简介\n图标 + 名称 + 两行简介",
        View::Detail => "详细列表\n多列并排，可点表头排序",
    })
}

/// v1.45：下载中心里对**单条任务**的动作（暂停 / 继续 / 取消 / 移除记录）。
///
/// 以前这些是一个个 `bool`：面板上只有一个导入、一个变体，谁点都一样。
/// 多条并发之后必须带上任务 id，否则点 A 的"暂停"会把 B 也停住。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JobAct {
    Pause,
    Resume,
    Cancel,
    Drop,
    /// v1.46：失败/取消后原样再来一次（重新提交到当前下载队列）
    Retry,
}

/// v1.41：点"拉取并新建"时该怎么处理（纯函数，方便单测）。
///
/// 用户报的 bug 是"正在下载时再点一次按钮，程序没反应"——那个"没反应"就是
/// 旧代码在这里直接 `return false`。现在只在**同一个 repo 重复点**时才拒绝，
/// 其它情况一律排队。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueuePlan {
    /// 有空槽且队列空：立刻开工
    Start,
    /// 没有空槽 / 队列里还有别人：排到队尾
    Enqueue,
    /// 同一个 repo 已经在下或已经排了：只提示，不再排一次
    Duplicate,
}

fn queue_plan(
    running: &[(String, Option<String>)],
    queue: &std::collections::VecDeque<GhQueued>,
    repo: &str,
    asset: Option<&str>,
    slot_free: bool,
) -> QueuePlan {
    // v1.55：判重看「仓库 + 资产」——同一仓库的安装版和便携版是两条不同的活儿
    let same = |r: &str, a: &Option<String>| r.eq_ignore_ascii_case(repo) && a.as_deref() == asset;
    if running.iter().any(|(r, a)| same(r, a)) || queue.iter().any(|q| same(&q.repo, &q.asset)) {
        return QueuePlan::Duplicate;
    }
    if slot_free && queue.is_empty() {
        return QueuePlan::Start;
    }
    QueuePlan::Enqueue
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.93：exe 路径解析——相对拼包目录，绝对原样，首尾空白忽略。
    #[test]
    fn resolve_exe_path_joins_relative_and_keeps_absolute() {
        let base = std::path::Path::new(r"D:\lib\apps\02-optimize\geek");
        assert_eq!(
            resolve_exe_path(base, "geek.exe"),
            std::path::PathBuf::from(r"D:\lib\apps\02-optimize\geek\geek.exe")
        );
        assert_eq!(
            resolve_exe_path(base, r"bin\tool.exe"),
            std::path::PathBuf::from(r"D:\lib\apps\02-optimize\geek\bin\tool.exe")
        );
        assert_eq!(
            resolve_exe_path(base, "  geek.exe  "),
            std::path::PathBuf::from(r"D:\lib\apps\02-optimize\geek\geek.exe")
        );
        let abs = r"C:\Tools\Geek\geek.exe";
        assert_eq!(resolve_exe_path(base, abs), std::path::PathBuf::from(abs));
    }

    /// v1.93：工作目录留空取 exe 所在目录；显式相对/绝对 workdir 按同一口径解析。
    #[test]
    fn resolve_workdir_defaults_to_exe_parent_and_honors_paths() {
        let base = std::path::Path::new(r"D:\lib\apps\02-optimize\geek");
        let exe = resolve_exe_path(base, r"bin\geek.exe");
        // 留空（含纯空白）→ exe 所在子目录，而不是包根
        assert_eq!(
            resolve_workdir(base, &exe, "   "),
            std::path::PathBuf::from(r"D:\lib\apps\02-optimize\geek\bin")
        );
        // 相对 workdir → 拼包目录
        assert_eq!(
            resolve_workdir(base, &exe, "data"),
            std::path::PathBuf::from(r"D:\lib\apps\02-optimize\geek\data")
        );
        // 绝对 workdir → 原样
        assert_eq!(
            resolve_workdir(base, &exe, r"E:\cfg"),
            std::path::PathBuf::from(r"E:\cfg")
        );
        // exe 就在包根、workdir 留空 → 包根
        let root_exe = resolve_exe_path(base, "geek.exe");
        assert_eq!(resolve_workdir(base, &root_exe, ""), base.to_path_buf());
    }

    /// v1.93.1：历史清单 dir 是正斜杠逻辑路径，拼接后的解析结果必须统一为反斜杠。
    #[test]
    fn resolve_paths_normalize_mixed_slashes() {
        let base = std::path::Path::new(r"D:\MY_Code\UDiskTools/apps/02-optimize/geek");
        let exe = resolve_exe_path(base, "geek.exe");
        assert_eq!(
            exe,
            std::path::PathBuf::from(r"D:\MY_Code\UDiskTools\apps\02-optimize\geek\geek.exe")
        );
        let cwd = resolve_workdir(base, &exe, "");
        assert_eq!(
            cwd,
            std::path::PathBuf::from(r"D:\MY_Code\UDiskTools\apps\02-optimize\geek")
        );
        let sub = resolve_workdir(base, &exe, "bin/data");
        assert_eq!(
            sub,
            std::path::PathBuf::from(r"D:\MY_Code\UDiskTools\apps\02-optimize\geek\bin\data")
        );
        // 绝对路径里若混入正斜杠也统一为反斜杠
        let abs = resolve_exe_path(base, "C:/Tools/Geek/geek.exe");
        assert_eq!(abs, std::path::PathBuf::from(r"C:\Tools\Geek\geek.exe"));
    }

    /// v1.93.1：浏览对话框目标——优先 exe 父目录并预填文件名；空 exe / 父目录不存在回退包目录。
    #[test]
    fn browse_target_prefers_exe_parent_and_falls_back() {
        let tmp = std::env::temp_dir().join(format!("udt-v1931-browse-{}", std::process::id()));
        let base = tmp.join("apps").join("geek");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();

        // exe 在已存在的 bin 子目录：定位 bin，预填文件名
        let (dir, file) = browse_target(&base, r"bin\tool.exe");
        assert_eq!(dir, bin);
        assert_eq!(file.as_deref(), Some("tool.exe"));

        // exe 为空（纯空白）：包目录，不预填文件名
        let (dir2, file2) = browse_target(&base, "   ");
        assert_eq!(dir2, base);
        assert_eq!(file2, None);

        // 推导的父目录不存在（填了尚未创建的子目录）：回退包目录，仍预填文件名
        let (dir3, file3) = browse_target(&base, r"missing\tool.exe");
        assert_eq!(dir3, base);
        assert_eq!(file3.as_deref(), Some("tool.exe"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// v1.93：740（ERROR_ELEVATION_REQUIRED）才触发自动提权，其它错误码不触发。
    #[test]
    fn elevation_error_recognized() {
        let need = std::io::Error::from_raw_os_error(740);
        assert_eq!(is_elevation_required(&need), cfg!(windows));
        assert!(!is_elevation_required(&std::io::Error::from_raw_os_error(
            5
        )));
        assert!(!is_elevation_required(&std::io::Error::from_raw_os_error(
            2
        )));
    }

    /// v1.93：直链来源在编辑器里显示为「第三方直链」，不再落到「无源（孤本）」。
    #[test]
    fn src_name_direct_is_third_party() {
        assert_eq!(src_name("direct"), "第三方直链");
        assert_eq!(src_name("github"), "GitHub 上游");
        assert_eq!(src_name("unknown"), "无源（孤本）");
    }

    /// v1.92 B：失败任务重试必须按任务来源分流——
    /// 第三方直链（网络孤版）回直链导入，GitHub 仓库任务才走 owner/name 解析。
    /// 回归「重试误把整条 URL 当 owner/name，报『仓库名格式应为 owner/name』」。
    #[test]
    fn retry_route_splits_direct_vs_github() {
        match App::retry_route(Some("https://geekuninstaller.com/geek.zip")) {
            RetryRoute::NetImport(url) => {
                assert_eq!(url, "https://geekuninstaller.com/geek.zip");
            }
            other => panic!("带 direct 的失败任务应走直链导入，实际 {other:?}"),
        }
        assert_eq!(
            App::retry_route(None),
            RetryRoute::GhImport,
            "GitHub 任务（direct=None）必须仍走仓库解析"
        );
    }

    #[test]
    fn sel_bytes_maps_cjk_selection() {
        // 右键菜单的剪切/复制/粘贴全靠这个换算：egui 光标是"第几个字符"，
        // String 要的是字节偏移，中文下两者不等（v1.54c）
        let text = "中文abc";
        let r =
            egui::text::CCursorRange::two(egui::text::CCursor::new(1), egui::text::CCursor::new(3));
        assert_eq!(sel_bytes(text, &r), (Some((3, 7)), 3)); // 选中 "文a"（3+3+1 字节）
        // 空选区 = 插入点（不是 None 选区时也要给出光标处的字节位置）
        let caret = egui::text::CCursorRange::one(egui::text::CCursor::new(2));
        assert_eq!(sel_bytes(text, &caret), (None, 6)); // "中文" 占 6 字节
        // 全选
        let all = egui::text::CCursorRange::select_all_str(text);
        assert_eq!(sel_bytes(text, &all), (Some((0, text.len())), 0));
    }

    #[test]
    fn scan_exes_counts_msi_as_program() {
        // v1.83：msi 和 exe 一样"双击就能装"，目录里只有一个 msi 也得能登记成程序
        let base = std::env::temp_dir().join(format!("udt-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("bin")).unwrap();
        std::fs::write(base.join("app.exe"), b"x").unwrap();
        std::fs::write(base.join("setup.msi"), b"y").unwrap();
        std::fs::write(base.join("readme.txt"), b"z").unwrap();
        std::fs::write(base.join("bin").join("tool.msi"), b"w").unwrap();
        assert_eq!(
            scan_exes(&base),
            vec![
                "app.exe".to_string(),
                "bin/tool.msi".to_string(),
                "setup.msi".to_string()
            ]
        );
        // 单文件判据与扫描同源：msi 认，zip 不认
        assert!(is_launchable(std::path::Path::new(r"C:\x\a.msi")));
        assert!(is_launchable(std::path::Path::new(r"C:\x\a.EXE")));
        assert!(!is_launchable(std::path::Path::new(r"C:\x\a.zip")));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn disconnected_msg_names_the_repo() {
        // v1.76：日志里连刷几条"后台任务意外结束"时，必须能看出是哪个包
        let m = App::disconnected_msg("ray-lea/argus");
        assert!(m.contains("ray-lea/argus"), "要带仓库地址：{m}");
        assert!(m.contains("没有回传结果"), "要说清是什么情况：{m}");
        assert!(m.contains("data/logs"), "要指向日志：{m}");
    }

    #[test]
    fn autoclose_step_fires_only_on_finish_edge() {
        // 有活干：记下有活，先不关
        assert_eq!(autoclose_step(0, 3, false, true), (3, false));
        // 从有活 → 全干完：这是边沿，排关闭
        assert_eq!(autoclose_step(3, 0, false, true), (0, true));
        // 还在跑（只是少了一条）→ 仍算有活，不关
        assert_eq!(autoclose_step(4, 1, false, true), (1, false));
        // 全干完但上一帧也没活（用户手动打开看历史、或关闭已触发过）→ 不关
        assert_eq!(autoclose_step(0, 0, false, true), (0, false));
        // 窗口本来就关着 → 不必排
        assert_eq!(autoclose_step(2, 0, false, false), (0, false));
        // 暂停着不算干完：窗口要留着让人点「继续」
        assert_eq!(autoclose_step(2, 0, true, true), (1, false));
        assert_eq!(autoclose_step(0, 0, true, true), (1, false));
    }

    #[test]
    fn one_check_outcome_proceeds_only_for_update_kind() {
        // v1.83：右键「检测更新」只有 `Update` 结论才排进更新队列，其余都只给状态栏文案
        let mk = |kind: updater::Kind| updater::PkgChange {
            kind,
            id: "geek".into(),
            name: "Geek".into(),
            local_version: "1.0".into(),
            remote_version: "2.0".into(),
            programs: Vec::new(),
        };
        assert!(one_check_outcome(&mk(updater::Kind::Update)).is_none());

        let same = one_check_outcome(&mk(updater::Kind::Same)).unwrap();
        assert!(same.contains("已是最新"), "{same}");
        let newer = one_check_outcome(&mk(updater::Kind::LocalNewer)).unwrap();
        assert!(newer.contains("比上游新"), "{newer}");
        let local = one_check_outcome(&mk(updater::Kind::LocalOnly)).unwrap();
        assert!(local.contains("没有可检测的上游来源"), "{local}");
        let fresh = one_check_outcome(&mk(updater::Kind::New)).unwrap();
        assert!(fresh.contains("源里新增"), "{fresh}");
    }

    /// v1.75：检查阶段核对资产用的规则，口径必须与 `install.rs` 分组建任务时一致
    #[test]
    fn pkg_asset_rules_follow_bundle_and_github_sources() {
        let mut p = Package::default();
        p.extra.insert(
            "package_source".into(),
            serde_json::json!({"repo": "a/b", "asset_include": "*-setup.exe"}),
        );
        let mut prog = crate::model::Program {
            exe: "x.exe".into(),
            ..Default::default()
        };
        prog.extra.insert(
            "source".into(),
            serde_json::json!({"type": "github", "repo": "c/d", "asset_exclude": ["*.apk"]}),
        );
        p.programs.push(prog);
        // 没有 bundle 程序 → 包级来源不参与（与更新时"只给 bundle 程序分组"一致）
        let rules = pkg_asset_rules(&p);
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].0, "c/d");
        assert_eq!(rules[0].1, "*", "空 asset_include 应当成 *");
        assert_eq!(rules[0].2, vec!["*.apk".to_string()]);
        // 加一个 bundle 程序 → 包级规则进来
        let mut b = crate::model::Program {
            exe: "y.exe".into(),
            ..Default::default()
        };
        b.extra
            .insert("source".into(), serde_json::json!({"type": "bundle"}));
        p.programs.push(b);
        let rules = pkg_asset_rules(&p);
        assert_eq!(rules.len(), 2);
        assert!(
            rules
                .iter()
                .any(|r| r.0 == "a/b" && r.1 == "*-setup.exe" && r.2.is_empty())
        );
    }

    /// v1.88：占位简介的判定——空 / 导入占位 / 程序体积串都要去 GitHub 重取，真简介不动
    #[test]
    fn desc_placeholder_detection() {
        assert!(desc_is_placeholder(""));
        assert!(desc_is_placeholder("   "));
        assert!(desc_is_placeholder(
            "从 xpilotcn/UDiskTools 导入（v1.87.0）"
        ));
        assert!(desc_is_placeholder(
            "UDiskTools.exe：8,421,888 B（≈ 8.03 MB）"
        ));
        assert!(!desc_is_placeholder(
            "Rust + GPUI 的现代 Windows 任务管理器"
        ));
        assert!(!desc_is_placeholder("从 0 到 1 的折腾记录")); // 不是导入占位
    }

    #[test]
    fn updated_stamp_prefers_updated_then_added() {
        let mut p = Package::default();
        // 两个时间都没有 → 短横
        assert_eq!(fmt_updated(&p), "—");
        // 老条目只有 added_at → 用导入时刻，别显示空
        p.extra.insert(
            "added_at".into(),
            serde_json::json!("2026-12-20T22:20:00+08:00"),
        );
        assert_eq!(fmt_updated(&p), "12-20 22:20");
        // 有 updated_at 就用它
        p.extra.insert(
            "updated_at".into(),
            serde_json::json!("2026-12-23T09:53:29+08:00"),
        );
        assert_eq!(fmt_updated(&p), "12-23 09:53");
        // 空串按"没有"处理，退回 added_at
        p.extra.insert("updated_at".into(), serde_json::json!(""));
        assert_eq!(fmt_updated(&p), "12-20 22:20");
        // 详情页只要年月日
        assert_eq!(fmt_day("2026-12-23T09:53:29+08:00"), "2026-12-23");
        assert_eq!(fmt_day(""), "—");
        assert_eq!(fmt_day("2026-12-23"), "2026-12-23");
    }

    /// v1.66 回归：总进度只统计当前这一批。
    ///
    /// 上一批已经下完的任务会一直留在 `upds` 里（下载中心要显示结果），
    /// 以前它们也被算进分母，于是只更新 1 个包却显示「4/5 包」。
    #[test]
    fn tally_upd_batch_counts_only_current_batch() {
        // 上一批：4 个都下完了
        let mut v = vec![(0u64, true, false, 0u64, 0u64); 4];
        // 当前批：1 个刚起、还没拿到总量
        v.push((1, false, false, 0, 0));
        assert_eq!(tally_upd_batch(v.clone(), 1, 0), Some((0, 1, 0.0)));
        // 它下到一半 → 分母仍是 1
        let mut half = v.clone();
        *half.last_mut().unwrap() = (1, false, false, 50, 100);
        assert_eq!(tally_upd_batch(half, 1, 0), Some((0, 1, 0.5)));
        // 同一批又排了 2 个还没轮到 → 3 个包
        assert_eq!(tally_upd_batch(v.clone(), 1, 2), Some((0, 3, 0.0)));
        // 下完 → 1/1
        let mut fin = v.clone();
        *fin.last_mut().unwrap() = (1, true, false, 0, 0);
        assert_eq!(tally_upd_batch(fin, 1, 0), Some((1, 1, 1.0)));
        // 只剩上一批的任务（刚启动、还没开新批）→ 这一批不存在
        assert_eq!(
            tally_upd_batch(vec![(0u64, true, false, 0u64, 0u64); 2], 1, 0),
            None
        );
    }

    #[test]
    fn split_args_quotes() {
        assert!(split_args("").is_empty());
        assert_eq!(split_args("--a 1"), vec!["--a", "1"]);
        assert_eq!(
            split_args("--path \"C:/a b/c\" --x"),
            vec!["--path", "C:/a b/c", "--x"]
        );
        assert_eq!(split_args("  \"\"  "), vec![""]);
    }

    /// v1.41 核心回归：正在下载时再点"拉取并新建"，必须排队而不是被静默拒绝
    #[test]
    fn queue_plan_queues_while_busy() {
        let mut q = std::collections::VecDeque::new();
        let running = vec![("aaa/one".to_string(), None)];
        assert_eq!(queue_plan(&[], &q, "bbb/two", None, true), QueuePlan::Start);
        // 槽位被占满（或还有排队的）→ 排队
        assert_eq!(
            queue_plan(&running, &q, "bbb/two", None, false),
            QueuePlan::Enqueue
        );
        // 同一个 repo 重复点 → 只提示
        assert_eq!(
            queue_plan(&running, &q, "aaa/one", None, false),
            QueuePlan::Duplicate
        );
        // 队列里已经有别人、当前还有空槽 → 仍然排队（不能插队抢跑）
        q.push_back(GhQueued {
            repo: "bbb/two".into(),
            cat: "系统工具".into(),
            asset: None,
            suffix: String::new(),
        });
        assert_eq!(
            queue_plan(&[], &q, "ccc/three", None, true),
            QueuePlan::Enqueue
        );
        assert_eq!(
            queue_plan(&[], &q, "bbb/two", None, true),
            QueuePlan::Duplicate
        );
        // v1.55：同一仓库的另一个资产不算重复（队列非空所以是排队，不是立即开工）
        assert_eq!(
            queue_plan(&[], &q, "bbb/two", Some("b-portable.zip"), true),
            QueuePlan::Enqueue
        );
        let empty: std::collections::VecDeque<GhQueued> = std::collections::VecDeque::new();
        assert_eq!(
            queue_plan(&[], &empty, "bbb/two", Some("b-portable.zip"), true),
            QueuePlan::Start
        );
        assert_eq!(
            queue_plan(&running, &q, "aaa/one", Some("a-setup.exe"), false),
            QueuePlan::Enqueue
        );
    }

    /// v1.43：★ 数字要短，别把详情页那行 meta 挤换行
    #[test]
    fn fmt_stars_shrinks_long_numbers() {
        assert_eq!(fmt_stars(0), "0");
        assert_eq!(fmt_stars(999), "999");
        assert_eq!(fmt_stars(1234), "1.2k");
        assert_eq!(fmt_stars(12_400), "12k");
        assert_eq!(fmt_stars(1_200_000), "1.2m");
    }

    // ---- v1.52 迁移：清单搬运 ----

    /// v1.83：顶栏「刷新」的真活儿——重扫磁盘上的真实占用。
    /// 这里用两个包把三种情况都走到：体积过期（要改）、目录不在（要计数）、引用包（要跳过）。
    #[test]
    fn rescan_pkg_sizes_updates_stale_and_counts_missing() {
        let root = std::env::temp_dir().join("udt-v183-rescan");
        let _ = std::fs::remove_dir_all(&root);
        let pkg_dir = root.join("apps").join("p1");
        std::fs::create_dir_all(&pkg_dir).unwrap();
        std::fs::write(pkg_dir.join("a.exe"), vec![0u8; 1000]).unwrap();
        std::fs::write(pkg_dir.join("b.dll"), vec![0u8; 500]).unwrap();

        let mk = |id: &str, size: Option<u64>, progs: usize| {
            let mut p = Package {
                id: id.to_string(),
                name: id.to_string(),
                ..Default::default()
            };
            for i in 0..progs {
                p.programs.push(crate::model::Program {
                    id: format!("{id}-{i}"),
                    name: "A".into(),
                    exe: "a.exe".into(),
                    ..Default::default()
                });
            }
            if let Some(s) = size {
                p.extra
                    .insert("size_bytes".to_string(), serde_json::json!(s));
            }
            p
        };

        let mut pkgs = vec![
            mk("p1", Some(1), 1),   // 记录 1 B，磁盘上 1500 B → 要改
            mk("gone", Some(9), 1), // 目录不存在，但清单里有程序 → 记一次 missing
        ];
        // 引用包：指向一个真实存在的外部目录，体积不该被这里改写
        let ext = root.join("ext-pkg");
        std::fs::create_dir_all(&ext).unwrap();
        std::fs::write(ext.join("x.exe"), vec![0u8; 7]).unwrap();
        let mut refp = mk("ref", Some(7), 1);
        refp.extra
            .insert("mode".to_string(), serde_json::json!("reference"));
        refp.extra.insert(
            "ref_path".to_string(),
            serde_json::json!(ext.to_string_lossy()),
        );
        pkgs.push(refp);

        let (resized, missing) = rescan_pkg_sizes(&mut pkgs, &root);
        assert_eq!(resized, 1, "只有 p1 体积该变");
        assert_eq!(missing, 1, "gone 的目录不在，要报一次");
        assert_eq!(pkg_size(&pkgs[0]), 1500, "p1 要按磁盘实际算");
        assert_eq!(pkg_size(&pkgs[1]), 9, "目录不在时不乱改原值");
        assert_eq!(pkg_size(&pkgs[2]), 7, "引用包不动");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// v1.90.1 回归：导入 / 补下载路径没写 `size_bytes` 时（键直接缺失），
    /// 启动后台核对必须按磁盘实际补上，否则详细列表「大小」列一直显示「—」。
    #[test]
    fn rescan_pkg_sizes_fills_missing_size_key() {
        let root = std::env::temp_dir().join("udt-v1901-missing-size");
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("apps").join("fresh");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.exe"), vec![0u8; 1234]).unwrap();

        let mut p = Package {
            id: "fresh".to_string(),
            name: "fresh".to_string(),
            ..Default::default()
        };
        p.programs.push(crate::model::Program {
            id: "fresh-0".to_string(),
            name: "a.exe".to_string(),
            exe: "a.exe".to_string(),
            default: true,
            ..Default::default()
        });
        assert_eq!(pkg_size(&p), 0, "前置：缺 size_bytes 时按 0 显示");

        let (resized, missing) = rescan_pkg_sizes(std::slice::from_mut(&mut p), &root);
        assert_eq!(resized, 1, "缺键的包也要算一次并写回");
        assert_eq!(missing, 0);
        assert_eq!(pkg_size(&p), 1234, "应补上磁盘真实字节数");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn apps_size_cache_roundtrip_and_path_guard() {
        let root = std::env::temp_dir().join("udt-v191-apps-cache");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("data")).unwrap();
        let apps = root.join("apps");
        std::fs::create_dir_all(&apps).unwrap();
        assert_eq!(
            load_apps_size_cache(&root, &apps),
            None,
            "无缓存文件时为 None"
        );

        save_apps_size_cache(&root, &apps, 2_627_354_494);
        assert_eq!(
            load_apps_size_cache(&root, &apps),
            Some(2_627_354_494),
            "同路径缓存应原样读回"
        );

        // 迁移后 apps 根变化：旧路径缓存不得套用到新目录
        let apps2 = root.join("apps-moved");
        std::fs::create_dir_all(&apps2).unwrap();
        assert_eq!(
            load_apps_size_cache(&root, &apps2),
            None,
            "路径不一致必须失效"
        );

        // 损坏 JSON 按无缓存处理，不能让启动崩掉
        std::fs::write(root.join("data").join("apps_size.json"), "{not json").unwrap();
        assert_eq!(load_apps_size_cache(&root, &apps), None);
        let _ = std::fs::remove_dir_all(&root);
    }

    fn tmp_json(name: &str, body: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("udt-v152-tests");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(name);
        std::fs::write(&p, body).unwrap();
        p
    }

    /// 干净形态：顶层就是 {categories, packages}
    #[test]
    fn read_list_plain() {
        let p = tmp_json(
            "plain.json",
            r#"{"categories":[{"id":"c1","name":"系统"}],"packages":[{"id":"p1","name":"A","category_id":"c1","dir":"apps/c1/p1"}]}"#,
        );
        let c = read_list_file(&p).unwrap();
        assert_eq!(c.categories.len(), 1);
        assert_eq!(c.packages.len(), 1);
        assert_eq!(c.packages[0].id, "p1");
    }

    /// 带 UTF-8 BOM（记事本另存 / PowerShell 转一道都会带上）必须照读不误
    #[test]
    fn read_list_tolerates_bom() {
        let body = "\u{feff}{\"packages\":[{\"id\":\"p1\",\"name\":\"A\",\"category_id\":\"c1\"}]}";
        let p = tmp_json("bom.json", body);
        let c = read_list_file(&p).unwrap();
        assert_eq!(c.packages.len(), 1);
    }

    /// 被包了一层（catalog / data / source）也要认
    #[test]
    fn read_list_wrapped() {
        let body = r#"{"catalog":{"packages":[{"id":"p2","name":"B","category_id":"c2"}]}}"#;
        let p = tmp_json("wrapped.json", body);
        let c = read_list_file(&p).unwrap();
        assert_eq!(c.packages[0].id, "p2");
    }

    /// 只有 packages 数组：按包里出现的 category_id 自建最小分类，别把包弄丢
    #[test]
    fn read_list_packages_only_builds_categories() {
        let body = r#"{"packages":[
            {"id":"p1","name":"A","category_id":"c1"},
            {"id":"p2","name":"B","category_id":"c2"},
            {"id":"p3","name":"C","category_id":"c1"}]}"#;
        let p = tmp_json("pkgs.json", body);
        let c = read_list_file(&p).unwrap();
        assert_eq!(c.packages.len(), 3);
        let mut ids: Vec<&str> = c.categories.iter().map(|x| x.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, vec!["c1", "c2"]);
    }

    /// 空文件 / 非 json / 认不出的 json 都要给人话，而不是 serde 的行列号
    #[test]
    fn read_list_errors_are_readable() {
        let empty = tmp_json("empty.json", "");
        assert!(read_list_file(&empty).unwrap_err().contains("空"));
        let bad = tmp_json("bad.json", "{不是 json");
        assert!(read_list_file(&bad).unwrap_err().contains("JSON"));
        let odd = tmp_json("odd.json", r#"{"foo":1}"#);
        assert!(read_list_file(&odd).unwrap_err().contains("认不出"));
    }

    /// 合并语义：分类缺则补、包按 id 去重且本地优先、新条目标来源
    #[test]
    fn merge_only_fills_gaps_local_wins() {
        let mut local = crate::model::Catalog::empty_with_categories();
        local.categories.push(crate::model::Category {
            id: "c1".into(),
            name: "本地起的名字".into(),
            dir: String::new(),
            order: 0,
            extra: crate::model::Extra::new(),
        });
        local.packages.push(crate::model::Package {
            id: "p1".into(),
            name: "本地版本".into(),
            category_id: "c1".into(),
            ..Default::default()
        });

        let mut remote = crate::model::Catalog::empty_with_categories();
        remote.categories.push(crate::model::Category {
            id: "c1".into(),
            name: "远端名字".into(),
            dir: String::new(),
            order: 0,
            extra: crate::model::Extra::new(),
        });
        remote.categories.push(crate::model::Category {
            id: "c9".into(),
            name: "远端独有".into(),
            dir: String::new(),
            order: 9,
            extra: crate::model::Extra::new(),
        });
        remote.packages.push(crate::model::Package {
            id: "p1".into(),
            name: "远端版本".into(),
            category_id: "c1".into(),
            ..Default::default()
        });
        remote.packages.push(crate::model::Package {
            id: "p2".into(),
            name: "新的".into(),
            category_id: "c9".into(),
            ..Default::default()
        });

        let (added, skipped, new_cats) = merge_catalog_into(&mut local, remote, "local");
        assert_eq!((added, skipped, new_cats), (1, 1, 1));
        // 本地已有的包一个字段都没被动过
        let p1 = local.packages.iter().find(|p| p.id == "p1").unwrap();
        assert_eq!(p1.name, "本地版本");
        // 本地分类名没被远端冲掉
        let c1 = local.categories.iter().find(|c| c.id == "c1").unwrap();
        assert_eq!(c1.name, "本地起的名字");
        // 新包带来源标记
        let p2 = local.packages.iter().find(|p| p.id == "p2").unwrap();
        assert_eq!(
            p2.extra.get("source_origin").and_then(|v| v.as_str()),
            Some("local")
        );
    }

    // ---- v1.84 说明区缓存 / 体积统计 ----

    /// 正文序号只在 `set_l2` 里推进：换内容就 +1，供说明区缓存判失效
    #[test]
    fn set_l2_bumps_serial() {
        let mut d = Detail {
            pkg_id: "p".into(),
            l2: L2::Idle,
            l2_serial: 0,
            l2_shown: L2_PREVIEW_LINES,
            l2_local: false,
            l2_note: None,
            l2_hidden: false,
            note: Note::Missing,
            vars: Vars::Idle,
            vars_t0: None,
        };
        let s0 = d.l2_serial;
        set_l2(&mut d, L2::Loading);
        assert_eq!(d.l2_serial, s0.wrapping_add(1));
        set_l2(&mut d, L2::Ok("正文".into(), "本地说明".into()));
        assert_eq!(d.l2_serial, s0.wrapping_add(2));
        let s1 = d.l2_serial;
        // 同样内容再设一次也算「换了」，宁可多算一帧也不能显示旧正文
        set_l2(&mut d, L2::Ok("正文".into(), "本地说明".into()));
        assert_eq!(d.l2_serial, s1.wrapping_add(1));
    }

    /// junction / 符号链接不能被算进体积，也不能把递归带进循环。
    /// Windows 上建 junction 用 `mklink /J`；建不出来（权限/环境限制）就跳过断言。
    #[cfg(windows)]
    #[test]
    fn dir_bytes_skips_junction() {
        let root = std::env::temp_dir().join("udt-v184-junction");
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("lib");
        let outside = root.join("outside");
        std::fs::create_dir_all(&lib).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(lib.join("real.bin"), vec![0u8; 100]).unwrap();
        // 库目录里塞一个指回自己的 junction：跟随后会无限递归，按 lstat 语义应直接跳过
        let link = lib.join("loop");
        let st = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&lib)
            .status();
        let made = matches!(&st, Ok(s) if s.success()) && link.exists();
        if !made {
            eprintln!("跳过：当前环境建不出 junction");
            let _ = std::fs::remove_dir_all(&root);
            return;
        }
        // 外层 100 B 真实文件 + junction 指向的大文件都不该算进来
        std::fs::write(outside.join("big.bin"), vec![0u8; 10_000]).unwrap();
        assert_eq!(dir_bytes(&lib), 100, "junction 被算进体积了");

        let _ = std::fs::remove_dir_all(&root);
    }
}
