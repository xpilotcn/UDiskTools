//! FR-03.6：拼音首字母搜索。
//!
//! 不引第三方拼音库（会带进几十 MB 词表）。做法是拿系统的 GBK 码页把汉字转成双字节，
//! 再用 GB2312 **一级汉字按拼音排序**这个性质查区段——一级汉字（0xB0A1..0xD7F9）
//! 每个拼音字母只对应一个连续区间，23 个边界就能定位首字母，表总共几十字节。
//!
//! 二级汉字（0xD8..）按部首排序，推不出拼音，返回 `None`（不参与首字母匹配，
//! 这部分字仍能靠正常的中文子串搜索命中）。

/// GB2312 一级汉字各首字母的起始字节（含），顺序即字母表顺序（无 i / u / v）。
const BOUNDS: [(u8, u8, char); 23] = [
    (0xB0, 0xA1, 'a'), // 啊
    (0xB0, 0xC5, 'b'), // 芭
    (0xB2, 0xC1, 'c'), // 擦
    (0xB4, 0xEE, 'd'), // 搭
    (0xB6, 0xEA, 'e'), // 蛾
    (0xB7, 0xA2, 'f'), // 发
    (0xB8, 0xC1, 'g'), // 噶
    (0xB9, 0xFE, 'h'), // 哈
    (0xBB, 0xF7, 'j'), // 击
    (0xBF, 0xA6, 'k'), // 喀
    (0xC0, 0xAC, 'l'), // 垃
    (0xC2, 0xE8, 'm'), // 妈
    (0xC4, 0xC3, 'n'), // 拿
    (0xC5, 0xB6, 'o'), // 哦
    (0xC5, 0xBE, 'p'), // 啪
    (0xC6, 0xDA, 'q'), // 期
    (0xC8, 0xBB, 'r'), // 然
    (0xC8, 0xF6, 's'), // 撒
    (0xCB, 0xFA, 't'), // 塌
    (0xCD, 0xDA, 'w'), // 挖
    (0xCE, 0xF4, 'x'), // 昔
    (0xD1, 0xB9, 'y'), // 压
    (0xD4, 0xD1, 'z'), // 匝
];

/// 一级汉字区间的上界（含）
const TOP: (u8, u8) = (0xD7, 0xF9);

#[link(name = "kernel32")]
// SAFETY: kernel32 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn WideCharToMultiByte(
        code_page: u32,
        dw_flags: u32,
        lp_wide_char_str: *const u16,
        cch_wide_char: i32,
        lp_multi_byte_str: *mut u8,
        cb_multi_byte: i32,
        lp_default_char: *const u8,
        lp_used_default_char: *mut i32,
    ) -> i32;
}

/// 汉字 → GBK 双字节（非汉字或非 GBK 字符返回 None）
fn gbk_bytes(ch: char) -> Option<(u8, u8)> {
    let mut wide = [0u16; 2];
    let n = ch.encode_utf16(&mut wide).len();
    let mut out = [0u8; 4];
    // SAFETY: `wide` 是本地 `[u16;2]`、`n` 是其有效长度；`out` 是本地 4 字节缓冲，GBK 双字节够用。
    let got = unsafe {
        WideCharToMultiByte(
            936, // CP_GBK
            0,
            wide.as_ptr(),
            n as i32,
            out.as_mut_ptr(),
            out.len() as i32,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if got == 2 {
        Some((out[0], out[1]))
    } else {
        None
    }
}

/// 单个汉字的拼音首字母
pub fn first_letter(ch: char) -> Option<char> {
    let (b1, b2) = gbk_bytes(ch)?;
    if b1 < BOUNDS[0].0 || (b1, b2) > TOP {
        return None;
    }
    let mut hit = None;
    for &(h, l, c) in &BOUNDS {
        if (b1, b2) >= (h, l) {
            hit = Some(c);
        } else {
            break;
        }
    }
    hit
}

/// 一段文本的拼音首字母串：汉字取首字母，ASCII 字母转小写保留，其余字符跳过。
///
/// 中文名 "网络工具" → "wlgj"，英文名 "LightC" → "lightc"，混排也能对上。
pub fn initials(s: &str) -> String {
    let mut out = String::with_capacity(s.chars().count());
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.extend(ch.to_lowercase());
        } else if ch.is_alphabetic()
            && let Some(c) = first_letter(ch)
        {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_chars_map_to_expected_letter() {
        // 每个字母挑一个常用字，边界表错了这里会立刻炸
        let cases = [
            ("安", 'a'),
            ("白", 'b'),
            ("长", 'c'),
            ("大", 'd'),
            ("二", 'e'),
            ("发", 'f'),
            ("工", 'g'),
            ("和", 'h'),
            ("几", 'j'),
            ("开", 'k'),
            ("来", 'l'),
            ("美", 'm'),
            ("你", 'n'),
            ("哦", 'o'),
            ("朋", 'p'),
            ("去", 'q'),
            ("人", 'r'),
            ("三", 's'),
            ("他", 't'),
            ("网", 'w'),
            ("西", 'x'),
            ("有", 'y'),
            ("在", 'z'),
        ];
        for (ch, want) in cases {
            let got = first_letter(ch.chars().next().unwrap());
            assert_eq!(got, Some(want), "{ch} 的首字母应为 {want}");
        }
    }

    #[test]
    fn initials_of_mixed_text() {
        assert_eq!(initials("网络工具"), "wlgj");
        assert_eq!(initials("LightC"), "lightc");
        assert_eq!(initials("Arke 优化"), "arkeyh");
        // 空格与标点丢掉，数字保留
        assert_eq!(initials("7-Zip"), "7zip");
    }
}
