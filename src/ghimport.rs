//! GitHub 一键导入：粘一个项目 URL，自动拉最新 release 的 **Windows x64** 包并摊到 staging。
//!
//! 分工刻意切干净：本模块只碰"网络 + 临时目录"，**不碰 `catalog.json`、不碰 `apps/`**。
//! 落地与登记由主线程在 [`crate::app`] 里做——清单是单文件，多个线程同时写必然互相覆盖。
//!
//! 进度用 [`Live`]（原子量 + 一把短锁）承载：下载回调在 worker 线程上高频调用，
//! UI 每帧读一次快照，谁也不等谁。

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use crate::variants::{Form, Platform, form_of, platform_of, usable};
use crate::{fetch, model};

/// v1.55：清单里的一条候选（新建软件包时给用户挑的那份"下载清单"）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cand {
    pub name: String,
    pub size: u64,
    pub form: Form,
}

impl Cand {
    /// 形态的中文标签（安装版 / 便携版 / 单文件 / 安装包 / 压缩包）
    pub fn form_label(&self) -> &'static str {
        self.form.label()
    }
}

/// 用户挑完之后的下载要求：下哪个资产，包名要不要带形态后缀。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Want {
    pub asset: String,
    /// `""` 表示不加后缀；多选时填「（安装版）」这类，免得两个同名包。
    pub suffix: String,
}

/// 32 位 / 非 x64 一律不列（一键导入的产物双击就得能跑）。
fn arch_reject(n: &str) -> bool {
    const NO_ARCH: &[&str] = &[
        "arm64", "aarch64", "armv7", "armhf", "win32", "i386", "ia32", "32bit", "x86-32",
    ];
    (n.contains("x86") && !n.contains("x86_64") && !n.contains("x64"))
        || NO_ARCH.iter().any(|k| n.contains(k))
}

/// v1.55：列出这个 release 里所有能给 Windows 用的资产，按「安装版 → 便携版 →
/// 单文件 → 安装包 → 压缩包」排，同类体积大的在前。
///
/// 与 [`pick_windows`] 的区别：那个只回一个"默认答案"，这个回全部候选，
/// 让新建软件包时把选择权交给用户（v1.55 需求方明确要求）。
pub fn candidates(rel: &fetch::Release) -> Vec<Cand> {
    let mut out: Vec<Cand> = Vec::new();
    for a in &rel.assets {
        if platform_of(&a.name) != Platform::Win || !usable(&a.name) {
            continue;
        }
        let n = a.name.to_ascii_lowercase();
        if arch_reject(&n) {
            continue;
        }
        out.push(Cand {
            name: a.name.clone(),
            size: a.size,
            form: form_of(&a.name, a.size),
        });
    }
    let rank = |f: Form| match f {
        Form::Installer => 0u8,
        Form::Portable => 1,
        Form::Single => 2,
        Form::Bundle => 3,
        Form::Archive => 4,
    };
    out.sort_by(|a, b| {
        rank(a.form)
            .cmp(&rank(b.form))
            .then(b.size.cmp(&a.size))
            .then(a.name.cmp(&b.name))
    });
    out
}

/// v1.55：读项目说明（release 正文 + README）判"用户更可能想要哪一种"。
///
/// 返回值里正数是便携倾向、负数是安装倾向。需求方点出的两类真实情况：
/// 替换系统组件的工具（驱动 / 服务 / 右键菜单）必须走安装版才有权限；
/// 纯工具类则便携版开箱即用，所以这里只认"说明里写明的倾向"，不猜。
pub fn form_bias(text: &str) -> i32 {
    const PORTABLE: &[(&str, i32)] = &[
        ("portable", 2),
        ("no install", 3),
        ("no installer", 3),
        ("without installation", 3),
        ("standalone", 2),
        ("unzip", 2),
        ("extract and run", 2),
        ("just run", 1),
        ("绿色版", 2),
        ("免安装", 3),
        ("解压即用", 3),
        ("无需安装", 3),
    ];
    const INSTALLER: &[(&str, i32)] = &[
        ("installer", 2),
        ("setup.exe", 2),
        ("requires admin", 3),
        ("run as admin", 2),
        ("administrator", 2),
        ("admin rights", 2),
        ("shell extension", 3),
        ("context menu", 1),
        ("service", 1),
        ("driver", 1),
        ("安装程序", 2),
        ("需要管理员", 3),
        ("以管理员身份", 2),
        ("写入系统", 2),
    ];
    let t = text.to_ascii_lowercase();
    let mut score = 0;
    for (k, w) in PORTABLE {
        score += t.matches(k).count() as i32 * w;
    }
    for (k, w) in INSTALLER {
        score -= t.matches(k).count() as i32 * w;
    }
    score
}

