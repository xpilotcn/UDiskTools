//! 硬件与系统信息采集。
//! 采集范围限定为注册表 + Win32 API（FR-02.10），不引入第三方采集库、不访问传感器。
//!
//! v1.50 起补齐「硬件信息」页需要的八类信息：处理器、主板、内存、显卡、显示器、磁盘、
//! 声卡、网卡。其中主板型号与内存条规格拿不到现成的注册表值，改读 SMBIOS 原始表
//! （`GetSystemFirmwareTable('RSMB')`，仍是系统 API、零依赖）；显示器规格读 EDID
//! （注册表里的二进制值）；物理磁盘型号读 `Services\disk\Enum` + `Enum\<实例>\FriendlyName`，
//! 容量走 `IOCTL_DISK_GET_LENGTH_INFO`。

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

/// v1.50：主板与 BIOS（SMBIOS Type 2 / Type 0）
#[derive(Default, Clone)]
pub struct BoardInfo {
    pub vendor: String,
    pub model: String,
    pub bios: String,
}

/// v1.50：一根内存条（SMBIOS Type 17）
#[derive(Default, Clone)]
pub struct MemModule {
    pub slot: String,
    pub size_mb: u64,
    /// DDR4 / DDR5 / LPDDR5 …
    pub kind: String,
    /// 标称频率（MT/s），拿不到为 0
    pub speed_mhz: u32,
}

/// v1.50：一台显示器（EDID）
#[derive(Default, Clone)]
pub struct MonitorInfo {
    /// 即插即用 ID，如 `HSD0000`
    pub pnp: String,
    /// EDID 里的型号名，常为空
    pub model: String,
    /// 对角尺寸（英寸），拿不到为 0
    pub inches: f32,
}

/// v1.50：一块物理磁盘（不是分区）
#[derive(Default, Clone)]
pub struct PhysDisk {
    pub name: String,
    /// 厂商标称容量，按 10^9 计（2000GB 那种口径）
    pub gb: f64,
}

#[derive(Default, Clone)]
pub struct Snapshot {
    pub cpu: CpuInfo,
    pub mem: MemInfo,
    pub gpus: Vec<String>,
    pub disks: Vec<DiskInfo>,
    pub os: OsInfo,
    pub board: BoardInfo,
    pub modules: Vec<MemModule>,
    pub monitors: Vec<MonitorInfo>,
    pub phys: Vec<PhysDisk>,
    pub sound: Vec<String>,
    pub net: Vec<String>,
}

