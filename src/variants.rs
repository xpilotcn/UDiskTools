//! 多版本 / 多平台下载（v1.30，FR-08.17）。
//!
//! 上游一个 release 常常同时挂 Windows 安装版、便携版、macOS 的 `.dmg`、
//! Linux 的 `.AppImage`、Android 的 `.apk`。默认只取"Windows 安装版"，
//! 其余的在详情页列出来按需下载——不预先全拉，省流量也省 U 盘。
//!
//! 本模块只做**纯判断**（资产名 → 平台 / 形态 / 落点目录名），
//! 网络与落盘分别由 `fetch` 与 `app` 负责，方便单测。

use std::path::{Path, PathBuf};

use crate::fetch::{Asset, Release};

/// 资产适用的平台。`Win` 是"默认平台"，落盘不额外加目录后缀。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Platform {
    Win,
    Android,
    Macos,
    Linux,
}

impl Platform {
    pub fn key(self) -> &'static str {
        match self {
            Platform::Win => "win",
            Platform::Android => "android",
            Platform::Macos => "macos",
            Platform::Linux => "linux",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Platform::Win => "Windows",
            Platform::Android => "Android",
            Platform::Macos => "macOS",
            Platform::Linux => "Linux",
        }
    }

    /// 目录后缀：Windows 就是包目录本身，其它平台另建一个 `<包目录>_<平台>`。
    pub fn suffix(self) -> &'static str {
        match self {
            Platform::Win => "",
            Platform::Android => "_android",
            Platform::Macos => "_macos",
            Platform::Linux => "_linux",
        }
    }
}

/// 资产的 CPU 架构。v1.31：Windows 下 arm64 / 32 位包也要分目录，
/// 否则 `win-arm64-Setup.exe` 会混进包根，和主程序、`current/` 并排。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Arch {
    /// 名字里明确写了 x64 / amd64 / win64
    X64,
    /// arm64 / aarch64
    Arm64,
    /// 32 位：win32 / i386 / ia32 / armv7 等
    X86,
    /// 资产名没写架构——按 x64 对待（绝大多数 Windows 包都是）
    Any,
}

impl Arch {
    /// 界面上的短标签。x64 是默认档，不显示（少一处噪音）；arm64 / 32 位必须标出来。
    pub fn label(self) -> &'static str {
        match self {
            Arch::X64 | Arch::Any => "",
            Arch::Arm64 => "arm64",
            Arch::X86 => "32 位",
        }
    }
}

/// 从资产名认架构。判定顺序有讲究：`x86_64` 含子串 `x86`，
/// 所以必须先认 64 位特征再认 32 位特征。
pub fn arch_of(name: &str) -> Arch {
    let n = name.to_ascii_lowercase();
    if n.contains("aarch64") || n.contains("arm64") || n.contains("apple-silicon") {
        return Arch::Arm64;
    }
    if n.contains("x86_64")
        || n.contains("amd64")
        || n.contains("x64")
        || n.contains("win64")
        || n.contains("64bit")
        || n.contains("x86-64")
    {
        return Arch::X64;
    }
    if n.contains("win32")
        || n.contains("i386")
        || n.contains("ia32")
        || n.contains("x86-32")
        || n.contains("32bit")
        || n.contains("armv7")
        || n.contains("armhf")
        || n.contains("x86")
    {
        return Arch::X86;
    }
    Arch::Any
}

/// 资产的发布形态。决定落盘后要不要解压。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Form {
    /// 安装程序（`*-setup.exe`、`.msi`）
    Installer,
    /// 便携版（名字带 portable，通常是 zip）
    Portable,
    /// 单文件可执行（直接能跑）
    Single,
    /// 系统安装包：macOS 的 `.dmg/.pkg`、Android 的 `.apk/.aab`、Linux 的 `.deb/.rpm`
    /// （v1.31：这些不是"压缩包"，以前一律显示成"压缩包"语义不准）
    Bundle,
    /// 压缩包，非 portable 命名
    Archive,
}

