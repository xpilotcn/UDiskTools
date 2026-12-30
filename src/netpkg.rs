//! v1.60 网络孤版：**第三方网站上的一个固定软件包地址**（非 GitHub、非订阅源）。
//!
//! 与"离线引用模式"的区别：那个只登记一个本地目录/文件，不联网；
//! 这里是真的把包拉下来，并且记住**它有多大**（`direct_probe.len`）。
//!
//! 判更新的口径按需求方原话："不用下载，只比对软件 size 的大小，有变化就证明网站更新了"。
//! 所以基线指纹就是 `len:<字节数>`（见 [`crate::direct::Probe::fingerprint`]）：
//! 每次检查只发 HEAD（对方不支持 HEAD 时退化成 `Range: bytes=0-0`，只取 1 字节），
//! 长度一变才算新版，长度没变就当旧软件、不打扰用户、也不下载。
//!
//! 这里只管"拉一次 → 解压 → 挑主程序 → 登记成 direct 来源的包"；
//! 之后的更新走 `direct::augment` + `install::update_package`，与其它直链包完全同一条路。

use crate::direct::{self, Probe};
use crate::ghimport::{Imported, Live, Phase};
use crate::model::{self, Catalog, Package};
use crate::net;
use serde_json::json;
use std::path::{Path, PathBuf};

/// 认一下用户粘的是不是一个"文件地址"（而不是 GitHub 仓库页）。
///
/// 判定：http(s) 开头，且路径最后一段带扩展名（`.zip` / `.exe` / `.7z` / `.msi` …）。
/// `github.com/owner/repo` 这种没有扩展名的仓库页仍然交给 GitHub 一键导入。
pub fn looks_like_file(input: &str) -> bool {
    let u = input.trim();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return false;
    }
    let path = u
        .split(['?', '#'])
        .next()
        .unwrap_or(u)
        .trim_end_matches('/');
    let last = path.rsplit('/').next().unwrap_or("");
    // "1.2" 这种纯版本号结尾不算文件（`/releases/tag/v1.2.3` 就被挡在这里）
    match last.rsplit_once('.') {
        Some((stem, ext)) => {
            !stem.is_empty()
                && (2..=5).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        }
        None => false,
    }
}

/// 文件地址里的文件名（去掉 query / fragment）
pub fn file_name(url: &str) -> String {
    let path = url
        .split(['?', '#'])
        .next()
        .unwrap_or(url)
        .trim_end_matches('/');
    let last = path.rsplit('/').next().unwrap_or("");
    if last.is_empty() {
        "download.bin".to_string()
    } else {
        last.to_string()
    }
}

/// 主机名，用于状态栏与日志里指认"是哪个网站"
pub fn host_of(url: &str) -> String {
    url.split("://")
        .nth(1)
        .unwrap_or(url)
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// 从文件名推包名：`LANDrop-latest-win.zip` → `LANDrop`。
///
/// 尾部这些词是"渠道/平台/形态"噪音，不是软件名的一部分：
/// latest / newest / win / win64 / windows / x64 / x86 / amd64 / arm64 /
/// portable / setup / installer / release / stable / bin / 64bit / 32bit。
pub fn guess_name(url: &str) -> String {
    let f = file_name(url);
    let stem = f.rsplit_once('.').map(|(s, _)| s).unwrap_or(&f);
    // 先按 - 与 _ 切开（保留原分隔符不必要，统一用 -）
    let mut parts: Vec<&str> = stem
        .split(['-', '_', ' '])
        .filter(|s| !s.is_empty())
        .collect();
    let noise = [
        "latest",
        "newest",
        "win",
        "win32",
        "win64",
        "windows",
        "x64",
        "x86",
        "amd64",
        "arm64",
        "portable",
        "setup",
        "installer",
        "install",
        "release",
        "stable",
        "bin",
        "64bit",
        "32bit",
        "zip",
        "full",
    ];
    while parts.len() > 1 {
        let tail = parts.last().unwrap().to_ascii_lowercase();
        if noise.contains(&tail.as_str()) {
            parts.pop();
        } else {
            break;
        }
    }
    // 只剩一段且这段本身也是噪音（`latest-win.zip` → `latest`）：整个名字都是渠道信息，
    // 与其拿 "latest" 当包名，不如退回文件名本身
    if parts.len() == 1 && noise.contains(&parts[0].to_ascii_lowercase().as_str()) {
        parts.clear();
    }
    let joined = parts.join("-");
    if joined.is_empty() {
        // 全被剥光（例如文件名就叫 `latest-win.zip`）：退回第一段
        return stem.to_string();
    }
    joined
}

/// 从地址里找版本号（`.../v2.1.3/...` 或 `App-2.1.3-win.zip`），找不到就空。
///
/// 空版本是合法的：这种情况下更新判断完全由大小指纹负责。
pub fn guess_version(url: &str) -> String {
    let f = file_name(url);
    for token in f
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
        .flat_map(|t| t.split(['-', '_']))
    {
        let t = token.trim_start_matches('v');
        if !t.contains('.') {
            continue;
        }
        let seg: Vec<&str> = t.split('.').collect();
        if seg.len() >= 2
            && seg
                .iter()
                .all(|s| !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()))
            && seg[0].len() <= 3
        {
            return t.to_string();
        }
    }
    String::new()
}