/// v1.55：给清单挑一个默认勾选，并给出"为什么选它"的一句话。
///
/// 顺序：只有一类 → 就选那类；两类都有 → 看说明文本倾向；
/// 说明里没写倾向 → 回到 v1.30 定的"安装版优先"。
pub fn suggest(rel: &fetch::Release, cands: &[Cand], readme: Option<&str>) -> (usize, String) {
    if cands.is_empty() {
        return (0, String::new());
    }
    let is_inst = |c: &Cand| c.form == Form::Installer;
    let has_inst = cands.iter().any(is_inst);
    let has_port = cands.iter().any(|c| !is_inst(c));
    if has_inst && !has_port {
        return (0, "上游只提供安装版".to_string());
    }
    if has_port && !has_inst {
        let i = cands.iter().position(|c| !is_inst(c)).unwrap_or(0);
        return (i, "上游只提供便携/免安装版本".to_string());
    }
    let mut text = rel.body.clone();
    if let Some(r) = readme {
        text.push('\n');
        text.push_str(r);
    }
    let bias = form_bias(&text);
    if bias > 0 {
        let i = cands.iter().position(|c| !is_inst(c)).unwrap_or(0);
        return (i, "说明里写明便携 / 免安装，默认选便携版".to_string());
    }
    if bias < 0 {
        let i = cands.iter().position(is_inst).unwrap_or(0);
        return (
            i,
            "说明里提到安装程序 / 需要管理员权限，默认选安装版".to_string(),
        );
    }
    let i = cands.iter().position(is_inst).unwrap_or(0);
    (
        i,
        "说明里没写明显倾向，按默认规则（安装版优先）".to_string(),
    )
}

/// 从挑好的 [`Want`] 里取资产：名字精确匹配（忽略大小写）。
fn asset_of<'a>(rel: &'a fetch::Release, want: &Want) -> Result<&'a fetch::Asset, String> {
    rel.assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(&want.asset))
        .ok_or_else(|| {
            let names: Vec<String> = rel.assets.iter().take(6).map(|a| a.name.clone()).collect();
            format!(
                "release {} 里没有资产「{}」（可选：{}）",
                rel.tag,
                want.asset,
                names.join(" / ")
            )
        })
}

/// 下载任务所处的阶段。数值用于 `AtomicU8` 存储。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// 查最新 release（列表 + 挑资产）
    Api = 0,
    /// 下资产
    Download = 1,
    /// 解压 / 找 exe
    Unpack = 2,
    /// 已交给主线程登记
    Done = 3,
    Failed = 4,
    Cancelled = 5,
    /// v1.42：用户点了暂停，分片留着，点"继续"从断点接着下
    Paused = 6,
}

impl Phase {
    pub fn from_u8(v: u8) -> Phase {
        match v {
            1 => Phase::Download,
            2 => Phase::Unpack,
            3 => Phase::Done,
            4 => Phase::Failed,
            5 => Phase::Cancelled,
            6 => Phase::Paused,
            _ => Phase::Api,
        }
    }

    #[allow(dead_code)]
    pub fn label(self) -> &'static str {
        match self {
            Phase::Api => "读取 release",
            Phase::Download => "下载中",
            Phase::Unpack => "解压并检查",
            Phase::Done => "已完成",
            Phase::Failed => "失败",
            Phase::Cancelled => "已取消",
            Phase::Paused => "已暂停",
        }
    }

    /// 还在"干活"（暂停不算——线程已经退出来等着被重新拉起）
    pub fn running(self) -> bool {
        matches!(self, Phase::Api | Phase::Download | Phase::Unpack)
    }
}

/// 下载任务的共享状态（worker 写，UI 读）。
#[derive(Debug)]
pub struct Live {
    phase: AtomicU8,
    got: AtomicU64,
    total: AtomicU64,
    hint: Mutex<String>,
    pub cancel: AtomicBool,
    /// v1.42：暂停开关。置位后下载线程在下一个 64 KB 块处停手（分片保留），
    /// 主线程收到 `fetch::PAUSED` 后把任务标成"已暂停"
    pub pause: AtomicBool,
}

/// 给 UI 看的一帧快照（`Copy` 不了，`hint` 是 String）
#[derive(Debug, Clone)]
pub struct Snap {
    pub phase: Phase,
    pub got: u64,
    pub total: u64,
    pub hint: String,
}

impl Default for Live {
    fn default() -> Self {
        Self::new()
    }
}

impl Live {
    pub fn new() -> Live {
        Live {
            phase: AtomicU8::new(Phase::Api as u8),
            got: AtomicU64::new(0),
            total: AtomicU64::new(0),
            hint: Mutex::new(String::new()),
            cancel: AtomicBool::new(false),
            pause: AtomicBool::new(false),
        }
    }

    pub fn set(&self, p: Phase, got: u64, total: u64, hint: impl Into<String>) {
        self.phase.store(p as u8, Ordering::Relaxed);
        self.got.store(got, Ordering::Relaxed);
        self.total.store(total, Ordering::Relaxed);
        if let Ok(mut h) = self.hint.lock() {
            let s = hint.into();
            if *h != s {
                *h = s;
            }
        }
    }

    pub fn set_phase(&self, p: Phase) {
        self.phase.store(p as u8, Ordering::Relaxed);
    }