impl Form {
    pub fn label(self) -> &'static str {
        match self {
            Form::Installer => "安装版",
            Form::Portable => "便携版",
            Form::Single => "单文件",
            Form::Bundle => "安装包",
            Form::Archive => "压缩包",
        }
    }

    /// 是否原样保存（不解压）。便携包按需求"直接下载即可"。
    pub fn keep_archive(self) -> bool {
        matches!(self, Form::Portable | Form::Archive | Form::Bundle)
    }
}

/// 一条可下载的版本文档
#[derive(Debug, Clone)]
pub struct Variant {
    pub asset: Asset,
    pub platform: Platform,
    pub arch: Arch,
    pub form: Form,
}

impl Variant {
    /// 一句话说明：`Windows · 安装版 · 12.3 MB`，架构非默认时插入：`Windows arm64 · 安装版 · …`
    pub fn brief(&self) -> String {
        let arch = self.arch.label();
        if arch.is_empty() {
            format!(
                "{} · {} · {}",
                self.platform.label(),
                self.form.label(),
                human_size(self.asset.size)
            )
        } else {
            format!(
                "{} {} · {} · {}",
                self.platform.label(),
                arch,
                self.form.label(),
                human_size(self.asset.size)
            )
        }
    }
}

pub fn human_size(b: u64) -> String {
    if b == 0 {
        return "未知大小".to_string();
    }
    let f = b as f64;
    if f >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2} GB", f / (1024.0 * 1024.0 * 1024.0))
    } else if f >= 1024.0 * 1024.0 {
        format!("{:.1} MB", f / (1024.0 * 1024.0))
    } else if f >= 1024.0 {
        format!("{:.0} KB", f / 1024.0)
    } else {
        format!("{b} B")
    }
}

/// 校验文件 / 说明文件：不是可安装的东西，列表里直接剔除。
const JUNK: &[&str] = &[
    ".sig",
    ".asc",
    ".sha256",
    ".sha512",
    ".md5",
    "checksums",
    ".blockmap",
    ".txt",
    ".json",
    ".yml",
    ".yaml",
    ".md",
    ".log",
];

const NO_ARCH: &[&str] = &[
    "arm64", "aarch64", "armv7", "armhf", "win32", "i386", "ia32", "32bit", "x86-32",
];

/// 从资产名认平台。认不出就当 Windows——绝大多数项目默认发 Windows 包。
pub fn platform_of(name: &str) -> Platform {
    let n = name.to_ascii_lowercase();
    if n.contains("android") || n.ends_with(".apk") || n.ends_with(".aab") {
        return Platform::Android;
    }
    if n.contains("macos")
        || n.contains("darwin")
        || n.contains("osx")
        || n.ends_with(".dmg")
        || n.ends_with(".pkg")
        || n.contains("apple-silicon")
    {
        return Platform::Macos;
    }
    if n.contains("linux")
        || n.ends_with(".deb")
        || n.ends_with(".rpm")
        || n.ends_with(".appimage")
        || n.ends_with(".tar.gz")
        || n.ends_with(".tar.xz")
    {
        return Platform::Linux;
    }
    Platform::Win
}

/// 从资产名认形态
pub fn form_of(name: &str, size: u64) -> Form {
    let n = name.to_ascii_lowercase();
    let installer = n.contains("setup")
        || n.contains("installer")
        || n.contains("-install.")
        || n.contains("_install.")
        || n.ends_with(".msi");
    if installer {
        // 几百 KB 的 "setup.exe" 基本是在线引导器：它自己不干活，
        // 联网再拖一个真正的包，放 U 盘上等于多一层依赖
        if size > 0 && size < 300_000 {
            return Form::Archive;
        }
        return Form::Installer;
    }
    if n.contains("portable") || n.contains("green") || n.contains("noinstall") {
        return Form::Portable;
    }
    // 各平台的系统安装包：原样保存、双击交给系统装，不走"解压"这条线
    if n.ends_with(".dmg")
        || n.ends_with(".pkg")
        || n.ends_with(".apk")
        || n.ends_with(".aab")
        || n.ends_with(".deb")
        || n.ends_with(".rpm")
    {
        return Form::Bundle;
    }
    if n.ends_with(".exe") || n.ends_with(".msi") || (n.ends_with(".appimage")) {
        return Form::Single;
    }
    Form::Archive
}