/// 只读大小：先 HEAD；对方不认 HEAD（405/501）或不给长度时，用 `Range: bytes=0-0` 取 1 字节。
///
/// 这是"检查更新不下载"的技术底：整包几 MB 到几十 MB，检查阶段一个字节都不该白拉。
/// v1.61 起底层探测会顺带取首尾各 64 KB 采样（约 128 KB），用来做"大小没变但内容变了"
/// 的判定；新建包时反正要下整包，这点流量可忽略。
pub fn probe_len(url: &str, timeout_ms: u32) -> Result<Probe, String> {
    // HEAD / Range 兜底 / 首尾采样都在 `direct::probe` 里（两处共用同一套探测）
    let p = direct::probe(url, timeout_ms)?;
    if p.len == 0 {
        return Err(format!(
            "{} 没给出文件大小（既没有 Content-Length 也没有 Content-Range），没法判断更新",
            host_of(url)
        ));
    }
    Ok(p)
}

/// 短哈希（FNV-1a 折叠到 32 位）：只要在 staging 里当去重键用，不需要密码学强度
fn short_hash(s: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{:08x}", (h ^ (h >> 32)) as u32)
}

/// 下载暂存目录：`data/staging/net-<key>/`，载荷是 `data/staging/net-<key>.<ext>`。
///
/// key 用文件名 + 地址哈希，保证同一网站的不同包互不覆盖，同一包重跑能续传。
fn stage_key(url: &str) -> String {
    let h = short_hash(url);
    let stem = guess_name(url);
    let slug: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        format!("net-{h}")
    } else {
        format!("net-{slug}-{h}")
    }
}

