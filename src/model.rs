//! 数据模型：catalog.json（本地清单）与 appsource.json（远程源）共用同一套结构。
//! 见需求文档 5.2 / 5.7：包（package）内嵌程序（program）两层。
#![allow(dead_code)] // 部分字段为 M2/M3 预留（版本、简介、来源等），M1 尚未读取

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// 未显式建模的字段（package_source / icon / note / size_bytes …）原样保留，
/// 保证"读入 → 改一条 → 写回"不会丢源里的其他信息。
pub type Extra = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Catalog {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub categories: Vec<Category>,
    #[serde(default)]
    pub packages: Vec<Package>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Category {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub order: i32,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Package {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub category_id: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub favorite: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub programs: Vec<Program>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
pub struct Program {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub exe: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub run_as_admin: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Package {
    /// FR-04.6 引用模式：只登记外部路径，不把文件搬进 U 盘。
    ///
    /// 用 `extra.mode = "reference"` 标记而不是新增顶层字段——`extra` 是 flatten 的，
    /// 老版本读到不认识的 `mode` 会原样保留写回，不会把条目写坏。
    pub fn is_reference(&self) -> bool {
        self.extra.get("mode").and_then(|v| v.as_str()) == Some("reference")
    }

    /// 引用模式下被引用的外部目录（绝对路径）。非引用模式一律 `None`。
    pub fn ref_path(&self) -> Option<PathBuf> {
        if !self.is_reference() {
            return None;
        }
        self.extra
            .get("ref_path")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    /// v1.94.0：用户手动勾选「停止升级」。
    ///
    /// 存在 `extra.stop_update`（bool）里，缺省 `false`：旧 catalog 没有这个字段时
    /// 按"正常检查"处理，不做迁移。勾选后所有更新检查入口（软件库面板扫描、
    /// 启动/源同步、右键单包检测、CLI）都跳过该包；取消勾选会显式写回 `false`。
    pub fn stop_update(&self) -> bool {
        self.extra
            .get("stop_update")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    }
}

/// 清单来源：用于界面标注，避免"源预览"被误当成已落地
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Origin {
    /// data/catalog.json 正常读取
    Local,
    /// 无 catalog.json，临时展示仓库内 appsource.json 的内容
    SourcePreview,
    /// --bench N 生成的基线测试数据
    Bench(usize),
    /// 首次运行，空清单
    Empty,
}

impl Catalog {
    pub fn empty_with_categories() -> Self {
        Catalog {
            schema_version: 2,
            updated_at: String::new(),
            categories: default_categories(),
            packages: Vec::new(),
            extra: Extra::new(),
        }
    }

    /// 优先读 data/catalog.json；没有则回落读仓库根 appsource.json（预览）
    ///
    /// `.bak` 自愈：`save()` 每次覆盖前会把旧文件复制成 `catalog.json.bak`。
    /// 主文件损坏（断电写一半、手改坏 JSON）时自动用备份顶上，并把坏文件改名留证，
    /// 避免"一次解析失败就显示成空清单、下一次保存把整个集合覆盖掉"。
    pub fn load(root: &Path) -> (Self, Origin, Option<String>) {
        let local = root.join("data").join("catalog.json");
        if local.exists() {
            let err_note: String = match std::fs::read(&local) {
                Ok(bytes) => match serde_json::from_slice::<Catalog>(&bytes) {
                    Ok(mut c) => {
                        if c.categories.is_empty() {
                            c.categories = default_categories();
                        }
                        return (c, Origin::Local, None);
                    }
                    Err(e) => format!("catalog.json 解析失败：{e}"),
                },
                Err(e) => format!("catalog.json 读取失败：{e}"),
            };

            // 主文件坏了 → 找备份
            let bak = root.join("data").join("catalog.json.bak");
            if let Ok(bytes) = std::fs::read(&bak)
                && let Ok(mut c) = serde_json::from_slice::<Catalog>(&bytes)
            {
                if c.categories.is_empty() {
                    c.categories = default_categories();
                }
                // 坏文件改名留证（保留现场，不直接删）
                let bad = root.join("data").join(format!(
                    "catalog.bad-{}.json",
                    now_local_iso().replace([':', 'T', '+'], "")
                ));
                let _ = std::fs::copy(&local, &bad);
                return (
                    c,
                    Origin::Local,
                    Some(format!(
                        "{err_note}；已从 catalog.json.bak 恢复（坏文件备份为 {}）",
                        bad.file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default()
                    )),
                );
            }
            return (
                Catalog::empty_with_categories(),
                Origin::Local,
                Some(format!("{err_note}；catalog.json.bak 也不可用")),
            );
        }

        let remote = root.join("appsource.json");
        if remote.exists()
            && let Ok(bytes) = std::fs::read(&remote)
            && let Ok(mut c) = serde_json::from_slice::<Catalog>(&bytes)
        {
            if c.categories.is_empty() {
                c.categories = default_categories();
            }
            return (c, Origin::SourcePreview, None);
        }

        (Catalog::empty_with_categories(), Origin::Empty, None)
    }

    /// 基线压测数据：n 个假包，不落盘，用于测 500 条目下的启动与内存
    pub fn bench(n: usize) -> Self {
        let cats = default_categories();
        let names = [
            "Arke",
            "Argus",
            "LightC",
            "HWiNFO",
            "CPU-Z",
            "GPU-Z",
            "7-Zip",
            "Everything",
            "PowerToys",
            "Rufus",
            "Ventoy",
            "CrystalDiskInfo",
        ];
        let mut packages = Vec::with_capacity(n);
        for i in 0..n {
            let cat = &cats[i % cats.len()];
            let base = names[i % names.len()];
            packages.push(Package {
                id: format!("bench_{i:04}"),
                name: format!("{base} {i:03}"),
                category_id: cat.id.clone(),
                description: "基线压测条目".to_string(),
                version: "1.0.0".to_string(),
                dir: String::new(),
                favorite: i % 17 == 0,
                tags: Vec::new(),
                programs: vec![Program {
                    id: format!("bench_{i:04}_p0"),
                    name: format!("{base}.exe"),
                    exe: format!("{base}.exe"),
                    default: true,
                    run_as_admin: false,
                    extra: Extra::new(),
                }],
                extra: Extra::new(),
            });
        }
        Catalog {
            schema_version: 2,
            updated_at: String::new(),
            categories: cats,
            packages,
            extra: Extra::new(),
        }
    }

    pub fn count_in(&self, cat_id: &str) -> usize {
        self.packages
            .iter()
            .filter(|p| p.category_id == cat_id)
            .count()
    }

    pub fn category(&self, id: &str) -> Option<Category> {
        self.categories.iter().find(|c| c.id == id).cloned()
    }

    /// 原子写 data/catalog.json：先把旧文件复制成 `.bak`，再写 .tmp 后 rename，
    /// 避免半截文件（FR-05.10）与"主文件坏了没得救"（`.bak` 自愈，见 `load`）
    pub fn save(&self, root: &Path) -> Result<PathBuf, String> {
        let dir = root.join("data");
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建 data 目录失败：{e}"))?;
        let target = dir.join("catalog.json");
        let tmp = dir.join("catalog.json.tmp");

        let mut me = self.clone();
        me.updated_at = now_local_iso();
        let bytes = serde_json::to_vec_pretty(&me).map_err(|e| format!("序列化清单失败：{e}"))?;
        std::fs::write(&tmp, bytes).map_err(|e| format!("写临时文件失败：{e}"))?;
        // 备份旧版（复制而非重命名：重命名会让"写 tmp 成功但 rename 失败"时主文件消失）
        // v1.57：只有"旧主文件能解析"才刷新备份。主文件已损坏时（load 刚用 .bak 顶上），
        // 若照旧把它复制成 .bak，等于用坏内容把唯一可用的备份覆盖掉，下次就真没得救了。
        if let Ok(old) = std::fs::read(&target)
            && serde_json::from_slice::<Catalog>(&old).is_ok()
        {
            let _ = std::fs::copy(&target, dir.join("catalog.json.bak"));
        }
        std::fs::rename(&tmp, &target).map_err(|e| format!("替换 catalog.json 失败：{e}"))?;
        Ok(target)
    }

    /// FR-13.6 ③ 分类随源更新：按 id 合并。
    ///
    /// 规则（不做"源删本地也跟着删"，那等于让远端一次误操作清空用户目录结构）：
    /// * 源新增的分类 → 追加到末尾，`order` 取源值
    /// * 两边都有 → 只更新显示名；`dir` 仅当本地为空时采纳源值（不搬动已有目录）
    /// * 本地独有的分类 → 保留
    ///
    /// 返回人可读的变更说明（空 = 无变化）。
    pub fn merge_categories(local: &mut Vec<Category>, remote: &[Category]) -> Vec<String> {
        let mut notes = Vec::new();
        for rc in remote {
            match local.iter_mut().find(|c| c.id == rc.id) {
                Some(lc) => {
                    if !rc.name.is_empty() && rc.name != lc.name {
                        notes.push(format!("分类改名：{} → {}", lc.name, rc.name));
                        lc.name = rc.name.clone();
                    }
                    if lc.dir.trim().is_empty() && !rc.dir.trim().is_empty() {
                        lc.dir = rc.dir.clone();
                        notes.push(format!("分类 {} 补上目录 {}", lc.id, rc.dir));
                    }
                }
                None => {
                    notes.push(format!("新增分类：{}（{}）", rc.name, rc.id));
                    local.push(rc.clone());
                }
            }
        }
        local.sort_by_key(|c| c.order);
        notes
    }

    // ------------------------------------------------------------ FR-03.1 分类维护

    /// 新建分类时建议的目录名：编号 = 现有最大 + 1（内置 01~11，新增从 12 起，落盘后不重排）
    pub fn suggest_cat_dir(&self) -> String {
        let mut max_n = 11u32;
        for c in &self.categories {
            if let Some(n) = c
                .dir
                .split('-')
                .next()
                .and_then(|s| s.trim().parse::<u32>().ok())
            {
                max_n = max_n.max(n);
            }
        }
        format!("{:02}-", max_n + 1)
    }

    /// 按分类名生成目录编号（"12-网络工具" 这类中文折叠后仍是可读的 ASCII 片段，
    /// 折不出来就退回 `cat`，保证目录名永远是安全的 ASCII）
    pub fn suggest_cat_dir_for(&self, name: &str) -> String {
        let s = slug(name);
        let s = if s.is_empty() { "cat".to_string() } else { s };
        format!("{}{}", self.suggest_cat_dir(), s)
    }

    /// 新增分类（只改内存，目录创建与落盘由调用方做）。
    /// `dir` 必须唯一：分类目录是"分类即目录"的物理结构，两个分类共用一个目录会互相污染。
    pub fn add_category(&mut self, name: &str, dir: &str) -> Result<String, String> {
        let name = name.trim();
        let dir = dir.trim();
        if name.is_empty() {
            return Err("分类名称不能为空".to_string());
        }
        if self.categories.iter().any(|c| c.name == name) {
            return Err(format!("已有同名分类「{name}」"));
        }
        if dir.is_empty() {
            return Err("分类目录不能为空（形如 12-games）".to_string());
        }
        if !dir
            .chars()
            .next()
            .map(|c| c.is_ascii_digit())
            .unwrap_or(false)
        {
            return Err(
                "分类目录要以两位编号开头（形如 12-games），保证资源管理器里排序稳定".into(),
            );
        }
        if self
            .categories
            .iter()
            .any(|c| c.dir.eq_ignore_ascii_case(dir))
        {
            return Err(format!("目录 {dir} 已被其他分类占用"));
        }

        let mut id = format!("cat_{}", slug(name));
        if self.categories.iter().any(|c| c.id == id) {
            let base = id.clone();
            let mut n = 2;
            while self
                .categories
                .iter()
                .any(|c| c.id == format!("{base}_{n}"))
            {
                n += 1;
            }
            id = format!("{base}_{n}");
        }
        let order = self.categories.iter().map(|c| c.order).max().unwrap_or(0) + 10;
        self.categories.push(Category {
            id: id.clone(),
            name: name.to_string(),
            dir: dir.to_string(),
            order,
            extra: Extra::default(),
        });
        self.categories.sort_by_key(|c| c.order);
        Ok(id)
    }

    /// 重命名分类：只改显示名，**目录不动**（编号一经落盘不再重排，否则包里记录的相对路径全废）
    pub fn rename_category(&mut self, id: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() {
            return Err("分类名称不能为空".to_string());
        }
        if self.categories.iter().any(|c| c.id != id && c.name == name) {
            return Err(format!("已有同名分类「{name}」"));
        }
        let c = self
            .categories
            .iter_mut()
            .find(|c| c.id == id)
            .ok_or_else(|| "分类不存在".to_string())?;
        c.name = name.to_string();
        Ok(())
    }

    /// 删除分类：**只允许删空分类**。
    /// 有包时不偷偷把包一起删掉，也不自动迁移到"其他"——让用户明确选一个去处再删。
    pub fn remove_category(&mut self, id: &str) -> Result<String, String> {
        let used = self.packages.iter().filter(|p| p.category_id == id).count();
        let c = self
            .categories
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| "分类不存在".to_string())?;
        if used > 0 {
            return Err(format!(
                "「{}」下还有 {used} 个软件包，先把它们改到别的分类再删",
                c.name
            ));
        }
        let dir = c.dir.clone();
        self.categories.retain(|c| c.id != id);
        Ok(dir)
    }

    /// 上移 / 下移：交换位置后按 10 递增重排 order，避免多个分类 order 相同导致"点了没反应"
    pub fn shift_category(&mut self, id: &str, delta: i32) -> bool {
        let Some(idx) = self.categories.iter().position(|c| c.id == id) else {
            return false;
        };
        let target = idx as i32 + delta;
        if target < 0 || target as usize >= self.categories.len() {
            return false;
        }
        self.categories.swap(idx, target as usize);
        for (i, c) in self.categories.iter_mut().enumerate() {
            c.order = (i as i32) * 10;
        }
        true
    }
}

/// 包 id / 程序 id：小写、只留 a-z0-9 与 '-'，其余折叠为 '-'
pub fn slug(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_dash = false;
    for ch in s.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "item".to_string()
    } else {
        trimmed
    }
}

/// 本机时间（UTC+8 固定，无夏令时）
pub fn now_local_iso() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let local = secs + 8 * 3600;
    let days = local.div_euclid(86_400);
    let rem = local.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+08:00",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// Howard Hinnant 的 civil_from_days：把「1970-01-01 起的天数」换成公历日期
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn default_categories() -> Vec<Category> {
    [
        ("cat_system", "系统工具", "01-system", 10),
        ("cat_optimize", "Windows 优化", "02-optimize", 15),
        ("cat_hardware", "硬件检测", "03-hardware", 20),
        ("cat_file", "文件工具", "04-file", 30),
        ("cat_network", "网络工具", "05-network", 40),
        ("cat_media", "影音处理", "06-media", 50),
        ("cat_image", "图像处理", "07-image", 60),
        ("cat_dev", "开发工具", "08-dev", 70),
        ("cat_office", "办公效率", "09-office", 80),
        ("cat_security", "安全维护", "10-security", 90),
        ("cat_other", "其他", "11-other", 100),
    ]
    .iter()
    .map(|(id, name, dir, order)| Category {
        id: (*id).to_string(),
        name: (*name).to_string(),
        dir: (*dir).to_string(),
        order: *order,
        extra: Extra::new(),
    })
    .collect()
}

/// 版本号比较：按非数字切段，数字段按数值比（"0.12.3" < "0.13.0"，"v1" == "1"）
pub fn cmp_version(a: &str, b: &str) -> std::cmp::Ordering {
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

/// 程序根目录 = 可执行文件所在目录（便携原则：不认安装路径）
pub fn program_root() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("udt-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("data")).unwrap();
        d
    }

    #[test]
    fn catalog_bak_self_heal() {
        let root = tmp_root("bak");
        let mut c = Catalog::empty_with_categories();
        c.packages.push(Package {
            id: "p1".to_string(),
            name: "包一".to_string(),
            ..Default::default()
        });
        // 连存两次：第二次会把第一版复制成 .bak
        c.save(&root).unwrap();
        c.save(&root).unwrap();

        // 主文件被写坏（模拟断电/手改）
        std::fs::write(root.join("data").join("catalog.json"), b"{ broken").unwrap();
        let (got, origin, warn) = Catalog::load(&root);
        assert!(matches!(origin, Origin::Local));
        assert_eq!(got.packages.len(), 1, "必须从 .bak 恢复出 1 个包");
        assert!(warn.unwrap().contains("catalog.json.bak"));

        // 坏文件要留现场，不能被静默丢掉
        let bads = std::fs::read_dir(root.join("data"))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("catalog.bad-"))
            .count();
        assert_eq!(bads, 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn save_keeps_good_backup_when_main_is_corrupt() {
        // v1.57 回归：坏主文件被自愈之后又发生一次保存，
        // 不能把坏内容复制成 .bak——否则唯一能救命的备份就没了。
        let root = tmp_root("bak2");
        let mut c = Catalog::empty_with_categories();
        c.packages.push(Package {
            id: "p1".to_string(),
            name: "包一".to_string(),
            ..Default::default()
        });
        c.save(&root).unwrap();
        c.save(&root).unwrap(); // .bak = 1 个包
        std::fs::write(root.join("data").join("catalog.json"), b"{ broken").unwrap();

        let (mut got, _, _) = Catalog::load(&root);
        assert_eq!(got.packages.len(), 1);
        got.packages[0].name = "包一（改）".to_string();
        got.save(&root).unwrap();

        let bak = std::fs::read(root.join("data").join("catalog.json.bak")).unwrap();
        let parsed: Catalog = serde_json::from_slice(&bak).expect("备份必须仍是合法清单");
        assert_eq!(parsed.packages.len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn categories_merge_keeps_local() {
        let mut local = default_categories();
        let mut remote = local.clone();
        // 源：改名 + 新增分类
        remote[0].name = "系统工具（新）".to_string();
        remote.push(Category {
            id: "cat_ai".to_string(),
            name: "AI 工具".to_string(),
            dir: "12-ai".to_string(),
            order: 110,
            extra: Extra::new(),
        });
        // 本地自建分类：源里没有，合并后必须留下
        local.push(Category {
            id: "cat_mine".to_string(),
            name: "我的收藏".to_string(),
            dir: "99-mine".to_string(),
            order: 999,
            extra: Extra::new(),
        });

        let notes = Catalog::merge_categories(&mut local, &remote);
        assert!(notes.iter().any(|n| n.contains("系统工具（新）")));
        assert!(notes.iter().any(|n| n.contains("AI 工具")));
        assert!(
            local.iter().any(|c| c.id == "cat_mine"),
            "本地独有分类不能被删"
        );
        assert!(local.iter().any(|c| c.id == "cat_ai"), "源新增分类要进来");
        // 已存在的分类只改显示名，目录不动（否则会把用户的 apps 子目录搬丢）
        let sys = local.iter().find(|c| c.id == "cat_system").unwrap();
        assert_eq!(sys.dir, "01-system");
        assert_eq!(sys.name, "系统工具（新）");
    }

    #[test]
    fn category_crud_and_order() {
        let mut c = Catalog::empty_with_categories();
        let n0 = c.categories.len();

        // 新建：目录编号自动延续（内置 11 个分类占 01~11），且带上名称片段
        let d = c.suggest_cat_dir_for("代理工具");
        assert!(
            d.starts_with("12-"),
            "内置分类占到 11，新分类应从 12 起：{d}"
        );
        assert!(d.len() > 3, "目录名不能只有一个编号：{d}");
        assert!(d.is_ascii(), "目录名必须是纯 ASCII：{d}");
        let id = c.add_category("代理工具", &d).unwrap();
        assert_eq!(c.categories.len(), n0 + 1);
        // 重名要被挡住
        assert!(c.add_category("代理工具", "14-x").is_err());

        // 改名只动 name，dir 不变
        c.rename_category(&id, "代理与加速").unwrap();
        let got = c.categories.iter().find(|c| c.id == id).unwrap();
        assert_eq!(got.name, "代理与加速");
        assert_eq!(got.dir, d);

        // 排序：能上移、到头不越界
        let before = c.categories.iter().position(|c| c.id == id).unwrap();
        assert!(c.shift_category(&id, -1));
        assert_eq!(
            c.categories.iter().position(|c| c.id == id).unwrap(),
            before - 1
        );
        // 一路顶到最前，再多按一次必须返回 false（不越界）
        while c.shift_category(&id, -1) {}
        assert_eq!(c.categories.iter().position(|c| c.id == id).unwrap(), 0);
        assert!(!c.shift_category(&id, -1), "已在最前，再上移应返回 false");
        let orders: Vec<i32> = {
            let mut v = c.categories.clone();
            v.sort_by_key(|c| c.order);
            v.iter().map(|c| c.order).collect()
        };
        assert!(
            orders.windows(2).all(|w| w[0] < w[1]),
            "顺序值必须严格递增且唯一：{orders:?}"
        );

        // 删除：有包时拒绝，空分类才允许
        c.packages.push(Package {
            id: "px".to_string(),
            name: "占位".to_string(),
            category_id: id.clone(),
            ..Default::default()
        });
        let err = c.remove_category(&id).unwrap_err();
        assert!(err.contains("1"), "错误信息要点出还有几个包：{err}");
        c.packages.clear();
        assert_eq!(c.remove_category(&id).unwrap(), d);
        assert!(!c.categories.iter().any(|c| c.id == id));

        // 落盘再读回：分类结构不能丢
        let root = tmp_root("catcrud");
        c.add_category("临时", "20-tmp").unwrap();
        c.save(&root).unwrap();
        let (back, _, _) = Catalog::load(&root);
        assert_eq!(back.categories.len(), c.categories.len());
        let names: Vec<&str> = back.categories.iter().map(|c| c.name.as_str()).collect();
        assert!(names.contains(&"临时"));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// FR-04.6：引用模式靠 extra 里的两个键表达，且要能经受一次序列化往返
    #[test]
    fn reference_mode_roundtrip() {
        let mut extra = Extra::new();
        extra.insert("mode".into(), serde_json::json!("reference"));
        extra.insert("ref_path".into(), serde_json::json!("D:\\Tools\\SomeApp"));
        let p = Package {
            id: "x".into(),
            name: "某软件".into(),
            category_id: "cat_other".into(),
            dir: String::new(),
            extra,
            ..Default::default()
        };
        assert!(p.is_reference());
        assert_eq!(p.ref_path(), Some(PathBuf::from("D:\\Tools\\SomeApp")));

        // flatten 的 extra 必须原样进出，否则老版本一读一写就把引用标记吃掉了
        let s = serde_json::to_string(&p).unwrap();
        assert!(
            s.contains("\"mode\":\"reference\""),
            "写到 json 里要能看见：{s}"
        );
        let back: Package = serde_json::from_str(&s).unwrap();
        assert!(back.is_reference());
        assert_eq!(back.ref_path(), Some(PathBuf::from("D:\\Tools\\SomeApp")));

        // 普通包不能被误判成引用包；ref_path 为空也不能给出个空 PathBuf
        let mut plain = Package::default();
        assert!(!plain.is_reference());
        assert_eq!(plain.ref_path(), None);
        plain
            .extra
            .insert("mode".into(), serde_json::json!("reference"));
        plain
            .extra
            .insert("ref_path".into(), serde_json::json!("   "));
        assert_eq!(plain.ref_path(), None, "空白路径应视为没填");
    }
}