    pub fn snap(&self) -> Snap {
        Snap {
            phase: Phase::from_u8(self.phase.load(Ordering::Relaxed)),
            got: self.got.load(Ordering::Relaxed),
            total: self.total.load(Ordering::Relaxed),
            hint: self.hint.lock().map(|h| h.clone()).unwrap_or_default(),
        }
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// v1.42：暂停。下载线程在下一个数据块处收手，已写下的字节留在文件里
    pub fn pause(&self) {
        self.pause.store(true, Ordering::Relaxed);
    }
}

/// 一次成功导入的产物。目录还在 `data/staging/` 下，等主线程搬走。
#[derive(Debug, Clone)]
pub struct Imported {
    pub repo: String,
    pub tag: String,
    pub version: String,
    /// 包显示名（release 名 > 仓库名）
    pub name: String,
    /// release 正文里提炼的一句话简介
    pub desc: String,
    pub homepage: String,
    pub asset: String,
    pub staging: PathBuf,
    /// 相对 staging 的 exe 路径（正斜杠）
    pub exe_rel: String,
    /// v1.60：网络孤版带回来的上游探测结果（大小 / ETag）；GitHub 导入恒为 None
    pub probe: Option<crate::direct::Probe>,
}

/// 从用户粘贴的内容里认出 `owner/repo`。
///
/// 接受：`https://github.com/owner/repo`、带 `/releases/tag/v1.2.3` 的完整链接、
/// `github.com/owner/repo.git`、`git@github.com:owner/repo.git`、裸 `owner/repo`。
pub fn parse_repo(input: &str) -> Result<String, String> {
    let raw = input.trim();
    if raw.is_empty() {
        return Err("先粘一个 GitHub 项目地址，例如 https://github.com/Ray-lea/Argus".to_string());
    }
    let s = raw
        .trim_start_matches("git@github.com:")
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.")
        .trim_start_matches("github.com/")
        .trim_start_matches("Github.com/");
    // 去掉 query / fragment / 结尾斜杠
    let s = s
        .split(['?', '#'])
        .next()
        .unwrap_or(s)
        .trim_end_matches('/');
    let mut parts = s.split('/').filter(|p| !p.is_empty());
    let owner = parts.next().unwrap_or("");
    let repo = parts.next().unwrap_or("");
    let repo = repo.trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() {
        return Err(format!(
            "认不出仓库：{raw}\n要的是 owner/repo，例如 https://github.com/owner/repo"
        ));
    }
    // 允许 owner 里带合法字符校验，挡住"整段 URL 粘错"的情况
    let ok = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if !ok(owner) || !ok(repo) {
        return Err(format!("仓库名里有非法字符：{owner}/{repo}"));
    }
    Ok(format!("{owner}/{repo}"))
}

/// 从 release 资产里挑 **Windows x64** 包。
/// 从 release 资产里挑**默认要装的那一个**：Windows 优先，安装版再优先。
///
/// v1.30 起规则改成"安装版 > 便携版 > 单文件 > 其它压缩包"（需求方明确要求：
/// 同时提供安装版和便携版时默认拿安装版），其余平台（macOS / Linux / Android）
/// 一律不进主流程——它们由详情页的"其他版本"按需下载。
/// 仍然保留两条来自实物的经验：
/// 1. arm64 / 32 位的 Windows 包直接否决：一键导入的产物双击就得能跑；
/// 2. `webview2 / offline / bundle / runtime` 这类捆了整套运行时的包降到最后，
///    几百 MB 的 WebView2 塞进 U 盘纯属浪费。
pub fn pick_windows(rel: &fetch::Release) -> Option<&fetch::Asset> {
    use crate::variants::{Form, Platform, form_of, platform_of, usable};
    const FAT: &[&str] = &["webview2", "offline", "bundle", "full-runtime", "runtime"];
    const NO_ARCH: &[&str] = &[
        "arm64", "aarch64", "armv7", "armhf", "win32", "i386", "ia32", "32bit", "x86-32",
    ];

    /// 排序键：捆绑包降权 → 形态 → 位宽 → 体积
    type Key = (u8, u8, u8, std::cmp::Reverse<u64>);
    let mut best: Option<(Key, &fetch::Asset)> = None;
    for a in &rel.assets {
        if platform_of(&a.name) != Platform::Win || !usable(&a.name) {
            continue;
        }
        let n = a.name.to_ascii_lowercase();
        // 32 位：裸 x86 且不是 x86_64/x64
        if (n.contains("x86") && !n.contains("x86_64") && !n.contains("x64"))
            || NO_ARCH.iter().any(|k| n.contains(k))
        {
            continue;
        }
        let fat = if FAT.iter().any(|k| n.contains(k)) {
            1
        } else {
            0
        };
        let form = match form_of(&a.name, a.size) {
            Form::Installer => 0u8,
            Form::Portable => 1,
            Form::Single => 2,
            Form::Bundle => 3,
            Form::Archive => 4,
        };
        let wide = if n.contains("x64")
            || n.contains("x86_64")
            || n.contains("amd64")
            || n.contains("win64")
            || n.contains("64bit")
        {
            0u8
        } else {
            1
        };
        let key = (fat, form, wide, std::cmp::Reverse(a.size));
        if best.map(|(k, _)| key < k).unwrap_or(true) {
            best = Some((key, a));
        }
    }
    best.map(|(_, a)| a)
}

/// 在解压结果里挑主程序。
///
/// 与 `fetch::locate_exe` 的区别：那个要求"文件名精确匹配或全目录只有一个 exe"，
/// 一键导入拿不到上游 exe 名，所以这里按**体积最大**猜主程序（工具类程序基本都是这样），
/// 并排除 uninstall / setup / update / crash 这类辅助程序。
///
/// v1.60：第三方整包（如 LANDrop）常把 `VC_redist.x64.exe`、`dxsetup.exe` 一起打进去，
/// 它们体积往往比主程序还大——只按体积挑会挑到运行库安装器。所以这类"装依赖的 exe"
/// 一律拉黑，剩下再按体积挑。
pub(crate) fn pick_main_exe(dir: &Path) -> Option<PathBuf> {
    let mut all: Vec<PathBuf> = Vec::new();
    collect_exes(dir, 0, &mut all);
    let bad = |p: &Path| {
        let n = p
            .file_name()
            .map(|s| s.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        [
            "unins",
            "setup",
            "install",
            "update",
            "crash",
            "helper",
            "elevate",
            // 运行库 / 依赖安装器（第三方整包常把它们一起打进来，体积还比主程序大）
            "vc_redist",
            "vcredist",
            "redist",
            "dxsetup",
            "directx",
            "dotnet",
            "ndp4",
            "oalinst",
            "touchup",
        ]
        .iter()
        .any(|k| n.contains(k))
    };
    let cands: Vec<PathBuf> = all.into_iter().filter(|p| !bad(p)).collect();
    if cands.is_empty() {
        return None;
    }
    cands
        .into_iter()
        .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
}

/// v1.39：清掉同一次导入的**旧扩展名**载荷（`gh-<id>.zip` 之于 `gh-<id>.exe`）。
///
/// 保命点：只删"前缀相同但目标名不同"的文件，当前要用的 `keep` 一个字节都不碰——
/// 它可能就是上次断点续传留下的半截，删了续传就白做了。
fn prune_payloads(stage_root: &Path, id: &str, keep: &Path) {
    let Ok(rd) = std::fs::read_dir(stage_root) else {
        return;
    };
    let prefix = format!("gh-{id}.");
    for e in rd.flatten() {
        let p = e.path();
        if p == *keep || !p.is_file() {
            continue;
        }
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with(&prefix) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// v1.42：清掉某个 repo 在 staging 里剩下的半截载荷（暂停后用户选择"不要了"）。
///
/// 只认 `gh-<id>.<ext>` 与 `gh-<id>/`：同一个 staging 目录下还躺着别的仓库的分片，
/// 一律不许碰——那是别人暂停中的任务。
/// staging 里的任务键：同一仓库多选资产时，每个资产各占一个目录 / 载荷名。
pub fn stage_key(repo: &str, asset: Option<&str>) -> String {
    let id = model::slug(repo.split('/').nth(1).unwrap_or(repo));
    match asset {
        Some(a) => format!("{id}-{}", model::slug(a)),
        None => id,
    }
}

/// v1.55：按资产粒度清分片（多选时不能把兄弟资产的分片一起删掉）
pub fn drop_partial_asset(root: &Path, repo: &str, asset: Option<&str>) {
    let id = stage_key(repo, asset);
    let stage_root = root.join("data").join("staging");
    let _ = std::fs::remove_dir_all(stage_root.join(format!("gh-{id}")));
    let prefix = format!("gh-{id}.");
    if let Ok(rd) = std::fs::read_dir(&stage_root) {
        for e in rd.flatten() {
            let p = e.path();
            let name = p
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            if p.is_file() && name.starts_with(&prefix) {
                let _ = std::fs::remove_file(&p);
            }
        }
    }
    crate::log::info(format!("已清掉暂停的分片：{repo}"));
}

fn collect_exes(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 4 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_exes(&p, depth + 1, out);
        } else if p
            .extension()
            .map(|x| x.eq_ignore_ascii_case("exe"))
            .unwrap_or(false)
        {
            out.push(p);
        }
    }
}

/// 从 release 正文里提炼一句简介：取第一段非空、非标题、非徽章、非表格的文字，压到 120 字内。
///
/// 实测上游正文开头多半是这些不东西：语言导航行（`简体中文 · [繁體中文](...)`）、
/// 资产表格（`| | x64 | ARM64 |`）、徽章图片、分隔线。跳过它们才拿得到真正的描述句。
fn digest(body: &str) -> String {
    for line in body.lines() {
        let l = line.trim();
        if l.is_empty()
            || l.starts_with('#')
            || l.starts_with('|')
            || l.starts_with("![")
            || l.starts_with("[!")
            || l.starts_with('<')
            || l.starts_with("```")
            || l.starts_with('>')
            || l.starts_with("---")
            || l.starts_with("* ")
            || l.starts_with("- ")
            || l.starts_with("1.")
            // 语言切换导航：一行里塞了好几个 markdown 链接
            || l.matches("](http").count() >= 2
            // 纯链接/图片行
            || (l.contains("](http") && l.starts_with('['))
        {
            continue;
        }
        let cleaned: String = l
            .trim_start_matches(['*', '_', '-', ' '])
            .replace("**", "")
            .replace('`', "");
        // 去掉行内链接，只留文字；剩不下东西就换下一行
        let mut out = String::new();
        let mut rest = cleaned.as_str();
        while let Some(p) = rest.find("](") {
            let text_end = p;
            let after = &rest[p + 2..];
            let Some(close) = after.find(')') else { break };
            // `[文字](url)` → 文字；若 ] 前没有 [ 就当普通文本
            let seg = &rest[..text_end];
            let keep = match seg.rfind('[') {
                Some(b) => format!("{}{}", &seg[..b], &seg[b + 1..]),
                None => seg.to_string(),
            };
            out.push_str(&keep);
            rest = &after[close + 1..];
        }
        out.push_str(rest);
        let out = out.trim().to_string();
        if out.chars().filter(|c| c.is_alphanumeric()).count() < 4 {
            continue;
        }
        let mut s: String = out.chars().take(120).collect();
        if out.chars().count() > 120 {
            s.push('…');
        }
        return s;
    }
    String::new()
}

/// 主流程：查 release → 挑 Windows x64 → 下载（带进度）→ 解压 → 找 exe。
///
/// 产物落在 `data/staging/gh-<id>/`，调用方负责搬进 `apps/` 并登记。
pub fn run(
    repo: &str,
    root: &Path,
    token: Option<&str>,
    mirrors: &[String],
    live: &Live,
) -> Result<Imported, String> {
    run_with(repo, root, token, mirrors, live, None)
}

/// v1.55：带"用户挑过的资产"的版本。`want = None` 时行为与 v1.54 完全一致
/// （走 [`pick_windows`] 的默认答案），老调用点不用改。
pub fn run_with(
    repo: &str,
    root: &Path,
    token: Option<&str>,
    mirrors: &[String],
    live: &Live,
    want: Option<&Want>,
) -> Result<Imported, String> {
    live.set(Phase::Api, 0, 0, format!("查询 {repo} 的最新 release"));
    let rel = fetch::latest(repo, token, 25_000)?;
    if live.cancelled() {
        live.set_phase(Phase::Cancelled);
        return Err("已取消".to_string());
    }
    let asset = match want {
        Some(w) => asset_of(&rel, w)?,
        None => pick_windows(&rel).ok_or_else(|| {
            format!(
                "{repo} 的 {} 里没有可用的 Windows x64 资产（共 {} 个文件）。\
                 可以手动下载后拖到窗口里登记。",
                rel.tag,
                rel.assets.len()
            )
        })?,
    };

    // v1.55：多选下载时同一仓库会同时跑几个任务，临时目录与载荷必须按资产名分开，
    // 否则后一个任务会把前一个的 staging 删掉。
    let key = stage_key(repo, want.map(|w| w.asset.as_str()));
    let stage_root = root.join("data").join("staging");
    let stage = stage_root.join(format!("gh-{key}"));
    // 临时文件必须带原资产的扩展名：`fetch::unpack` 靠扩展名判断
    // "zip 要解、其它当单文件复制"，一律叫 .bin 的话 zip 会被原样复制进包目录。
    let ext = asset
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_else(|| "bin".to_string());
    let bin = stage_root.join(format!("gh-{key}.{ext}"));
    let _ = std::fs::remove_dir_all(&stage);
    // v1.39：`bin` **不再无条件删除**。它的存在代表"上次下到一半"，
    // `fetch::download_progress` 会用 Range 接着写（断点续传）。
    // 但扩展名变了（上次挑到 .zip、这次挑到 .exe）那份旧载荷没用了，删掉免得攒垃圾。
    prune_payloads(&stage_root, &key, &bin);

    let total = asset.size;
    live.set(
        Phase::Download,
        0,
        total,
        format!("准备下载 {}", asset.name),
    );
    // 上限 1 GB：release 资产正常都在几十 MB 量级，超了多半是选错文件
    let max = 1u64 << 30;
    let r = fetch::download_progress(
        asset,
        &bin,
        token,
        max,
        60_000,
        mirrors,
        crate::net::Halt::new(&live.pause, &live.cancel),
        &mut |n, hint| {
            live.set(Phase::Download, n, total, hint);
        },
    );
    match r {
        // v1.42：暂停 → **不删分片**、不删续传记录，任务挂成"已暂停"等用户点继续
        Ok(fetch::Downloaded::Paused(n)) => {
            live.set(
                Phase::Paused,
                n,
                total,
                "已暂停（分片已保留，继续时从断点接着下）",
            );
            crate::log::info(format!(
                "GitHub 导入已暂停 {repo}（已下 {:.1} MB）",
                n as f64 / 1048576.0
            ));
            return Err(fetch::PAUSED.to_string());
        }
        Ok(fetch::Downloaded::Done(_)) => {}
        Err(e) => {
            let _ = std::fs::remove_file(&bin);
            live.set_phase(if live.cancelled() {
                Phase::Cancelled
            } else {
                Phase::Failed
            });
            return Err(e);
        }
    }
    if live.cancelled() {
        let _ = std::fs::remove_file(&bin);
        live.set_phase(Phase::Cancelled);
        return Err("已取消".to_string());
    }

    live.set(Phase::Unpack, total, total, format!("解压 {}", asset.name));
    // 三种载荷分开处理：单文件（.exe 可执行 / .msi 安装包）直接按原名落盘（不能当
    // 压缩包"复制"成临时名，那样后面找主程序会什么都找不到）；.7z 要外部 7z.exe；
    // zip 走内置解码。
    let lower = asset.name.to_ascii_lowercase();
    let res = if crate::unpack::is_single_file_payload(&asset.name) {
        std::fs::create_dir_all(&stage)
            .map_err(|e| format!("创建解压目录失败：{e}"))
            .and_then(|()| {
                let dest = stage.join(&asset.name);
                match std::fs::rename(&bin, &dest) {
                    Ok(()) => Ok(()),
                    // 跨盘 rename 会失败，退回复制
                    Err(_) => std::fs::copy(&bin, &dest)
                        .map(|_| ())
                        .map_err(|e| format!("落盘 {} 失败：{e}", asset.name)),
                }
            })
    } else if lower.ends_with(".7z") {
        match crate::unpack::find_7z(root) {
            Some(z) => crate::unpack::extract_7z(&z, &bin, &stage),
            None => Err(
                "解 .7z 需要 7z.exe：把 7z.exe 放到 U 盘 tools\\7z.exe（或装 7-Zip）再试"
                    .to_string(),
            ),
        }
    } else {
        fetch::unpack(&bin, &stage)
    };
    if let Err(e) = res {
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_dir_all(&stage);
        live.set_phase(Phase::Failed);
        return Err(e);
    }
    let _ = std::fs::remove_file(&bin);

    // 找不到 exe 时**保留**解压目录：用户能自己打开看一眼，比对着"没找到"发愣强
    //
    // v1.30：单文件 exe 资产（含默认的 `xxx-setup.exe` 安装版）本身就是程序，
    // 不能再过 `pick_main_exe` —— 那个函数专门排除 setup/install/unins，
    // 否则"默认拿安装版"会立刻以"没找到 exe"告败。
    let direct = stage.join(&asset.name);
    let exe = if direct.is_file() {
        direct
    } else {
        pick_main_exe(&stage).ok_or_else(|| {
            format!(
                "{} 里没有找到 exe（解压后可能只有 dll/资源）。可以打开 {} 看一下。",
                asset.name,
                stage.display()
            )
        })?
    };
    let exe_rel = exe
        .strip_prefix(&stage)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| {
            exe.file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default()
        });

    let repo_name = repo.split('/').nth(1).unwrap_or(repo);
    let mut name = display_name(repo_name, &exe_rel);
    // v1.55：多选时同名两条包分不清是安装版还是便携版，按用户挑的形态补个后缀
    if let Some(w) = want {
        name.push_str(&w.suffix);
    }
    let imported = Imported {
        repo: repo.to_string(),
        tag: rel.tag.clone(),
        version: rel.version.clone(),
        name,
        desc: digest(&rel.body),
        homepage: format!("https://github.com/{repo}"),
        asset: asset.name.clone(),
        staging: stage,
        exe_rel,
        probe: None,
    };
    live.set(Phase::Unpack, total, total, "已解压，等待登记".to_string());
    Ok(imported)
}

/// 包名：主程序名与仓库名"是同一个词"时用主程序的写法，否则用仓库名。
///
/// 例：仓库 `light-c` + 主程序 `LightC.exe` → `LightC`（好看）；
/// 仓库 `Argus` + 主程序 `Argus_0.9.1_x64.exe` → `Argus`（仓库名，主程序名太脏）。
fn display_name(repo_name: &str, exe_rel: &str) -> String {
    let stem = exe_rel.rsplit('/').next().unwrap_or(exe_rel);
    let stem = stem.rsplit_once('.').map(|(s, _)| s).unwrap_or(stem);
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    if !stem.is_empty() && norm(stem) == norm(repo_name) {
        stem.to_string()
    } else {
        repo_name.to_string()
    }
}

/// v1.52 迁移：把下载好的产物装进**清单里已存在的包目录**（而不是新建条目）。
///
/// 用途只有一个：换新电脑时清单先到位、文件还没下回来，点「下载缺失」就逐包补文件。
/// 语义与 `add_imported` 的区别：
///   · 不新建包、不改分类、不动收藏/笔记/标签；
///   · 目标目录是清单里记的那个 `pkg.dir`（相对数据根），**清空后整树搬入**——
///     半装状态（上次下到一半、目录里有残留 dll）继续叠加只会更难救；
///   · 只回填 `version` 与「程序清单里那条主 exe 的相对路径是否仍存在」由调用方判定，
///     这里只返回实际落地的 exe 相对路径，让调用方决定要不要纠正 `programs[].exe`。
pub fn install_into(root: &Path, rel_dir: &str, imp: Imported) -> Result<String, String> {
    let dest = root.join(rel_dir);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(|e| format!("清空旧目录失败：{e}"))?;
    }
    std::fs::create_dir_all(&dest).map_err(|e| format!("创建目录失败：{e}"))?;
    if let Err(e) = crate::unpack::copy_tree(&imp.staging, &dest) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(format!("搬运文件失败：{e}"));
    }
    let _ = std::fs::remove_dir_all(&imp.staging);
    Ok(imp.exe_rel)
}

