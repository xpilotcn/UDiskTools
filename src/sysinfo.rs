//! 硬件与系统信息采集。
//! 采集范围限定为注册表 + Win32 API（FR-02.10），不引入第三方采集库、不访问传感器。

use std::ffi::c_void;

#[derive(Default, Clone)]
pub struct CpuInfo {
    pub name: String,
    pub logical: u32,
}

#[derive(Default, Clone)]
pub struct MemInfo {
    pub total_mb: u64,
    pub avail_mb: u64,
    pub load_pct: u32,
}

#[derive(Default, Clone)]
pub struct DiskInfo {
    pub letter: char,
    pub total_gb: f64,
    pub free_gb: f64,
}

#[derive(Default, Clone)]
pub struct OsInfo {
    pub name: String,
    pub build: String,
    pub host: String,
    pub arch: String,
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub cpu: CpuInfo,
    pub mem: MemInfo,
    pub gpus: Vec<String>,
    pub disks: Vec<DiskInfo>,
    pub os: OsInfo,
}

pub fn collect() -> Snapshot {
    Snapshot {
        cpu: collect_cpu(),
        mem: collect_mem(),
        gpus: collect_gpus(),
        disks: collect_disks(),
        os: collect_os(),
    }
}

/// 取某个路径所在盘的容量（状态条的"剩余空间条"用）：盘符 + 总量/可用，单位 GB。
/// 取不到（UNC 路径、网络盘、盘符缺失）时返回 None，界面据此隐藏该条，不做假数据。
pub fn disk_of(path: &std::path::Path) -> Option<DiskInfo> {
    // 相对路径（--root .m3test\root 这类）先按当前目录转绝对，否则取不到盘符
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy().to_string();
    let bytes = s.as_bytes();
    let letter = if bytes.len() >= 2 && bytes[1] == b':' {
        (bytes[0] as char).to_ascii_uppercase()
    } else {
        return None;
    };
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let wide: Vec<u16> = format!("{letter}:\\")
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let (mut free_avail, mut total, mut total_free) = (0u64, 0u64, 0u64);
    let ok =
        unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free_avail, &mut total, &mut total_free) };
    if ok == 0 || total == 0 {
        return None;
    }
    Some(DiskInfo {
        letter,
        total_gb: total as f64 / 1_073_741_824.0,
        free_gb: total_free as f64 / 1_073_741_824.0,
    })
}

// ---------------------------------------------------------------- Win32 绑定

#[repr(C)]
struct MemoryStatusEx {
    length: u32,
    memory_load: u32,
    total_phys: u64,
    avail_phys: u64,
    total_page_file: u64,
    avail_page_file: u64,
    total_virtual: u64,
    avail_virtual: u64,
    avail_extended_virtual: u64,
}

#[repr(C)]
struct SystemInfo {
    arch: u16,
    reserved: u16,
    page_size: u32,
    min_app: *mut c_void,
    max_app: *mut c_void,
    active_mask: usize,
    num_processors: u32,
    processor_type: u32,
    alloc_granularity: u32,
    processor_level: u16,
    processor_revision: u16,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    fn GetSystemInfo(info: *mut SystemInfo);
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free_avail: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: *mut c_void,
        sub_key: *const u16,
        value: *const u16,
        flags: u32,
        out_type: *mut u32,
        data: *mut c_void,
        data_len: *mut u32,
    ) -> i32;
}

const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
const RRF_RT_REG_SZ: u32 = 0x0000_0002;
const RRF_RT_REG_DWORD: u32 = 0x0000_0010;

/// 读 HKLM 下的 DWORD 值
fn reg_dword(sub_key: &str, value: &str) -> Option<u32> {
    let sk = wide(sub_key);
    let v = wide(value);
    let mut out: u32 = 0;
    let mut cb: u32 = 4;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE as *mut c_void,
            sk.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            &mut out as *mut u32 as *mut c_void,
            &mut cb,
        )
    };
    if rc == 0 { Some(out) } else { None }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读 HKLM 下的字符串值
