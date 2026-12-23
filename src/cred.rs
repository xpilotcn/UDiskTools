//! 凭据存储：用 Windows DPAPI（`CryptProtectData`）加密，绑定当前用户。
//!
//! 见需求 FR-13.14：GitHub PAT 不得明文写盘、不得出现在日志与界面回显中。
//! 密文存 `data/credentials.bin`；换一台电脑或换用户都解不开，正合需求
//! （U 盘丢了也读不出 token）。

use std::ffi::c_void;

#[repr(C)]
struct DataBlob {
    cb_data: u32,
    pb_data: *mut u8,
}

#[link(name = "crypt32")]
// SAFETY: crypt32 官方导出（DPAPI），签名照 windows.h。
unsafe extern "system" {
    fn CryptProtectData(
        data_in: *const DataBlob,
        desc: *const u16,
        entropy: *const DataBlob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;
    fn CryptUnprotectData(
        data_in: *const DataBlob,
        desc: *mut *mut u16,
        entropy: *const DataBlob,
        reserved: *mut c_void,
        prompt: *mut c_void,
        flags: u32,
        data_out: *mut DataBlob,
    ) -> i32;
}

#[link(name = "kernel32")]
// SAFETY: kernel32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

fn blob_of(bytes: &[u8]) -> DataBlob {
    DataBlob {
        cb_data: bytes.len() as u32,
        pb_data: bytes.as_ptr() as *mut u8,
    }
}

fn take_blob(b: DataBlob) -> Vec<u8> {
    if b.pb_data.is_null() || b.cb_data == 0 {
        return Vec::new();
    }
    // SAFETY: `pb_data` 指向 DPAPI 用 `LocalAlloc` 分配的缓冲区、`cb_data` 是其字节数；判空已在前一行完成。
    let out = unsafe { std::slice::from_raw_parts(b.pb_data, b.cb_data as usize).to_vec() };
    // SAFETY: 同一块 `LocalAlloc` 缓冲区只在这里释放一次，随后不再使用。
    unsafe {
        LocalFree(b.pb_data as *mut c_void);
    }
    out
}

/// 明文 → DPAPI 密文
pub fn protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    let desc: Vec<u16> = "UDiskTools credential"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let input = blob_of(plain);
    let mut out = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    // SAFETY: 输入借用本地 `&[u8]`，出参是本地 `DataBlob`，缓冲区由系统分配、由 `take_blob` 释放。
    let ok = unsafe {
        CryptProtectData(
            &input,
            desc.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            &mut out,
        )
    };
    if ok == 0 {
        return Err(format!(
            "CryptProtectData 失败（{}）",
            std::io::Error::last_os_error()
        ));
    }
    Ok(take_blob(out))
}

/// DPAPI 密文 → 明文
pub fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    let input = blob_of(cipher);
    let mut out = DataBlob {
        cb_data: 0,
        pb_data: std::ptr::null_mut(),
    };
    // SAFETY: 输入 blob 借用本地 `&[u8]`，出参是本地 `DataBlob`，缓冲区由系统分配、由 `take_blob` 释放。
    let ok = unsafe {
        CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            &mut out,
        )
    };
    if ok == 0 {
        return Err("CryptUnprotectData 失败（密文不属于当前用户，或文件被破坏）".to_string());
    }
    Ok(take_blob(out))
}

/// 保存 token（UTF-8）到 data/credentials.bin
pub fn save_token(root: &std::path::Path, token: &str) -> Result<(), String> {
    let dir = root.join("data");
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建 data 目录失败：{e}"))?;
    let cipher = protect(token.trim().as_bytes())?;
    let tmp = dir.join("credentials.bin.tmp");
    std::fs::write(&tmp, &cipher).map_err(|e| format!("写 credentials.bin.tmp 失败：{e}"))?;
    std::fs::rename(&tmp, dir.join("credentials.bin"))
        .map_err(|e| format!("替换 credentials.bin 失败：{e}"))?;
    Ok(())
}

/// 读取 token；没有或解不开都返回 None（不阻塞使用）
pub fn load_token(root: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(root.join("data").join("credentials.bin")).ok()?;
    let plain = unprotect(&bytes).ok()?;
    let s = String::from_utf8(plain).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

/// 是否已保存过凭据（只看文件存在，不解密）
pub fn has_token(root: &std::path::Path) -> bool {
    root.join("data").join("credentials.bin").exists()
}

/// 删除凭据（FR-13.14 的"清除凭据"）
pub fn clear_token(root: &std::path::Path) -> std::io::Result<()> {
    let p = root.join("data").join("credentials.bin");
    if p.exists() {
        std::fs::remove_file(p)
    } else {
        Ok(())
    }
}

/// 界面展示用：只露头尾几位，中间打码（日志/界面都走这个）
pub fn mask(token: &str) -> String {
    let n = token.chars().count();
    if n <= 10 {
        return "****".to_string();
    }
    let head: String = token.chars().take(4).collect();
    let tail: String = token.chars().skip(n - 4).collect();
    format!("{head}…{tail}（{n} 字符）")
}