/// 把 staging 产物搬进 `apps/<分类>/<id>/` 并登记进清单。
///
/// GUI（点"拉取并新建"）与 CLI（`--gh-add`）共用这一份，保证两条路的落盘结果一致。
/// 返回 `(包 id, 包名)`。
pub fn add_imported(
    root: &Path,
    catalog: &mut model::Catalog,
    imp: Imported,
    cat_id: &str,
) -> Result<(String, String), String> {
    // 分类：优先用户选的那个；被删了就退到"其他"或第一个
    let (cid, cdir) = catalog
        .categories
        .iter()
        .find(|c| c.id == cat_id)
        .or_else(|| catalog.categories.iter().find(|c| c.id == "cat_other"))
        .or_else(|| catalog.categories.first())
        .map(|c| {
            (
                c.id.clone(),
                if c.dir.is_empty() {
                    c.id.clone()
                } else {
                    c.dir.clone()
                },
            )
        })
        .ok_or_else(|| "清单里没有任何分类，先建一个分类".to_string())?;

    let base_id = model::slug(&imp.name);
    let mut id = base_id.clone();
    let mut n = 2;
    while catalog.packages.iter().any(|p| p.id == id) {
        id = format!("{base_id}-{n}");
        n += 1;
    }
    let rel_dir = format!("apps/{cdir}/{id}");
    let dest = root.join(&rel_dir);
    if dest.exists() {
        let _ = std::fs::remove_dir_all(&dest);
    }
    std::fs::create_dir_all(&dest).map_err(|e| format!("创建目录失败：{e}"))?;
    if let Err(e) = crate::unpack::copy_tree(&imp.staging, &dest) {
        let _ = std::fs::remove_dir_all(&dest);
        return Err(format!("搬运文件失败：{e}"));
    }
    let _ = std::fs::remove_dir_all(&imp.staging);

    let exe_name = imp
        .exe_rel
        .rsplit('/')
        .next()
        .unwrap_or(&imp.exe_rel)
        .to_string();
    let stem = exe_name
        .rsplit_once('.')
        .map(|(s, _)| s.to_string())
        .unwrap_or_else(|| exe_name.clone());
    let src = serde_json::json!({
        "type": "github",
        "repo": imp.repo,
        "asset_include": imp.asset,
        "download_page": format!("https://github.com/{}/releases", imp.repo),
    });
    let mut prog_extra = model::Extra::new();
    prog_extra.insert("source".to_string(), src);
    prog_extra.insert(
        "note".to_string(),
        serde_json::json!(if crate::unpack::is_single_file_payload(&imp.asset) {
            format!(
                "GitHub 一键导入：{} 的 {}，程序即下载到的那个文件本身",
                imp.repo, imp.tag
            )
        } else {
            format!(
                "GitHub 一键导入：{} 的 {}，程序为包内体积最大的 exe（自动挑选）",
                imp.repo, imp.tag
            )
        }),
    );
    let programs = vec![model::Program {
        id: model::slug(&stem),
        name: stem.clone(),
        exe: imp.exe_rel.clone(),
        default: true,
        run_as_admin: false,
        extra: prog_extra,
    }];

    let mut extra = model::Extra::new();
    extra.insert(
        "added_at".to_string(),
        serde_json::json!(model::now_local_iso()),
    );
    extra.insert(
        "updated_at".to_string(),
        serde_json::json!(model::now_local_iso()),
    );
    extra.insert("update_policy".to_string(), serde_json::json!("inherit"));
    extra.insert(
        "package_source".to_string(),
        serde_json::json!({
            "type": "github",
            "repo": imp.repo,
            "asset_include": imp.asset,
            "asset_exclude": ["*-setup.exe", "*arm64*", "*.json", "*.txt", "*.sig"],
            "homepage": imp.homepage,
            "update_strategy": "whole",
        }),
    );
    extra.insert(
        "note".to_string(),
        serde_json::json!(format!("从 {} 一键导入（{}）", imp.repo, imp.tag)),
    );

    let desc = if imp.desc.is_empty() {
        format!("从 {} 导入（{}）", imp.repo, imp.tag)
    } else {
        imp.desc.clone()
    };
    catalog.packages.push(model::Package {
        id: id.clone(),
        name: imp.name.clone(),
        category_id: cid,
        description: desc,
        version: imp.version.clone(),
        dir: rel_dir,
        favorite: false,
        tags: vec!["GitHub 导入".to_string()],
        programs,
        extra,
    });
    if let Err(e) = catalog.save(root) {
        catalog.packages.pop();
        let _ = std::fs::remove_dir_all(&dest);
        return Err(format!("写入清单失败：{e}"));
    }

    // v1.36：导入时顺手把 README 落到包目录（`_udisk-readme.md`），
    // 之后断网也能在详情里直接展开看。放在清单写入成功之后：万一写盘失败，
    // 整包目录已被删掉，不会留下孤儿说明文件。
    // 拉取失败**不算导入失败**——网络抖一下不该让整个包建不起来。
    match crate::source::fetch_readme_auto(root, &imp.repo) {
        Ok((text, from)) => {
            let _ = std::fs::write(dest.join("_udisk-readme.md"), text);
            let _ = std::fs::write(dest.join("_udisk-readme.from"), from);
            crate::log::info(format!("已随包保存 README（{}）", imp.repo));
        }
        Err(e) => crate::log::warn(format!("导入后拉 README 失败（{}）：{e}", imp.repo)),
    }
    Ok((id, imp.name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_repo_forms() {
        let cases = [
            ("https://github.com/Ray-lea/Argus", "Ray-lea/Argus"),
            ("https://github.com/Ray-lea/Argus/", "Ray-lea/Argus"),
            (
                "https://github.com/Ray-lea/Argus/releases/tag/v0.9.1",
                "Ray-lea/Argus",
            ),
            ("http://www.github.com/Ray-lea/Argus.git", "Ray-lea/Argus"),
            ("git@github.com:Ray-lea/Argus.git", "Ray-lea/Argus"),
            ("Ray-lea/Argus", "Ray-lea/Argus"),
            ("  github.com/Koimsurai/Arke  ", "Koimsurai/Arke"),
        ];
        for (input, want) in cases {
            assert_eq!(parse_repo(input).as_deref(), Ok(want), "input={input}");
        }
        assert!(parse_repo("").is_err());
        assert!(parse_repo("https://github.com/onlyowner").is_err());
    }

    #[test]
    fn display_name_prefers_clean_exe_stem() {
        // 同一个词（忽略大小写与连字符）时用主程序的写法
        assert_eq!(display_name("light-c", "LightC.exe"), "LightC");
        assert_eq!(display_name("argus", "sub/Argus.exe"), "Argus");
        // 主程序名带版本号等噪声时退回仓库名
        assert_eq!(display_name("Argus", "Argus_0.9.1_x64.exe"), "Argus");
    }

    #[test]
    fn pick_windows_prefers_exe_and_skips_foreign() {
        let rel = fetch::Release {
            tag: "v1.0.0".into(),
            version: "1.0.0".into(),
            page: String::new(),
            body: String::new(),
            assets: vec![
                asset("tool_1.0.0_arm64.zip"),
                asset("tool_1.0.0_x64.dmg"),
                asset("tool_1.0.0_linux_x64.tar.gz"),
                asset("tool_1.0.0_win32.zip"),
                asset("tool_1.0.0_x64-setup.exe"),
                asset("tool_1.0.0_x64.zip"),
            ],
        };
        let a = pick_windows(&rel).expect("应该挑到");
        assert_eq!(a.name, "tool_1.0.0_x64-setup.exe");
    }

    #[test]
    fn pick_windows_none_when_only_foreign() {
        let rel = fetch::Release {
            tag: "v1".into(),
            version: "1".into(),
            page: String::new(),
            body: String::new(),
            assets: vec![
                asset("a_arm64.zip"),
                asset("a.dmg"),
                asset("a_linux.tar.gz"),
            ],
        };
        assert!(pick_windows(&rel).is_none());
    }

    fn asset(name: &str) -> fetch::Asset {
        // 体积给个"正常安装包"的量级：`form_of` 会把几百 KB 的 setup 当在线引导器降级
        fetch::Asset {
            name: name.to_string(),
            url: format!("https://github.com/o/r/releases/download/v1/{name}"),
            size: 120_000_000,
        }
    }

    fn rel_of(assets: Vec<&str>, body: &str) -> fetch::Release {
        fetch::Release {
            tag: "v1.9.4".into(),
            version: "1.9.4".into(),
            page: String::new(),
            body: body.to_string(),
            assets: assets.into_iter().map(asset).collect(),
        }
    }

    /// v1.55：清单要列出全部 Windows 版本（按形态排序），arm/32 位/外平台一律不列
    #[test]
    fn candidates_lists_windows_forms_in_order() {
        let rel = rel_of(
            vec![
                "tool-1.9.4-windows-portable.zip",
                "tool-1.9.4.msi",
                "tool-1.9.4-setup.exe",
                "tool-1.9.4-arm64.zip",
                "tool-1.9.4-win32.zip",
                "tool-1.9.4.dmg",
                "tool-1.9.4.AppImage",
            ],
            "",
        );
        let c = candidates(&rel);
        let names: Vec<&str> = c.iter().map(|x| x.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "tool-1.9.4-setup.exe",
                "tool-1.9.4.msi",
                "tool-1.9.4-windows-portable.zip"
            ],
            "安装版在前、便携版在后；arm64/win32/dmg/AppImage 都不列"
        );
        assert_eq!(c[0].form_label(), "安装版");
        assert_eq!(c[1].form_label(), "安装版");
        assert_eq!(c[2].form_label(), "便携版");
    }

    /// v1.55：说明文本里的倾向决定默认勾哪个
    #[test]
    fn form_bias_reads_docs() {
        // 提到管理员 / 替换系统组件 → 偏安装版（负分）
        assert!(form_bias("Requires administrator privileges to install the shell extension") < 0);
        // 免安装 / 解压即用 → 偏便携（正分）
        assert!(form_bias("Portable build, no installation required, just run the exe") > 0);
        assert!(form_bias("绿色版，免安装") > 0);
        assert_eq!(form_bias("A tiny tool for Windows."), 0);
    }

    /// v1.55：默认推荐与理由
    #[test]
    fn suggest_picks_by_docs_then_falls_back() {
        let rel = rel_of(
            vec!["tool-1.9.4.msi", "tool-1.9.4-windows-portable.zip"],
            "",
        );
        let c = candidates(&rel);
        // 说明里只提便携 → 便携
        let (i, why) = suggest(&rel, &c, Some("Portable zip, no install needed."));
        assert_eq!(c[i].form_label(), "便携版");
        assert!(why.contains("便携"), "why={why}");
        // 说明里提到需要管理员 → 安装版
        let (i, why) = suggest(
            &rel,
            &c,
            Some("Run as administrator: it replaces system components."),
        );
        assert_eq!(c[i].form_label(), "安装版");
        assert!(why.contains("安装"), "why={why}");
        // 说明里什么都没写 → 回到 v1.30 的安装版优先
        let (i, _) = suggest(&rel, &c, None);
        assert_eq!(c[i].form_label(), "安装版");
        // 只有一类时不用看说明
        let only = rel_of(vec!["tool-1.9.4-windows-portable.zip"], "administrator");
        let oc = candidates(&only);
        let (i, why) = suggest(&only, &oc, Some("requires admin"));
        assert_eq!(oc[i].form_label(), "便携版");
        assert!(why.contains("只提供"), "why={why}");
    }

    /// v1.60：第三方整包里常把运行库安装器一起打进去，体积比主程序还大——
    /// 挑主程序时必须把这类"装依赖的 exe"排除掉
    #[test]
    fn pick_main_exe_skips_redistributables() {
        let dir = std::env::temp_dir().join(format!("udt-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let inner = dir.join("LANDrop");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(inner.join("LANDrop.exe"), vec![0u8; 1024]).unwrap();
        std::fs::write(inner.join("VC_redist.x64.exe"), vec![0u8; 8192]).unwrap();
        std::fs::write(inner.join("unins000.exe"), vec![0u8; 4096]).unwrap();
        let got = pick_main_exe(&dir).unwrap();
        assert_eq!(
            got.file_name().unwrap().to_string_lossy().to_lowercase(),
            "landrop.exe"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v1.55：同一仓库不同资产的 staging 键必须分开，否则互相删目录
    #[test]
    fn stage_key_separates_assets() {
        let a = stage_key(
            "o/komi-store",
            Some("Komi-Store-1.9.4-windows-portable.zip"),
        );
        let b = stage_key("o/komi-store", Some("Komi-Store-1.9.4.msi"));
        let d = stage_key("o/komi-store", None);
        assert_ne!(a, b);
        assert_ne!(a, d);
        assert!(a.starts_with("komi-store-"), "a={a}");
        assert_eq!(d, "komi-store");
    }
}