/// 是否是值得列出的资产（剔除校验文件、arm/32 位、非 Windows 的 arm 包）
pub fn usable(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    if JUNK.iter().any(|k| n.contains(k)) {
        return false;
    }
    let ok_ext = [
        ".exe",
        ".msi",
        ".zip",
        ".7z",
        ".dmg",
        ".pkg",
        ".apk",
        ".aab",
        ".deb",
        ".rpm",
        ".appimage",
        ".tar.gz",
        ".tar.xz",
    ]
    .iter()
    .any(|e| n.ends_with(e));
    if !ok_ext {
        return false;
    }
    // 32 位 / ARM 的 Windows 包也列出（用户可能要给别的机器用），只是排序靠后（见 `rank`）。
    true
}

/// 排序权重：平台（Windows 先）→ 位宽（x64 先）→ 形态（安装版先）→ 体积
///
/// 位宽排在形态前面是有意的：`win-arm64-Setup.exe` 虽然是安装版，但对
/// 绝大多数人的 x64 机器没用，不该压过 `win-Portable.zip`。
fn rank(v: &Variant) -> (u8, u8, u8, std::cmp::Reverse<u64>) {
    let plat = match v.platform {
        Platform::Win => 0u8,
        Platform::Macos => 1,
        Platform::Linux => 2,
        Platform::Android => 3,
    };
    let form = match v.form {
        Form::Installer => 0u8,
        Form::Portable => 1,
        Form::Single => 2,
        Form::Bundle => 3,
        Form::Archive => 4,
    };
    let n = v.asset.name.to_ascii_lowercase();
    let wide = if n.contains("x64")
        || n.contains("x86_64")
        || n.contains("amd64")
        || n.contains("win64")
        || n.contains("64bit")
    {
        0u8
    } else if NO_ARCH.iter().any(|k| n.contains(k)) {
        2
    } else {
        1
    };
    (plat, wide, form, std::cmp::Reverse(v.asset.size))
}

/// 把一个 release 的全部资产整理成可下载列表（已排序、已过滤）
pub fn list(rel: &Release) -> Vec<Variant> {
    let mut out: Vec<Variant> = rel
        .assets
        .iter()
        .filter(|a| usable(&a.name))
        .map(|a| Variant {
            platform: platform_of(&a.name),
            arch: arch_of(&a.name),
            form: form_of(&a.name, a.size),
            asset: a.clone(),
        })
        .collect();
    out.sort_by_key(rank);
    out
}

/// 目录后缀：把平台与架构合成一个落点后缀（v1.31）。
///
/// - Windows x64 / 未标架构 → `""`（就是包目录本身，主战场）
/// - Windows arm64 → `_win-arm64`、Windows 32 位 → `_win32`
/// - 其它平台 → `_android` / `_macos` / `_linux`
pub fn suffix_for(platform: Platform, arch: Arch) -> &'static str {
    match platform {
        Platform::Win => match arch {
            Arch::Arm64 => "_win-arm64",
            Arch::X86 => "_win32",
            Arch::X64 | Arch::Any => "",
        },
        _ => platform.suffix(),
    }
}

/// 该版本落到哪个目录。后缀为空直接用包目录，否则建 `<包目录><后缀>` 兄弟目录。
pub fn dir_for(pkg_dir: &Path, platform: Platform, arch: Arch) -> PathBuf {
    let suffix = suffix_for(platform, arch);
    if suffix.is_empty() {
        return pkg_dir.to_path_buf();
    }
    let name = pkg_dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "pkg".to_string());
    match pkg_dir.parent() {
        Some(parent) => parent.join(format!("{name}{suffix}")),
        None => PathBuf::from(format!("{name}{suffix}")),
    }
}