fn reg_str(sub_key: &str, value: &str) -> Option<String> {
    let sk = wide(sub_key);
    let v = wide(value);
    let mut buf = [0u16; 1024];
    let mut cb: u32 = (buf.len() * 2) as u32;
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE as *mut c_void,
            sk.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut cb,
        )
    };
    if rc != 0 {
        return None;
    }
    let len = (cb as usize / 2).saturating_sub(1).min(buf.len());
    let s = String::from_utf16_lossy(&buf[..len]).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

// ---------------------------------------------------------------- 各部件采集

fn collect_cpu() -> CpuInfo {
    let name = reg_str(
        r"HARDWARE\DESCRIPTION\System\CentralProcessor\0",
        "ProcessorNameString",
    )
    .unwrap_or_else(|| "未知处理器".to_string());

    let mut info = SystemInfo {
        arch: 0,
        reserved: 0,
        page_size: 0,
        min_app: std::ptr::null_mut(),
        max_app: std::ptr::null_mut(),
        active_mask: 0,
        num_processors: 0,
        processor_type: 0,
        alloc_granularity: 0,
        processor_level: 0,
        processor_revision: 0,
    };
    unsafe { GetSystemInfo(&mut info) };

    CpuInfo {
        name,
        logical: info.num_processors.max(1),
    }
}

fn collect_mem() -> MemInfo {
    let mut m = MemoryStatusEx {
        length: std::mem::size_of::<MemoryStatusEx>() as u32,
        memory_load: 0,
        total_phys: 0,
        avail_phys: 0,
        total_page_file: 0,
        avail_page_file: 0,
        total_virtual: 0,
        avail_virtual: 0,
        avail_extended_virtual: 0,
    };
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    if ok == 0 {
        return MemInfo::default();
    }
    MemInfo {
        total_mb: m.total_phys / (1024 * 1024),
        avail_mb: m.avail_phys / (1024 * 1024),
        load_pct: m.memory_load,
    }
}

fn collect_gpus() -> Vec<String> {
    let mut gpus = Vec::new();
    for i in 0..4 {
        let key = format!(
            r"SYSTEM\CurrentControlSet\Control\Class\{{4d36e968-e325-11ce-bfc1-08002be10318}}\{i:04}"
        );
        if let Some(desc) = reg_str(&key, "DriverDesc")
            && !gpus.iter().any(|g: &String| g == &desc)
        {
            gpus.push(desc);
        }
    }
    gpus
}

fn collect_disks() -> Vec<DiskInfo> {
    let mut disks = Vec::new();
    for c in b'C'..=b'Z' {
        let path: Vec<u16> = format!("{}:\\", c as char)
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (mut free_avail, mut total, mut total_free) = (0u64, 0u64, 0u64);
        let ok = unsafe {
            GetDiskFreeSpaceExW(path.as_ptr(), &mut free_avail, &mut total, &mut total_free)
        };
        if ok != 0 && total > 0 {
            disks.push(DiskInfo {
                letter: c as char,
                total_gb: total as f64 / 1_073_741_824.0,
                free_gb: total_free as f64 / 1_073_741_824.0,
            });
        }
    }
    disks
}

fn collect_os() -> OsInfo {
    let key = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = reg_str(key, "ProductName").unwrap_or_else(|| "Windows".to_string());
    let display = reg_str(key, "DisplayVersion").unwrap_or_default();
    let build_num: u32 = reg_str(key, "CurrentBuildNumber")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let ubr = reg_dword(key, "UBR").unwrap_or(0);

    // Win11 的 ProductName 在注册表里仍写着 "Windows 10"，按 NT 版本号纠正
    let product = if build_num >= 22_000 {
        product.replace("Windows 10", "Windows 11")
    } else {
        product
    };
    let name = if display.is_empty() {
        product
    } else {
        format!("{product} {display}")
    };
    let build = if build_num > 0 {
        format!("{build_num}.{ubr}")
    } else {
        String::new()
    };

    OsInfo {
        name,
        build,
        host: std::env::var("COMPUTERNAME").unwrap_or_else(|_| "-".to_string()),
        arch: std::env::consts::ARCH.to_string(),
    }
}
