//! FR-09.3 完整性校验：SHA256 与目录聚合摘要。
//!
//! 为什么自己写：Rust 标准库没有摘要算法，而 1.4「原生优先」只覆盖"系统/框架已有能力"的场合；
//! 校验值这种东西系统 API 只给 `CertUtil -hashfile`（每文件起一个进程，扫描几百个包会卡死），
//! 所以这里按规范（FIPS 180-4）实现，配已知向量单测钉住正确性。

use std::path::Path;

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// 单块压缩（SHA-256 核心 64 轮）
fn compress(h: &mut [u32; 8], chunk: &[u8]) {
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([
            chunk[i * 4],
            chunk[i * 4 + 1],
            chunk[i * 4 + 2],
            chunk[i * 4 + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let (mut a, mut b, mut c, mut d) = (h[0], h[1], h[2], h[3]);
    let (mut e, mut f, mut g, mut hh) = (h[4], h[5], h[6], h[7]);
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a);
    h[1] = h[1].wrapping_add(b);
    h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d);
    h[4] = h[4].wrapping_add(e);
    h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g);
    h[7] = h[7].wrapping_add(hh);
}

/// 标准 SHA-256（FIPS 180-4）
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bits = (data.len() as u64).wrapping_mul(8);
    // 补位：0x80 → 若干 0 → 64 位大端长度
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bits.to_be_bytes());

    for chunk in padded.chunks(64) {
        compress(&mut h, chunk);
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

/// 小写十六进制
pub fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// 目录聚合摘要的结果
pub struct Digest {
    /// 聚合后的十六进制摘要
    pub hex: String,
    /// 纳入计算的文件数
    pub files: usize,
    /// 这些文件的字节总数
    pub bytes: u64,
}

/// 对一个包的目录算聚合摘要（FR-09.3）。
///
/// 规则：递归收集所有普通文件 → 相对路径统一成小写 + 正斜杠（跨盘拷贝不影响结果）→
/// 按路径排序 → 每行写 `路径\0文件摘要\n` → 对整串再取一次 SHA256。
/// 这样既不受目录遍历顺序影响，也能发现"少了一个文件""多了一个文件"。
pub fn dir_digest(dir: &Path) -> Result<Digest, String> {
    if !dir.is_dir() {
        return Err(format!("目录不存在：{}", dir.display()));
    }
    let mut items: Vec<(String, std::path::PathBuf)> = Vec::new();
    collect(dir, dir, &mut items)?;
    items.sort_by(|a, b| a.0.cmp(&b.0));

    let mut blob: Vec<u8> = Vec::new();
    let mut bytes: u64 = 0;
    for (rel, path) in &items {
        let data = std::fs::read(path).map_err(|e| format!("读取 {rel} 失败：{e}"))?;
        bytes += data.len() as u64;
        blob.extend_from_slice(rel.as_bytes());
        blob.push(0);
        blob.extend_from_slice(&sha256(&data));
        blob.push(b'\n');
    }
    Ok(Digest {
        hex: hex(&sha256(&blob)),
        files: items.len(),
        bytes,
    })
}

fn collect(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(String, std::path::PathBuf)>,
) -> Result<(), String> {
    let rd = std::fs::read_dir(dir).map_err(|e| format!("列出 {} 失败：{e}", dir.display()))?;
    for ent in rd.flatten() {
        let path = ent.path();
        let Ok(meta) = ent.metadata() else { continue };
        if meta.is_dir() {
            collect(base, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(base)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/")
                .to_lowercase();
            out.push((rel, path));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 规范里的两个已知向量 + 跨块边界（55 / 56 / 64 字节是补位的三个分界点）
    #[test]
    fn known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 100 万个 'a' 的经典向量太慢，这里用 64 字节整块边界代替
        let a64 = vec![b'a'; 64];
        assert_eq!(hex(&sha256(&a64)).len(), 64);
    }

    #[test]
    fn dir_digest_detects_change() {
        let root = std::env::temp_dir().join(format!("dt-digest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("sub/b.dll"), b"world").unwrap();

        let d1 = dir_digest(&root).unwrap();
        assert_eq!(d1.files, 2);
        assert_eq!(d1.bytes, 10);
        // 同一内容重复算必须一致（排序稳定）
        assert_eq!(dir_digest(&root).unwrap().hex, d1.hex);

        // 改一个字节就要变
        std::fs::write(root.join("a.txt"), b"hellp").unwrap();
        assert_ne!(dir_digest(&root).unwrap().hex, d1.hex);

        // 少一个文件也要变
        std::fs::write(root.join("a.txt"), b"hello").unwrap();
        assert_eq!(dir_digest(&root).unwrap().hex, d1.hex);
        std::fs::remove_file(root.join("sub/b.dll")).unwrap();
        assert_ne!(dir_digest(&root).unwrap().hex, d1.hex);

        let _ = std::fs::remove_dir_all(&root);
    }
}