pub fn collect() -> Snapshot {
    // SMBIOS 一次读完，主板 / 内存 / BIOS 三样都从这张表里出
    let table = smbios_table();
    let (board, modules) = parse_smbios(&table);
    Snapshot {
        cpu: collect_cpu(),
        mem: collect_mem(),
        gpus: collect_gpus(),
        disks: collect_disks(),
        os: collect_os(),
        board,
        modules,
        monitors: collect_monitors(),
        phys: collect_phys(),
        sound: class_devices(
            "4d36e96c-e325-11ce-bfc1-08002be10318",
            &["Microsoft", "Bluetooth", "Streaming"],
        ),
        net: class_devices(
            "4d36e972-e325-11ce-bfc1-08002be10318",
            &[
                "WAN Miniport",
                "Microsoft",
                "Virtual",
                "Hyper-V",
                "Loopback",
                "Bluetooth",
            ],
        ),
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
        // SAFETY: `wide` 为 NUL 结尾宽字符串，三个 `&mut u64` 都是本地出参。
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

/// v1.91：路径所在卷是不是可移动介质（U 盘 / 存储卡 / UASP 移动硬盘）。
///
/// 两级判定，避免把"分区类型被报成固定盘"的 USB 移动硬盘漏判：
/// 1. `GetDriveTypeW` 返回 `DRIVE_REMOVABLE(2)` 直接判定（普通 U 盘、读卡器）；
/// 2. 对 `DRIVE_FIXED(3)` 的卷，打开 `\\.\X:` 发 `IOCTL_STORAGE_QUERY_PROPERTY`
///    查 `STORAGE_DEVICE_DESCRIPTOR`：`BusType == BusTypeUsb(7)` 或
///    `RemovableMedia != 0` 也算可移动（USB 移动硬盘 / UASP 硬盘盒）。
///
/// 取不到（UNC/网络盘、无盘符、权限或 IOCTL 失败）一律返回 `false`（按固定盘处理）：
/// 宁可在固定盘策略下多做一次事件重扫，也不要把固定盘误判成 U 盘导致数字长期不刷新。
pub fn is_removable_path(path: &std::path::Path) -> bool {
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_FIXED: u32 = 3;
    const IOCTL_STORAGE_QUERY_PROPERTY: u32 = 0x002D_1400;
    // STORAGE_PROPERTY_QUERY 两个枚举各 4 字节 + 1 字节 AdditionalParameters，
    // 按 4 字节对齐后 sizeof = 12；只传 8 会被驱动判 STATUS_INFO_LENGTH_MISMATCH(24)。
    const STORAGE_PROPERTY_QUERY_SIZE: usize = 12;
    // STORAGE_DEVICE_DESCRIPTOR 尾部附带厂商/产品等字符串，实际返回 120~400 字节，给足 4096。
    const STORAGE_DEVICE_DESCRIPTOR_SIZE: usize = 4096;
    const BUS_TYPE_USB: u32 = 7;
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;

    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let s = abs.to_string_lossy().to_string();
    let bytes = s.as_bytes();
    if bytes.len() < 2 || bytes[1] != b':' || !bytes[0].is_ascii_alphabetic() {
        return false; // UNC / 无盘符：不按 U 盘策略
    }
    let letter = bytes[0].to_ascii_uppercase();
    let root: Vec<u16> = format!("{letter}:\\\0").encode_utf16().collect();
    // SAFETY: root 为 NUL 结尾宽字符串。
    let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
    if dtype == DRIVE_REMOVABLE {
        return true;
    }
    if dtype != DRIVE_FIXED {
        return false; // 光盘 / RAM 盘 / 远程盘等：按固定盘策略
    }

    // 打开卷设备 `\\.\X:`；IOCTL_STORAGE_QUERY_PROPERTY 是 FILE_ANY_ACCESS，传 0 访问即可。
    let dev: Vec<u16> = format!(r"\\.\{letter}:\0").encode_utf16().collect();
    // SAFETY: dev 为 NUL 结尾设备路径；句柄判空后使用，结尾 CloseHandle。
    let h = unsafe {
        CreateFileW(
            dev.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h as isize == -1 {
        return false;
    }
    // STORAGE_PROPERTY_QUERY { PropertyId=StorageDeviceProperty(0), QueryType=PropertyStandardQuery(0), 填充 }
    let query = [0u32, 0u32, 0u32];
    let mut buf = [0u8; STORAGE_DEVICE_DESCRIPTOR_SIZE];
    let mut ret: u32 = 0;
    // SAFETY: query 为 12 字节本地结构；buf 为本地出参；DeviceIoControl 签名照 windows.h。
    let ok = unsafe {
        DeviceIoControl(
            h,
            IOCTL_STORAGE_QUERY_PROPERTY,
            query.as_ptr() as *mut c_void,
            STORAGE_PROPERTY_QUERY_SIZE as u32,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        )
    };
    unsafe { CloseHandle(h) };
    if ok == 0 || ret < 32 {
        return false;
    }
    // STORAGE_DEVICE_DESCRIPTOR 布局：RemovableMedia 在偏移 10（BYTE），BusType 在偏移 28（u32）
    let removable_media = buf[10] != 0;
    let bus_type = u32::from_le_bytes([buf[28], buf[29], buf[30], buf[31]]);
    removable_media || bus_type == BUS_TYPE_USB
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
// SAFETY: kernel32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn GlobalMemoryStatusEx(buf: *mut MemoryStatusEx) -> i32;
    fn GetSystemInfo(info: *mut SystemInfo);
    fn GetDiskFreeSpaceExW(
        dir: *const u16,
        free_avail: *mut u64,
        total: *mut u64,
        total_free: *mut u64,
    ) -> i32;
    fn GetDriveTypeW(root_path: *const u16) -> u32;
    fn GetSystemFirmwareTable(provider: u32, table_id: u32, buffer: *mut c_void, size: u32) -> u32;
    fn CreateFileW(
        name: *const u16,
        access: u32,
        share: u32,
        sec: *const c_void,
        disposition: u32,
        flags: u32,
        template: *mut c_void,
    ) -> *mut c_void;
    fn DeviceIoControl(
        handle: *mut c_void,
        code: u32,
        in_buf: *mut c_void,
        in_size: u32,
        out_buf: *mut c_void,
        out_size: u32,
        returned: *mut u32,
        overlapped: *mut c_void,
    ) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

#[link(name = "advapi32")]
// SAFETY: advapi32 官方导出（注册表读取），签名照 windows.h。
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
    fn RegOpenKeyExW(
        hkey: *mut c_void,
        sub_key: *const u16,
        options: u32,
        access: u32,
        out: *mut *mut c_void,
    ) -> i32;
    fn RegEnumKeyExW(
        hkey: *mut c_void,
        index: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_len: *mut u32,
        last_write: *mut c_void,
    ) -> i32;
    fn RegCloseKey(hkey: *mut c_void) -> i32;
}

const HKEY_LOCAL_MACHINE: usize = 0x8000_0002;
const RRF_RT_REG_SZ: u32 = 0x0000_0002;
const RRF_RT_REG_BINARY: u32 = 0x0000_0008;
const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
const KEY_READ: u32 = 0x0002_0019;

/// 读 HKLM 下的 DWORD 值
fn reg_dword(sub_key: &str, value: &str) -> Option<u32> {
    let sk = wide(sub_key);
    let v = wide(value);
    let mut out: u32 = 0;
    let mut cb: u32 = 4;
    // SAFETY: `sk`/`v` 为 NUL 结尾宽字符串；`&mut out`/`&mut cb` 是本地出参，`cb` 先填 4（DWORD 字节数）。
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
    // SAFETY: 同 `reg_dword`：宽字符串 + 本地出参，`cb` 先填缓冲区字节数。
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

/// 读 HKLM 下的二进制值（EDID 用）
fn reg_bin(sub_key: &str, value: &str) -> Option<Vec<u8>> {
    let sk = wide(sub_key);
    let v = wide(value);
    let mut buf = vec![0u8; 2048];
    let mut cb = buf.len() as u32;
    // SAFETY: 同上：`cb` 是本地缓冲区长度，函数按需回写实际长度。
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE as *mut c_void,
            sk.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_BINARY,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut cb,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(cb as usize);
    Some(buf)
}

/// 枚举 HKLM 下某个键的直接子键名
fn reg_subkeys(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let w = wide(path);
    let mut hkey: *mut c_void = std::ptr::null_mut();
    // SAFETY: `w` 为 NUL 结尾宽字符串，`&mut hkey` 是本地出参；返回码非 0 就直接 return，不解引用。
    let rc = unsafe {
        RegOpenKeyExW(
            HKEY_LOCAL_MACHINE as *mut c_void,
            w.as_ptr(),
            0,
            KEY_READ,
            &mut hkey,
        )
    };
    if rc != 0 {
        return out;
    }
    let mut idx = 0u32;
    loop {
        let mut name = [0u16; 256];
        let mut cb = name.len() as u32;
        // SAFETY: `hkey` 来自上面 `RegOpenKeyExW` 的成功返回；`name` 是本地 256 长数组，`cb` 为其长度。
        let rc = unsafe {
            RegEnumKeyExW(
                hkey,
                idx,
                name.as_mut_ptr(),
                &mut cb,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            break;
        }
        out.push(String::from_utf16_lossy(&name[..cb as usize]));
        idx += 1;
        // 防御：注册表里这条路径也不该有上千个子键
        if idx > 512 {
            break;
        }
    }
    // SAFETY: `hkey` 是 `RegOpenKeyExW` 成功打开的键，读完关闭一次；失败路径提前 return，不会重复关。
    unsafe { RegCloseKey(hkey) };
    out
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
    // SAFETY: `info` 是本地零初始化结构体，系统按 `SYSTEM_INFO` 大小整块写满。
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
    // SAFETY: `dwLength` 已按 `MEMORYSTATUSEX` 大小填好，指针指向本地结构体。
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
        // SAFETY: 同 `disk_free`：宽字符串 + 本地出参。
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

// ---------------------------------------------------------------- SMBIOS

/// 读 SMBIOS 原始表（`RawSMBIOSData` 头 8 字节已剥掉）。
/// 失败返回空表——调用方据此回落到注册表，界面不显示假数据。
fn smbios_table() -> Vec<u8> {
    const RSMB: u32 = 0x5253_4D42; // 'RSMB' = Raw SMBIOS
    // SAFETY: 只调两次 `GetSystemFirmwareTable`：先问长度、再填本地 `buf`，缓冲区大小与请求完全一致。
    unsafe {
        let size = GetSystemFirmwareTable(RSMB, 0, std::ptr::null_mut(), 0);
        if size <= 8 {
            return Vec::new();
        }
        let mut buf = vec![0u8; size as usize];
        let got = GetSystemFirmwareTable(RSMB, 0, buf.as_mut_ptr() as *mut c_void, size);
        if got <= 8 {
            return Vec::new();
        }
        buf.truncate(got as usize);
        buf.drain(..8);
        buf
    }
}

/// 从 SMBIOS 表里取主板（Type 2）、BIOS 厂商（Type 0）与内存条（Type 17）。
///
/// 表结构：每条 = 4 字节头（type / length / handle 低 / handle 高）+ 定长体，
/// 体后面跟若干个以 0 结尾的字符串，整条以额外的一个 0 结束（即 `00 00`）。
fn parse_smbios(table: &[u8]) -> (BoardInfo, Vec<MemModule>) {
    let mut board = BoardInfo::default();
    let mut mods: Vec<MemModule> = Vec::new();
    let mut i = 0usize;
    while i + 4 <= table.len() {
        let ty = table[i];
        let len = table[i + 1] as usize;
        if len < 4 || i + len > table.len() {
            break;
        }
        let body = &table[i..i + len];

        // 字符串区：以 00 00 结束。注意"双 0"要判在**读完一个串之后**——
        // 若判在每轮开头，单串结构（"XXX\0\0"）的第二轮会落到下一个 0 上，
        // 这时它后面已经是下一条结构的 type 字节，判不出来就会把后续二进制当字符串读。
        let mut j = i + len;
        let mut strs: Vec<String> = Vec::new();
        loop {
            if j + 1 >= table.len() {
                j = table.len();
                break;
            }
            if table[j] == 0 {
                // 没有任何字符串的结构：两个 0 连着
                j += 2;
                break;
            }
            let start = j;
            while j < table.len() && table[j] != 0 {
                j += 1;
            }
            strs.push(String::from_utf8_lossy(&table[start..j]).trim().to_string());
            if j + 1 < table.len() && table[j] == 0 && table[j + 1] == 0 {
                j += 2;
                break;
            }
            j += 1;
        }
        let get = |n: u8| -> String {
            if n == 0 {
                String::new()
            } else {
                strs.get(n as usize - 1).cloned().unwrap_or_default()
            }
        };

        match ty {
            // Type 0：BIOS
            0 => board.bios = get(*body.get(4).unwrap_or(&0)),
            // Type 2：主板
            2 => {
                board.vendor = get(*body.get(4).unwrap_or(&0));
                board.model = get(*body.get(5).unwrap_or(&0));
            }
            // Type 17：内存设备
            17 if len >= 0x15 => {
                let raw = u16::from_le_bytes([body[0x0C], body[0x0D]]);
                // bit15 置位表示单位是 KB（SMBIOS 2.7 及以前的小容量条）
                let in_kb = raw & 0x8000 != 0;
                let val = (raw & 0x7FFF) as u64;
                let mb = if in_kb { val / 1024 } else { val };
                // 0x7FFF / 0xFFFF 是"未知"、0 是"空插槽"，都不该出现在清单里
                if mb > 0 && mb < 1_048_576 {
                    let kind = mem_type(*body.get(0x12).unwrap_or(&0));
                    let speed = if len >= 0x17 {
                        u16::from_le_bytes([body[0x15], body[0x16]]) as u32
                    } else {
                        0
                    };
                    mods.push(MemModule {
                        slot: get(*body.get(0x10).unwrap_or(&0)),
                        size_mb: mb,
                        kind,
                        speed_mhz: speed,
                    });
                }
            }
            _ => {}
        }
        i = j;
    }
    (board, mods)
}

/// SMBIOS Type 17 的 Memory Type 字段 → 人话
fn mem_type(t: u8) -> String {
    let s = match t {
        0x03 => "DDR",
        0x07 => "DDR2",
        0x0F => "DDR2 FB-DIMM",
        0x13 => "DDR3",
        0x18 => "DDR3",
        0x1A => "DDR4",
        0x1B => "LPDDR",
        0x1C => "LPDDR2",
        0x1D => "LPDDR3",
        0x1E => "LPDDR4",
        0x22 => "DDR5",
        0x23 => "LPDDR5",
        _ => "",
    };
    s.to_string()
}

// ---------------------------------------------------------------- 显示器（EDID）

fn collect_monitors() -> Vec<MonitorInfo> {
    let mut out: Vec<MonitorInfo> = Vec::new();
    let base = r"SYSTEM\CurrentControlSet\Enum\DISPLAY";
    for pnp in reg_subkeys(base) {
        for inst in reg_subkeys(&format!(r"{base}\{pnp}")) {
            let sub = format!(r"{base}\{pnp}\{inst}\Device Parameters");
            let Some(edid) = reg_bin(&sub, "EDID") else {
                continue;
            };
            if edid.len() < 128 || edid[..8] != [0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00] {
                continue;
            }
            if let Some(m) = parse_edid(&pnp, &edid)
                // 0 英寸的多是转接板/虚拟屏（EDID 不带物理尺寸），排掉；
                // 同一块屏的 HDMI / Type-C 两个输入会出现两条，按 pnp + 尺寸去重。
                && m.inches > 1.0
                && !out
                    .iter()
                    .any(|x| x.pnp == m.pnp && (x.inches - m.inches).abs() < 0.5)
            {
                out.push(m);
            }
        }
    }
    out
}

/// EDID 1.3/1.4 前 128 字节里取型号名与物理尺寸。
fn parse_edid(pnp: &str, e: &[u8]) -> Option<MonitorInfo> {
    let w_cm = *e.get(0x15)? as f32;
    let h_cm = *e.get(0x16)? as f32;
    let inches = if w_cm > 0.0 && h_cm > 0.0 {
        (w_cm * w_cm + h_cm * h_cm).sqrt() / 2.54
    } else {
        0.0
    };
    let mut model = String::new();
    for i in 0..4 {
        let off = 0x36 + i * 18;
        if off + 18 > e.len() {
            break;
        }
        // descriptor 标记 + 0xFC = 显示器名
        if e[off] == 0 && e[off + 1] == 0 && e[off + 3] == 0xFC {
            let raw: Vec<u8> = e[off + 5..off + 18]
                .iter()
                .copied()
                .filter(|b| (0x20..0x7F).contains(b))
                .collect();
            model = String::from_utf8_lossy(&raw)
                .trim_matches(|c: char| c == '\n' || c == ' ' || c == '\u{0}')
                .to_string();
        }
    }
    Some(MonitorInfo {
        pnp: pnp.to_string(),
        model,
        inches,
    })
}

// ---------------------------------------------------------------- 物理磁盘

/// `Services\disk\Enum` 的 0/1/2… 依次对应 `\\.\PhysicalDrive0/1/2…`
fn collect_phys() -> Vec<PhysDisk> {
    let mut out = Vec::new();
    let base = r"SYSTEM\CurrentControlSet\Services\disk\Enum";
    for i in 0..16u32 {
        let Some(inst) = reg_str(base, &i.to_string()) else {
            continue;
        };
        let name = reg_str(
            &format!(r"SYSTEM\CurrentControlSet\Enum\{inst}"),
            "FriendlyName",
        )
        .unwrap_or_else(|| friendly_from_instance(&inst));
        let gb = disk_length_gb(i);
        if gb > 0.0 {
            out.push(PhysDisk { name, gb });
        }
    }
    out
}

/// 从 `USBSTOR\DISK&VEN_PNY&PROD_LOVELY_ATTACHE&REV_PMAP\...` 这种人读不出来的
/// 实例路径里退回厂商标号（FriendlyName 缺失时的兜底）。
fn friendly_from_instance(inst: &str) -> String {
    let up = inst.to_ascii_uppercase();
    let ven = up.find("VEN_").map(|i| {
        let rest = &inst[i + 4..];
        rest.split('&').next().unwrap_or("").to_string()
    });
    let prod = up.find("PROD_").map(|i| {
        let rest = &inst[i + 5..];
        rest.split('&').next().unwrap_or("").to_string()
    });
    let join = |a: Option<String>, b: Option<String>| -> String {
        match (a, b) {
            (Some(a), Some(b)) => format!("{a} {b}"),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => String::new(),
        }
    };
    let s = join(ven, prod).replace('_', " ").trim().to_string();
    if s.is_empty() {
        inst.split('\\').next().unwrap_or("磁盘").to_string()
    } else {
        s
    }
}

/// 物理盘容量（10^9 计，与厂商标称一致）。打不开（无权限）返回 0。
///
/// 两个坑（都实测过）：
/// 1. **访问权限必须传 0**——传 `GENERIC_READ` 普通用户进程直接被拒（物理盘要
///    SeManageVolumePrivilege）。
/// 2. **不能用 `IOCTL_DISK_GET_LENGTH_INFO`**：它要 FILE_READ_ACCESS，0 权限下
///    返回 ERROR_ACCESS_DENIED(5)。`IOCTL_DISK_GET_DRIVE_GEOMETRY_EX` 是
///    FILE_ANY_ACCESS，0 权限就能过，结构是 `DISK_GEOMETRY`(24 字节) + `DiskSize`(i64)。
fn disk_length_gb(n: u32) -> f64 {
    const FILE_SHARE_READ: u32 = 0x1;
    const FILE_SHARE_WRITE: u32 = 0x2;
    const OPEN_EXISTING: u32 = 3;
    const IOCTL_DISK_GET_DRIVE_GEOMETRY_EX: u32 = 0x0007_00A0;
    let path = wide(&format!(r"\\.\PhysicalDrive{n}"));
    // SAFETY: `path` 是以 NUL 结尾的设备路径；`DeviceIoControl` 写入的是本地缓冲区，大小按结构体给出（见该函数注释）。
    unsafe {
        let h = CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if h.is_null() || h as isize == -1 {
            return 0.0;
        }
        let mut buf = [0u8; 256];
        let mut ret: u32 = 0;
        let ok = DeviceIoControl(
            h,
            IOCTL_DISK_GET_DRIVE_GEOMETRY_EX,
            std::ptr::null_mut(),
            0,
            buf.as_mut_ptr() as *mut c_void,
            buf.len() as u32,
            &mut ret,
            std::ptr::null_mut(),
        );
        CloseHandle(h);
        if ok == 0 || ret < 32 {
            return 0.0;
        }
        let mut len_bytes = [0u8; 8];
        len_bytes.copy_from_slice(&buf[24..32]);
        let len = i64::from_le_bytes(len_bytes);
        if len <= 0 { 0.0 } else { len as f64 / 1e9 }
    }
}

// ---------------------------------------------------------------- 声卡 / 网卡

/// 设备类下所有实例的 `DriverDesc`（去重、按 `skip` 过滤掉虚拟设备）。
fn class_devices(guid: &str, skip: &[&str]) -> Vec<String> {
    let base = format!(r"SYSTEM\CurrentControlSet\Control\Class\{{{guid}}}");
    let mut out: Vec<String> = Vec::new();
    for k in reg_subkeys(&base) {
        // 只认 0000/0001 这类纯数字实例键
        if !k.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let Some(desc) = reg_str(&format!(r"{base}\{k}"), "DriverDesc") else {
            continue;
        };
        if skip.iter().any(|s| desc.contains(s)) {
            continue;
        }
        if !out.iter().any(|d| d == &desc) {
            out.push(desc);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一张最小 SMBIOS 表：BIOS(0) + 主板(2) + 两根内存(17)
    fn sample() -> Vec<u8> {
        let mut t = Vec::new();
        // ---- Type 0：BIOS，字段 4 = 厂商字符串 1
        let mut s0 = vec![0u8, 24, 0, 0];
        s0.resize(24, 0);
        s0[4] = 1;
        t.extend(s0);
        t.extend(b"American Megatrends\x00\x00");

        // ---- Type 2：主板，4=厂商 1，5=型号 2
        let mut s2 = vec![2u8, 8, 0, 0];
        s2.resize(8, 0);
        s2[4] = 1;
        s2[5] = 2;
        t.extend(s2);
        t.extend(b"TianBei\x00MACO\x00\x00");

        // ---- Type 17：内存，size=8GB，type=0x22(DDR5)，speed=4800，slot=字符串 1
        let mut mk = |size_mb: u16, slot: &str| {
            let mut m = vec![17u8, 0x28, 0, 0];
            m.resize(0x28, 0);
            m[0x0C..0x0E].copy_from_slice(&size_mb.to_le_bytes());
            m[0x12] = 0x22;
            m[0x10] = 1;
            m[0x15..0x17].copy_from_slice(&4800u16.to_le_bytes());
            t.extend(m);
            t.extend(slot.as_bytes());
            t.extend(b"\x00\x00");
        };
        mk(8192, "DIMM 0");
        mk(8192, "DIMM 1");
        t
    }

    #[test]
    fn parse_smbios_reads_board_and_modules() {
        let (board, mods) = parse_smbios(&sample());
        assert_eq!(board.vendor, "TianBei");
        assert_eq!(board.model, "MACO");
        assert_eq!(board.bios, "American Megatrends");
        assert_eq!(mods.len(), 2);
        assert_eq!(mods[0].size_mb, 8192);
        assert_eq!(mods[0].kind, "DDR5");
        assert_eq!(mods[0].speed_mhz, 4800);
        assert_eq!(mods[0].slot, "DIMM 0");
        assert_eq!(mods[1].slot, "DIMM 1");
    }

    #[test]
    fn parse_smbios_skips_empty_slots() {
        // size = 0 表示空插槽，不该出现在清单里
        let mut t = Vec::new();
        let mut m = vec![17u8, 0x28, 0, 0];
        m.resize(0x28, 0);
        m[0x10] = 1;
        t.extend(m);
        t.extend(b"DIMM 2\x00\x00");
        let (_, mods) = parse_smbios(&t);
        assert!(mods.is_empty());
    }

    #[test]
    fn parse_edid_reads_name_and_size() {
        let mut e = vec![0u8; 128];
        e[..8].copy_from_slice(&[0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00]);
        e[0x15] = 34; // 34cm × 27cm ≈ 17 英寸（16:10）
        e[0x16] = 27;
        e[0x36] = 0;
        e[0x37] = 0;
        e[0x38] = 0;
        e[0x39] = 0xFC;
        e[0x3B..0x48].copy_from_slice(b"HSD0000\n     ");
        let m = parse_edid("HSD0000", &e).unwrap();
        assert_eq!(m.pnp, "HSD0000");
        assert_eq!(m.model, "HSD0000");
        // 对角 = sqrt(34² + 27²) = 43.4cm ≈ 17.1 英寸
        assert!((m.inches - 17.1).abs() < 0.3, "inches = {}", m.inches);
    }

    #[test]
    fn friendly_from_instance_falls_back_to_ven_prod() {
        let s = friendly_from_instance(
            r"USBSTOR\DISK&VEN_PNY&PROD_LOVELY_ATTACHE&REV_PMAP\070B0B0B0B0B0B0B0&0",
        );
        assert_eq!(s, "PNY LOVELY ATTACHE");
        // 什么都没有时退回总线名，不能是空串
        assert_eq!(friendly_from_instance(r"NVME\X\1"), "NVME");
    }

    /// 本机真实采集自查（`cargo test --release -- --ignored --nocapture` 手动跑）。
    /// 不放进常规测试：结果随机器变，断言不出稳定值。
    #[test]
    #[ignore]
    fn dump_real_snapshot() {
        let s = collect();
        println!("CPU     : {} / {} 线程", s.cpu.name, s.cpu.logical);
        println!("主板    : {} {}", s.board.vendor, s.board.model);
        println!("BIOS    : {}", s.board.bios);
        println!(
            "内存    : {:.1} GB（{} 根）",
            s.mem.total_mb as f64 / 1024.0,
            s.modules.len()
        );
        for m in &s.modules {
            println!(
                "          {} {} MB {} {}MHz",
                m.slot, m.size_mb, m.kind, m.speed_mhz
            );
        }
        println!("显卡    : {:?}", s.gpus);
        for m in &s.monitors {
            println!("显示器  : {} {} {:.1} 英寸", m.pnp, m.model, m.inches);
        }
        for d in &s.phys {
            println!("物理盘  : {} {:.0} GB", d.name, d.gb);
        }
        for d in &s.disks {
            println!(
                "分区    : {}: {:.1}/{:.1} GB",
                d.letter, d.free_gb, d.total_gb
            );
        }
        println!("声卡    : {:?}", s.sound);
        println!("网卡    : {:?}", s.net);
    }
}