/// 一个包可能存在的全部兄弟目录后缀（删包 / 算占用时要一起处理）。
pub fn all_suffixes() -> &'static [&'static str] {
    &["_win-arm64", "_win32", "_android", "_macos", "_linux"]
}

/// 包目录旁边**已存在**的变体目录（`<包>_win-arm64` / `_macos` …）。
///
/// 删包要一并移走、算占用要一并加上，GUI 与 CLI 共用这一份口径。
pub fn sibling_dirs(base: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let (Some(parent), Some(name)) = (base.parent(), base.file_name()) else {
        return out;
    };
    let name = name.to_string_lossy().to_string();
    for suf in all_suffixes() {
        let p = parent.join(format!("{name}{suf}"));
        if p.is_dir() {
            out.push(p);
        }
    }
    out
}

/// v1.56：把包目录连同它的变体兄弟目录整体搬到 `to`，返回 `(原位置, 新位置)` 清单。
///
/// 清单是给上层回滚用的：清单落盘失败时按逆序搬回来即可。
/// 目标已存在直接拒绝——同名包该由上层报错，静默合并会变成两个包抢一个目录。
pub fn move_dir_with_siblings(from: &Path, to: &Path) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if to.exists() {
        return Err(format!("目标目录已经有了：{}", to.display()));
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("创建目标分类目录失败：{e}"))?;
    }
    if !from.exists() {
        return Ok(Vec::new());
    }
    std::fs::rename(from, to).map_err(|e| format!("移动包目录失败（被占用？）：{e}"))?;
    let mut moved = vec![(from.to_path_buf(), to.to_path_buf())];
    for sib in sibling_dirs(from) {
        let Some(name) = sib.file_name().map(|s| s.to_string_lossy().to_string()) else {
            continue;
        };
        let Some(parent) = to.parent() else { continue };
        let dst = parent.join(&name);
        if dst.exists() {
            continue;
        }
        match std::fs::rename(&sib, &dst) {
            Ok(()) => moved.push((sib, dst)),
            Err(e) => crate::log::warn(format!(
                "变体目录随包移动失败 {}：{e}（原样保留）",
                sib.display()
            )),
        }
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// v1.56：搬包目录（换分类时用）要连变体兄弟目录一起搬，并给出可回滚的清单。
    #[test]
    fn move_with_siblings_carries_variants() {
        let d = std::env::temp_dir().join(format!("udt-mvsib-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let from = d.join("apps").join("02-optimize").join("demo");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::write(from.join("tool.txt"), b"x").unwrap();
        let sib = d.join("apps").join("02-optimize").join("demo_macos");
        std::fs::create_dir_all(&sib).unwrap();
        std::fs::write(sib.join("tool"), b"y").unwrap();

        let to = d.join("apps").join("05-network").join("demo");
        let moved = move_dir_with_siblings(&from, &to).expect("搬家应当成功");
        assert_eq!(moved.len(), 2, "包目录 + 一个变体目录");
        assert!(to.join("tool.txt").exists());
        assert!(
            d.join("apps/05-network/demo_macos/tool").exists(),
            "变体要跟着走"
        );
        assert!(!from.exists() && !sib.exists(), "原地不该留残骸");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// 目标已存在时不能覆盖（同名包应当由上层拒绝，而不是静默合并）
    #[test]
    fn move_with_siblings_refuses_existing_target() {
        let d = std::env::temp_dir().join(format!("udt-mvexist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let from = d.join("a").join("demo");
        let to = d.join("b").join("demo");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&to).unwrap();
        let err = move_dir_with_siblings(&from, &to).unwrap_err();
        assert!(err.contains("已经有了"), "{err}");
        assert!(from.exists(), "失败时源目录必须原地不动");
        let _ = std::fs::remove_dir_all(&d);
    }

    fn asset(name: &str, size: u64) -> Asset {
        Asset {
            name: name.to_string(),
            url: format!("https://github.com/o/r/releases/download/v1/{name}"),
            size,
        }
    }

    fn rel(names: &[(&str, u64)]) -> Release {
        Release {
            tag: "v1.0.0".to_string(),
            version: "1.0.0".to_string(),
            page: String::new(),
            body: String::new(),
            assets: names.iter().map(|(n, s)| asset(n, *s)).collect(),
        }
    }

    #[test]
    fn platform_detection() {
        assert_eq!(platform_of("App-win-x64.zip"), Platform::Win);
        assert_eq!(platform_of("App_1.2.3_x64-setup.exe"), Platform::Win);
        assert_eq!(platform_of("app-arm64-v8a-release.apk"), Platform::Android);
        assert_eq!(platform_of("App_android.zip"), Platform::Android);
        assert_eq!(platform_of("App-macos-arm64.dmg"), Platform::Macos);
        assert_eq!(platform_of("App_osx_amd64.tar.gz"), Platform::Macos);
        assert_eq!(platform_of("App-linux-amd64.AppImage"), Platform::Linux);
        assert_eq!(platform_of("app_1.0_amd64.deb"), Platform::Linux);
        // 认不出的当 Windows
        assert_eq!(platform_of("LightC_portable.zip"), Platform::Win);
    }

    #[test]
    fn form_detection() {
        assert_eq!(
            form_of("App_1.0.0_x64-setup.exe", 5_000_000),
            Form::Installer
        );
        assert_eq!(
            form_of("App_1.0.0_installer.msi", 8_000_000),
            Form::Installer
        );
        assert_eq!(form_of("App_portable_1.0.zip", 9_000_000), Form::Portable);
        assert_eq!(form_of("App_Green_1.0.7z", 9_000_000), Form::Portable);
        assert_eq!(form_of("arke.exe", 6_000_000), Form::Single);
        assert_eq!(form_of("App_1.0.zip", 9_000_000), Form::Archive);
        // 在线引导器（很小）不算安装版
        assert_eq!(form_of("App_1.0_setup.exe", 120_000), Form::Archive);
        // 各平台系统安装包：不算"压缩包"
        assert_eq!(form_of("App-1.0.dmg", 9_000_000), Form::Bundle);
        assert_eq!(form_of("app-release.apk", 9_000_000), Form::Bundle);
        assert_eq!(form_of("app_1.0_amd64.deb", 9_000_000), Form::Bundle);
        assert!(Form::Bundle.keep_archive());
        assert_eq!(Form::Bundle.label(), "安装包");
    }

    #[test]
    fn arch_detection() {
        assert_eq!(arch_of("App-1.0-x64-setup.exe"), Arch::X64);
        assert_eq!(arch_of("App_1.0_x86_64.msi"), Arch::X64);
        assert_eq!(arch_of("App-win-arm64-Setup.exe"), Arch::Arm64);
        assert_eq!(arch_of("App_windows_i386.zip"), Arch::X86);
        assert_eq!(arch_of("App-win32.zip"), Arch::X86);
        // `x86_64` 不能落到 32 位档
        assert_ne!(arch_of("App-x86_64.zip"), Arch::X86);
        // 没写架构
        assert_eq!(arch_of("App-1.0-portable.zip"), Arch::Any);
    }

    #[test]
    fn win_arm64_gets_own_dir() {
        let base = Path::new("apps/02-optimize/rustyfiles");
        // x64 / 未标架构：包目录本身
        assert_eq!(dir_for(base, Platform::Win, Arch::X64), base);
        assert_eq!(dir_for(base, Platform::Win, Arch::Any), base);
        // arm64 / 32 位：另建目录，不污染包根
        assert_eq!(
            dir_for(base, Platform::Win, Arch::Arm64),
            PathBuf::from("apps/02-optimize/rustyfiles_win-arm64")
        );
        assert_eq!(
            dir_for(base, Platform::Win, Arch::X86),
            PathBuf::from("apps/02-optimize/rustyfiles_win32")
        );
        // 资产名 → 架构 → 落点，链路一致
        assert_eq!(
            dir_for(base, Platform::Win, arch_of("App-win-arm64-Portable.zip")),
            PathBuf::from("apps/02-optimize/rustyfiles_win-arm64")
        );
    }

    #[test]
    fn junk_filtered() {
        assert!(!usable("App.exe.sha256"));
        assert!(!usable("checksums.txt"));
        assert!(!usable("App.zip.blockmap"));
        assert!(!usable("latest.yml"));
        assert!(usable("App-x64.zip"));
        assert!(usable("app-release.apk"));
        assert!(usable("App.dmg"));
    }

    #[test]
    fn list_prefers_installer_on_windows_then_others() {
        let r = rel(&[
            ("App-1.0-portable-x64.zip", 20_000_000),
            ("App-1.0-setup-x64.exe", 12_000_000),
            ("App-1.0-macos.dmg", 25_000_000),
            ("app-release.apk", 30_000_000),
            ("App-1.0-linux.AppImage", 22_000_000),
            ("latest.yml", 1_000),
            ("App-1.0-setup-x64.exe.sha256", 64),
        ]);
        let v = list(&r);
        // 6 个资产里 2 个是校验/元数据，剩 5 个
        assert_eq!(
            v.len(),
            5,
            "实际：{:?}",
            v.iter().map(|x| &x.asset.name).collect::<Vec<_>>()
        );
        // 第一项：Windows 安装版
        assert_eq!(v[0].asset.name, "App-1.0-setup-x64.exe");
        assert_eq!(v[0].platform, Platform::Win);
        assert_eq!(v[0].form, Form::Installer);
        // 第二项：Windows 便携版
        assert_eq!(v[1].asset.name, "App-1.0-portable-x64.zip");
        // Windows 都排在别的平台前面
        let win_n = v.iter().filter(|x| x.platform == Platform::Win).count();
        assert!(v[..win_n].iter().all(|x| x.platform == Platform::Win));
    }

    #[test]
    fn dir_suffix_per_platform() {
        let base = Path::new("apps/02-optimize/rustyfiles");
        assert_eq!(dir_for(base, Platform::Win, Arch::Any), base);
        assert_eq!(
            dir_for(base, Platform::Android, Arch::Arm64),
            PathBuf::from("apps/02-optimize/rustyfiles_android")
        );
        assert_eq!(
            dir_for(base, Platform::Macos, Arch::Any),
            PathBuf::from("apps/02-optimize/rustyfiles_macos")
        );
        assert_eq!(
            dir_for(base, Platform::Linux, Arch::X64),
            PathBuf::from("apps/02-optimize/rustyfiles_linux")
        );
    }

    #[test]
    fn portable_keeps_archive() {
        assert!(Form::Portable.keep_archive());
        assert!(Form::Archive.keep_archive());
        assert!(!Form::Installer.keep_archive());
        assert!(!Form::Single.keep_archive());
    }

    #[test]
    fn brief_text() {
        let v = Variant {
            asset: asset("App-setup.exe", 12 * 1024 * 1024),
            platform: Platform::Win,
            arch: Arch::X64,
            form: Form::Installer,
        };
        assert_eq!(v.brief(), "Windows · 安装版 · 12.0 MB");
        // 非默认架构要标出来，否则用户分不清 73.4 MB 那个是给什么机器的
        let a = Variant {
            asset: asset("App-win-arm64-Setup.exe", 12 * 1024 * 1024),
            platform: Platform::Win,
            arch: Arch::Arm64,
            form: Form::Installer,
        };
        assert_eq!(a.brief(), "Windows arm64 · 安装版 · 12.0 MB");
    }
}