/// 丢掉某个直链地址留下的半截载荷（暂停后用户点"不要了"）
pub fn drop_partial(root: &Path, url: &str) {
    let stage_root = root.join("data").join("staging");
    let key = stage_key(url);
    let _ = std::fs::remove_dir_all(stage_root.join(&key));
    let Ok(rd) = std::fs::read_dir(&stage_root) else {
        return;
    };
    let prefix = format!("{key}.");
    for e in rd.flatten() {
        let p = e.path();
        let name = p
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if name.starts_with(&prefix) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// 主流程：探大小 → 下载（带进度、可暂停续传）→ 解压 → 挑主程序。
pub fn fetch(url: &str, root: &Path, _mirrors: &[String], live: &Live) -> Result<Imported, String> {
    live.set(
        Phase::Api,
        0,
        0,
        format!("探测 {} 的文件大小", host_of(url)),
    );
    let probe = probe_len(url, 25_000)?;
    if live.cancelled() {
        live.set_phase(Phase::Cancelled);
        return Err("已取消".to_string());
    }

    let stage_root = root.join("data").join("staging");
    let key = stage_key(url);
    let stage = stage_dir(root, url);
    let fname = file_name(url);
    let ext = fname
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_else(|| "bin".to_string());
    let bin = stage_root.join(format!("{key}.{ext}"));
    let _ = std::fs::remove_dir_all(&stage);

    let asset = crate::fetch::Asset {
        name: fname.clone(),
        url: url.to_string(),
        size: probe.len,
    };
    live.set(Phase::Download, 0, probe.len, format!("准备下载 {fname}"));
    // 上限 2 GB：第三方站点的安装包偶尔比 GitHub 资产大，但仍要有防呆
    let max = 2u64 << 30;
    let r = crate::fetch::download_progress(
        &asset,
        &bin,
        None,
        max,
        60_000,
        &[],
        net::Halt::new(&live.pause, &live.cancel),
        &mut |n, hint| {
            live.set(Phase::Download, n, probe.len, hint);
        },
    );
    match r {
        Ok(crate::fetch::Downloaded::Paused(n)) => {
            live.set(
                Phase::Paused,
                n,
                probe.len,
                "已暂停（分片已保留，继续时从断点接着下）",
            );
            return Err(crate::fetch::PAUSED.to_string());
        }
        Ok(crate::fetch::Downloaded::Done(_)) => {}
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

    live.set(Phase::Unpack, probe.len, probe.len, format!("解压 {fname}"));
    let lower = fname.to_ascii_lowercase();
    let res = if crate::unpack::is_single_file_payload(&fname) {
        std::fs::create_dir_all(&stage)
            .map_err(|e| format!("创建解压目录失败：{e}"))
            .and_then(|()| {
                let dest = stage.join(&fname);
                match std::fs::rename(&bin, &dest) {
                    Ok(()) => Ok(()),
                    Err(_) => std::fs::copy(&bin, &dest)
                        .map(|_| ())
                        .map_err(|e| format!("落盘 {fname} 失败：{e}")),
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
    } else if lower.ends_with(".zip") {
        crate::fetch::unpack(&bin, &stage)
    } else {
        // .appx / .tar.gz 之类：这套流程挑不出"双击就能跑的主程序"，
        // 与其猜错，不如直接说清楚该怎么做
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_dir_all(&stage);
        live.set_phase(Phase::Failed);
        return Err(format!(
            "暂不支持 {ext} 这类包（只认 .zip / .7z / 单文件 .exe / .msi）。\
             可以手动下载后解压，再用「从本地目录新建」登记。"
        ));
    };
    if let Err(e) = res {
        let _ = std::fs::remove_file(&bin);
        let _ = std::fs::remove_dir_all(&stage);
        live.set_phase(Phase::Failed);
        return Err(e);
    }
    let _ = std::fs::remove_file(&bin);

    let direct_file = stage.join(&fname);
    let exe = if direct_file.is_file() {
        direct_file
    } else {
        crate::ghimport::pick_main_exe(&stage).ok_or_else(|| {
            format!(
                "{fname} 里没有找到 exe（解压后可能只有 dll/资源）。可以打开 {} 看一下。",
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

    let name = guess_name(url);
    let version = guess_version(url);
    live.set(
        Phase::Unpack,
        probe.len,
        probe.len,
        "已解压，等待登记".to_string(),
    );
    Ok(Imported {
        repo: format!("{}/{}", host_of(url), fname),
        tag: "latest".to_string(),
        version,
        name,
        desc: format!("来自 {} 的固定下载地址", host_of(url)),
        homepage: url.to_string(),
        asset: fname,
        staging: stage,
        exe_rel,
        probe: Some(probe),
    })
}

/// 把 staging 产物搬进 `apps/<分类>/<id>/`，登记成 `direct` 来源的包。
///
/// 登记时就把本次探测到的**大小**写进 `extra.direct_probe` 当基线：
/// 之后每次检查更新拿新大小跟它比，一样就不提示、不一样才拉。
pub fn add_imported(
    root: &Path,
    catalog: &mut Catalog,
    imp: Imported,
    cat_id: &str,
    url: &str,
) -> Result<(String, String), String> {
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
    let host = host_of(url);
    let mut prog_extra = model::Extra::new();
    prog_extra.insert(
        "source".to_string(),
        json!({ "type": "direct", "url": url }),
    );
    prog_extra.insert(
        "note".to_string(),
        json!(format!(
            "网络孤版：{} 的 {}，程序为包内体积最大的 exe（自动挑选）",
            host, imp.asset
        )),
    );
    let programs = vec![model::Program {
        id: model::slug(&stem),
        name: stem.clone(),
        exe: imp.exe_rel.clone(),
        default: true,
        // v1.93：第三方直链（网络孤版）多为卸载/系统工具，exe 清单常要求管理员
        // （如 Geek Uninstaller 的 requireAdministrator）。默认勾选提权，仍可在编辑器取消；
        // 启动时若遇 os error 740 还会自动走 UAC 兜底并回写，见 app::launch_program。
        run_as_admin: true,
        extra: prog_extra,
    }];

    let mut extra = model::Extra::new();
    extra.insert("added_at".to_string(), json!(model::now_local_iso()));
    extra.insert("updated_at".to_string(), json!(model::now_local_iso()));
    extra.insert("update_policy".to_string(), json!("inherit"));
    extra.insert(
        "package_source".to_string(),
        json!({
            "type": "direct",
            "url": url,
            "version": imp.version,
            "homepage": url,
            "update_strategy": "whole",
        }),
    );
    extra.insert(
        "note".to_string(),
        json!(format!(
            "网络孤版：来自 {} 的固定地址，更新只比对文件大小是否变化",
            host
        )),
    );
    // 基线：本次拉到的包有多大。没有它，下一次检查会因为没有对照而只记不发。
    if let Some(p) = &imp.probe {
        extra.insert("direct_probe".to_string(), direct::probe_json(p));
    }

    catalog.packages.push(Package {
        id: id.clone(),
        name: imp.name.clone(),
        category_id: cid,
        description: imp.desc.clone(),
        version: imp.version.clone(),
        dir: rel_dir,
        favorite: false,
        tags: vec!["网络孤版".to_string()],
        programs,
        extra,
    });
    if let Err(e) = catalog.save(root) {
        catalog.packages.pop();
        let _ = std::fs::remove_dir_all(&dest);
        return Err(format!("写入清单失败：{e}"));
    }
    Ok((id, imp.name))
}

/// 同一个地址是不是已经有包在管（避免"拉两次出现两个同 url 的包"）
pub fn existing(catalog: &Catalog, url: &str) -> Option<String> {
    let want = url.trim();
    catalog
        .packages
        .iter()
        .find(|p| direct::source_of(p).is_some_and(|d| d.url == want))
        .map(|p| p.name.clone())
}

/// 暂存路径（测试与清理用）
pub fn stage_dir(root: &Path, url: &str) -> PathBuf {
    root.join("data").join("staging").join(stage_key(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_file_urls_only() {
        assert!(looks_like_file(
            "https://releases.landrop.app/landrop-v2-qt/LANDrop-latest-win.zip"
        ));
        assert!(looks_like_file("http://x.com/a/setup.exe"));
        // GitHub 仓库页 / release 页不算文件
        assert!(!looks_like_file("https://github.com/Ray-lea/Argus"));
        assert!(!looks_like_file(
            "https://github.com/Ray-lea/Argus/releases/tag/v1.2.3"
        ));
        // 裸仓库名、空串、非 http
        assert!(!looks_like_file("Ray-lea/Argus"));
        assert!(!looks_like_file(""));
        assert!(!looks_like_file("ftp://x/a.zip"));
    }

    #[test]
    fn guesses_name_and_version() {
        assert_eq!(
            guess_name("https://releases.landrop.app/landrop-v2-qt/LANDrop-latest-win.zip"),
            "LANDrop"
        );
        assert_eq!(
            guess_name("https://x.com/GeekUninstaller-portable.zip"),
            "GeekUninstaller"
        );
        // 全被剥光时退回原名，不返回空
        assert_eq!(guess_name("https://x.com/latest-win.zip"), "latest-win");
        assert_eq!(
            guess_version("https://x.com/app/MyApp-2.1.3-win-x64.zip"),
            "2.1.3"
        );
        // 没有版本号就是空（更新完全靠大小）
        assert_eq!(guess_version("https://x.com/LANDrop-latest-win.zip"), "");
    }

    #[test]
    fn stage_key_is_stable_and_distinct() {
        let a = stage_key("https://x.com/A.zip");
        let b = stage_key("https://x.com/A.zip");
        let c = stage_key("https://y.com/A.zip");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert!(a.starts_with("net-a-"), "{a}");
        // 暂存目录就在 data/staging/<key>，与 fetch 落盘位置一致
        let dir = stage_dir(Path::new("R"), "https://x.com/A.zip");
        assert!(dir.ends_with(&a), "{}", dir.display());
    }

    #[test]
    fn existing_finds_same_url() {
        let mut cat = Catalog::empty_with_categories();
        let mut extra = model::Extra::new();
        extra.insert(
            "package_source".to_string(),
            json!({ "type": "direct", "url": "https://x.com/A.zip", "version": "" }),
        );
        cat.packages.push(Package {
            id: "a".into(),
            name: "A".into(),
            extra,
            ..Default::default()
        });
        assert_eq!(existing(&cat, "https://x.com/A.zip").as_deref(), Some("A"));
        assert!(existing(&cat, "https://x.com/B.zip").is_none());
    }
}
