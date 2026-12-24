//! 极简 HTTPS 客户端：直接绑 WinHTTP（系统组件），不引 reqwest/rustls。
//!
//! 为什么不用 reqwest/ureq：会带进 TLS 栈 + tokio，单文件体积从 3.5 MB 涨到 7~9 MB，
//! 逼近 NFR-04 的 10 MB 上限；WinHTTP 是 Windows 自带，支持 TLS 1.2/1.3、系统证书库与
//! 系统代理设置（国内网络环境友好），零额外体积。
//!
//! 只实现本程序需要的：同步 GET / POST(JSON)，超时控制，读响应头与响应体。

use std::ffi::c_void;
use std::io::Seek;
use std::sync::atomic::{AtomicBool, Ordering};

/// v1.42：下载途中被"外部喊停"的两种情形。
///
/// 两者都只是**提前收尾**——已经写进文件的字节原封不动留在磁盘上，
/// 谁喊停谁自己决定是保留（暂停）还是删掉（取消）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// 暂停：分片保留，之后带 `Range` 接着写
    Pause,
    /// 取消：调用方随后会删文件
    Cancel,
    /// v1.45：这一路太慢，**换下一个镜像接着下**——分片同样保留，
    /// 但与"用户点暂停"要分开：调用方据此继续遍历候选，而不是停在原地。
    Switch,
}

/// v1.42 外部停机开关（暂停 / 取消）。
///
/// 之所以做成结构体而不是两个 `&AtomicBool` 参数：调用点大多是"只要其中一个"
/// （CLI、更新下载根本不需要暂停），`Halt::none()` 一句话就能表达"别管我"。
#[derive(Clone, Copy, Default)]
pub struct Halt<'a> {
    pause: Option<&'a AtomicBool>,
    cancel: Option<&'a AtomicBool>,
    /// v1.45：速度看门狗要求"换一路"，具体多快算慢由调用方判定
    switch: Option<&'a AtomicBool>,
}

impl<'a> Halt<'a> {
    /// 不关心停机信号（CLI、更新下载这类场景）
    pub fn none() -> Halt<'static> {
        Halt {
            pause: None,
            cancel: None,
            switch: None,
        }
    }

    pub fn new(pause: &'a AtomicBool, cancel: &'a AtomicBool) -> Halt<'a> {
        Halt {
            pause: Some(pause),
            cancel: Some(cancel),
            switch: None,
        }
    }

    /// v1.45：再挂一个"换镜像"开关。下载层只管停下来上报，换谁由 `fetch` 决定。
    pub fn with_switch(mut self, switch: &'a AtomicBool) -> Halt<'a> {
        self.switch = Some(switch);
        self
    }

    /// 现在该不该停？取消优先于暂停（取消等价于"别停了，赶紧退"）
    pub fn stop(&self) -> Option<Stop> {
        if self.cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Some(Stop::Cancel);
        }
        if self.pause.is_some_and(|p| p.load(Ordering::Relaxed)) {
            return Some(Stop::Pause);
        }
        if self.switch.is_some_and(|s| s.load(Ordering::Relaxed)) {
            return Some(Stop::Switch);
        }
        None
    }
}

/// 停机时 sink 里抛的哨兵错误；`exchange` 会原样把它带回来，由上层换成 `Download.stop`
const STOP_MARK: &str = "\u{1}udt-stop";

/// v1.62：接收超时上限（毫秒）。见 `exchange` 里的说明——它决定了"点取消"到
/// 下载线程真正停手之间最坏要等多久。
const RECV_TICK: u32 = 1_500;

type Handle = *mut c_void;

/// 访问类型：自动取系统代理（Win8.1+）
const ACCESS_TYPE_AUTOMATIC_PROXY: u32 = 4;
/// 走 TLS
const FLAG_SECURE: u32 = 0x0080_0000;
/// 查询状态码（配合 FLAG_NUMBER 直接读 DWORD）
const QUERY_STATUS_CODE: u32 = 19;
const QUERY_FLAG_NUMBER: u32 = 0x2000_0000;
/// 一次取回全部响应头（CRLF 分隔），自己解析 ETag / Content-Length
const QUERY_RAW_HEADERS_CRLF: u32 = 22;
/// WINHTTP_OPTION_REDIRECT_POLICY
const OPTION_REDIRECT_POLICY: u32 = 110;
/// v1.61：WINHTTP_OPTION_URL —— 自动跟随重定向后实际命中的地址
const OPTION_URL: u32 = 34;
/// v1.85：WINHTTP_OPTION_DECOMPRESSION —— 让 WinHTTP 自己解 gzip/deflate。
///
/// 国内链路上 `github.com` 的 release 页 155 KB、压完 30 KB，差 5 倍；
/// 反正 JSON/HTML 都要整份读进内存，解压交给系统比自带 inflate 省事也省体积。
const OPTION_DECOMPRESSION: u32 = 118;
/// WINHTTP_DECOMPRESSION_FLAG_GZIP | WINHTTP_DECOMPRESSION_FLAG_DEFLATE
///
/// 注意位值：GZIP 是 0x1、DEFLATE 是 0x2（v1.85 第一版按 0x4 写，服务器照发 gzip、
/// 系统却不给解，JSON 解析直接炸——`--gh-assets` 报 "expected value at line 1"）。
const DECOMPRESSION_ANY: u32 = 0x1 | 0x2;

/// v1.61：sink 返回它表示"我要的字节已经够了"，`exchange` 照常收尾并返回响应头。
///
/// 有了这条通道，`Range` 采样可以只读前 64 KB 就主动断开——服务器要是忽略了
/// `Range`（回 200 全量），也不会稀里糊涂把几十 MB 拖完。
pub const EARLY_STOP: &str = "__udt_early_stop__";

#[link(name = "winhttp")]
// SAFETY: winhttp 官方导出，签名照 windows.h。
unsafe extern "system" {
    fn WinHttpOpen(
        agent: *const u16,
        access_type: u32,
        proxy: *const u16,
        bypass: *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpConnect(session: Handle, server: *const u16, port: u16, reserved: u32) -> Handle;
    fn WinHttpOpenRequest(
        connect: Handle,
        verb: *const u16,
        object: *const u16,
        version: *const u16,
        referrer: *const u16,
        accept_types: *const *const u16,
        flags: u32,
    ) -> Handle;
    fn WinHttpSendRequest(
        request: Handle,
        headers: *const u16,
        headers_len: u32,
        optional: *const c_void,
        optional_len: u32,
        total_len: u32,
        context: usize,
    ) -> i32;
    fn WinHttpReceiveResponse(request: Handle, reserved: *mut c_void) -> i32;
    fn WinHttpQueryHeaders(
        request: Handle,
        info_level: u32,
        name: *const u16,
        buffer: *mut c_void,
        buffer_len: *mut u32,
        index: *mut u32,
    ) -> i32;
    fn WinHttpReadData(request: Handle, buffer: *mut c_void, to_read: u32, read: *mut u32) -> i32;
    fn WinHttpCloseHandle(handle: Handle) -> i32;
    fn WinHttpSetOption(handle: Handle, option: u32, buf: *mut c_void, len: u32) -> i32;
    fn WinHttpQueryOption(handle: Handle, option: u32, buf: *mut c_void, len: *mut u32) -> i32;
    fn WinHttpSetTimeouts(handle: Handle, resolve: i32, connect: i32, send: i32, recv: i32) -> i32;
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 解析出的 URL 片段
struct Target {
    secure: bool,
    host: String,
    port: u16,
    /// 含查询串的路径，如 `/a/b.json?ref=main`
    path: String,
}

fn parse_url(url: &str) -> Result<Target, String> {
    let (secure, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(format!("只支持 http/https：{url}"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse().map_err(|_| format!("端口非法：{p}"))?,
        ),
        None => (authority.to_string(), if secure { 443 } else { 80 }),
    };
    if host.is_empty() {
        return Err("URL 缺少主机名".to_string());
    }
    Ok(Target {
        secure,
        host,
        port,
        path: path.to_string(),
    })
}

/// HTTP 响应
pub struct Response {
    pub status: u32,
    pub headers: String,
    pub body: Vec<u8>,
}

impl Response {
    /// 取响应头（大小写不敏感），没有则 None
    pub fn header(&self, name: &str) -> Option<String> {
        let want = name.to_ascii_lowercase();
        for line in self.headers.split("\r\n") {
            if let Some((k, v)) = line.split_once(':')
                && k.trim().to_ascii_lowercase() == want
            {
                return Some(v.trim().to_string());
            }
        }
        None
    }
}

/// 把 WinHTTP 的 Win32 错误码翻成人话（常见几项给提示，其余原样带码）
fn err_text(prefix: &str, e: std::io::Error) -> String {
    let code = e.raw_os_error().unwrap_or(0);
    if code == 0 {
        return format!("{prefix}：WinHTTP 未给出错误码（多为连接被拒或网络不可达）");
    }
    let hint = match code {
        12007 => "，域名解析失败",
        12029 => "，无法连接（网络不通 / 端口未监听 / 被防火墙拦截）",
        12002 => "，请求超时",
        12017 | 12018 => "，连接被中断",
        12175 | 12157 => "，TLS/证书校验失败",
        12152 => "，服务器返回无效响应",
        _ => "",
    };
    format!("{prefix}（WinHTTP {code}{hint}）")
}

/// v1.61：取这次请求**最终落到的 URL**（自动跟随重定向之后的地址）。
///
/// 用途：`xxx/latest.zip` 这类地址常常 302 到带版本号的文件名，重定向目标本身就是
/// 最便宜的"上游发新版了"信号，而且零额外流量——请求反正已经发过一次了。
fn query_final_url(req: Handle) -> Option<String> {
    let mut len: u32 = 0;
    // SAFETY: 两段式调用第一步：句柄来自 `WinHttpOpenRequest` 的成功返回，`null` 缓冲区 + `&mut len` 是标准写法。
    unsafe {
        WinHttpQueryOption(req, OPTION_URL, std::ptr::null_mut(), &mut len);
    }
    if len < 4 {
        return None;
    }
    let mut buf = vec![0u16; (len as usize / 2) + 2];
    let mut got = (buf.len() * 2) as u32;
    let ok =
        // SAFETY: `buf` 是按上一步 `len` 分配的本地缓冲区、`got` 为其字节数；句柄同上。
        unsafe { WinHttpQueryOption(req, OPTION_URL, buf.as_mut_ptr() as *mut c_void, &mut got) };
    if ok == 0 {
        return None;
    }
    let used = (got as usize / 2).min(buf.len());
    let end = buf.iter().position(|&c| c == 0).unwrap_or(used);
    let s = String::from_utf16_lossy(&buf[..end]);
    if s.is_empty() { None } else { Some(s) }
}

/// 同步 GET。`headers` 形如 `[("Accept", "..."), ("Authorization", "Bearer x")]`
pub fn get(url: &str, headers: &[(&str, &str)], timeout_ms: u32) -> Result<Response, String> {
    request("GET", url, headers, None, timeout_ms)
}

/// 同步 HEAD：只要响应头，不拉响应体。
///
/// 用途是 FR-08.11 的直链更新探测——判断"上游那个 zip/exe 有没有变"，
/// 靠 `ETag` / `Last-Modified` / `Content-Length` 就够，没必要把几 MB 拖下来。
pub fn head(url: &str, headers: &[(&str, &str)], timeout_ms: u32) -> Result<Response, String> {
    request("HEAD", url, headers, None, timeout_ms)
}

/// v1.85：元信息请求——短连接预算 + 自动 gzip。
///
/// 与 [`get`] 的区别只在超时切分与解压：`get` 是"用户主动发起的一次网络动作"，
/// 愿意等；这里是"更新检查顺手打的一枪"，一个死域名不该占住 20 秒。
pub fn get_meta(url: &str, headers: &[(&str, &str)], timeout_ms: u32) -> Result<Response, String> {
    let mut body_out: Vec<u8> = Vec::new();
    let mut sink = |_s: u32, c: &[u8]| -> Result<(), String> {
        body_out.extend_from_slice(c);
        Ok(())
    };
    let (status, headers_str) = exchange(
        "GET",
        url,
        headers,
        None,
        Timing::meta(timeout_ms),
        MAX_JSON,
        &mut sink,
    )?;
    drop(sink);
    Ok(Response {
        status,
        headers: headers_str,
        body: body_out,
    })
}

/// v1.61：只取响应体**开头最多 `limit` 字节**就主动断开。
///
/// 给直链更新判定做首尾采样用：`Range: bytes=0-65535` 正常只回 64 KB；
/// 万一服务器忽略 `Range` 回 200 全量，这里读满 `limit` 就断，最多多花一个
/// 64 KB 读块，绝不会把几十 MB 的包拖下来。
///
/// 返回 `(状态码, 响应头, 已读字节)`；状态码由调用方判断 206 / 200。
pub fn get_prefix(
    url: &str,
    headers: &[(&str, &str)],
    limit: usize,
    timeout_ms: u32,
) -> Result<(u32, String, Vec<u8>), String> {
    let mut buf: Vec<u8> = Vec::with_capacity(limit.min(1 << 20));
    let mut sink = |_s: u32, c: &[u8]| -> Result<(), String> {
        let room = limit.saturating_sub(buf.len());
        if room == 0 {
            return Err(EARLY_STOP.to_string());
        }
        buf.extend_from_slice(&c[..c.len().min(room)]);
        if buf.len() >= limit {
            return Err(EARLY_STOP.to_string());
        }
        Ok(())
    };
    let (status, hs) = exchange(
        "GET",
        url,
        headers,
        None,
        Timing::all(timeout_ms),
        MAX_JSON,
        &mut sink,
    )?;
    drop(sink);
    Ok((status, hs, buf))
}

/// 一次测速探测的结果。
///
/// v1.63：给"下载前并行测速选镜像"用。只关心**攒够样本的平均速度**，
/// 不关心拿到的是哪一段字节——反正样本直接丢弃，不落盘。
#[derive(Clone, Copy)]
pub struct Probe {
    /// 从发起请求到攒够样本的毫秒数（含 DNS、连接、TLS 握手、首字节与传输）
    pub ms: u32,
    /// 样本字节数
    pub bytes: u64,
}

impl Probe {
    /// 折算成 B/s。毫秒精度足够排序，不必上 nanoseconds。
    pub fn bps(&self) -> f64 {
        self.bytes as f64 * 1000.0 / self.ms.max(1) as f64
    }
}

/// 单次探测的样本上限：半个读块。
///
/// v1.63 定在 32 KB：够拉开"613 KB/s vs 11 KB/s"的量级差，又不至于在慢链路上
/// 久等（34 KB/s 时约 0.9 s；64 KB 就要 1.9 s，光测速比下载还慢）。
pub const PROBE_BYTES: usize = 32 * 1024;

/// 轻量测速：取响应体开头最多 [`PROBE_BYTES`] 就主动断开，返回耗时与字节数。
///
/// 不设 `Range` 头——有些镜像对 `Range` 支持不稳（返回 200 全量或 416），
/// 靠"读够就断"控制流量更可靠：任何服务器都只会多送一个读块。
///
/// 非 2xx 一律当"这路不通"返回 `Err`，调用方排序时把它垫到后面。
pub fn probe(url: &str, headers: &[(&str, &str)], timeout_ms: u32) -> Result<Probe, String> {
    let t0 = std::time::Instant::now();
    let mut got: u64 = 0;
    let mut sink = |_s: u32, c: &[u8]| -> Result<(), String> {
        got += c.len() as u64;
        if got >= PROBE_BYTES as u64 {
            return Err(EARLY_STOP.to_string());
        }
        Ok(())
    };
    let r = exchange(
        "GET",
        url,
        headers,
        None,
        Timing::dl(timeout_ms),
        MAX_JSON,
        &mut sink,
    );
    drop(sink);
    let ms = t0.elapsed().as_millis().max(1) as u32;
    match r {
        // 小文件读到底也是成功（样本就是整份文件）
        Ok((status, _)) if (200..=299).contains(&status) => Ok(Probe {
            ms,
            bytes: got.max(1),
        }),
        // `exchange` 把 `EARLY_STOP` 也归到 Ok，这里只剩真错误
        Ok((status, _)) => Err(format!("HTTP {status}")),
        Err(e) => Err(e),
    }
}

/// 同步 POST（JSON body）。M3 不需要，留给后续 T3/T4（GitHub API 写入、上报）
#[allow(dead_code)]
pub fn post_json(
    url: &str,
    body: &str,
    headers: &[(&str, &str)],
    timeout_ms: u32,
) -> Result<Response, String> {
    request(
        "POST",
        url,
        headers,
        Some(body.as_bytes().to_vec()),
        timeout_ms,
    )
}

/// 响应体消费端：拿到状态码和一块数据。返回 Err 会中断整个请求。
type Sink<'a> = &'a mut dyn FnMut(u32, &[u8]) -> Result<(), String>;

/// 一次 HTTP 交换的公共实现：请求头拼装、句柄生命周期、响应体逐块交给 `sink`。
///
/// `sink` 让"读进内存"（JSON 源）与"流式落盘"（下载几十 MB 的 release 资产）共用同一份代码，
/// 避免为下载再抄一遍 100 行 WinHTTP 样板。`max_bytes` 是防呆上限，超了直接报错。
///
/// v1.39：`sink` 多带一个状态码——续传要按 206 / 200 决定"接着写"还是"从头写"，
/// 而状态码只有在响应头拿到之后才知道，所以必须一起交下去。
/// 一次请求的两个超时。
///
/// v1.62 拆开：`total` 是原来的总超时，`recv` 只管"等下一块数据"。
/// 下载要把 `recv` 压到 [`RECV_TICK`]，这样读循环每 1.5 s 就会回到上层
/// 检查停机开关（点"取消"立刻生效）；普通 API 请求两个值相同，行为照旧。
#[derive(Clone, Copy)]
struct Timing {
    total: u32,
    recv: u32,
    /// v1.85：DNS + TCP + TLS 的预算。以前四段超时都等于 `total`（20 s），
    /// 国内一个被墙/被 DNS 污染的域名会把整条候选链拖成 20 s × N；
    /// 现在连接段单独压到 3.5 s，死路快速失败。
    connect: u32,
    /// v1.85：要不要让 WinHTTP 解 gzip/deflate（只给 JSON/HTML 用，下载绝不开）
    decode: bool,
}

impl Timing {
    /// 普通请求：接收超时 = 总超时。
    fn all(ms: u32) -> Timing {
        Timing {
            total: ms,
            recv: ms,
            connect: ms,
            decode: false,
        }
    }

    /// v1.85：元信息请求（HTML / JSON）——短连接预算 + 自动解压。
    fn meta(ms: u32) -> Timing {
        Timing {
            total: ms,
            recv: ms,
            connect: ms.min(3_500),
            decode: true,
        }
    }

    /// 边下边写盘：接收超时切成小 tick。
    fn dl(ms: u32) -> Timing {
        Timing {
            total: ms,
            recv: ms.min(RECV_TICK),
            connect: ms,
            decode: false,
        }
    }
}

fn exchange(
    verb: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
    tm: Timing,
    max_bytes: u64,
    sink: Sink<'_>,
) -> Result<(u32, String), String> {
    let t = parse_url(url)?;
    let agent = wide("UDiskTools/0.1 (+https://github.com/xpilotcn/UDiskTools)");
    let verb_w = wide(verb);
    let path_w = wide(&t.path);
    let host_w = wide(&t.host);

    // 请求头拼成 CRLF 串；带 body 时必须显式给 Content-Length
    let mut hdr = String::new();
    for (k, v) in headers {
        hdr.push_str(k);
        hdr.push_str(": ");
        hdr.push_str(v);
        hdr.push_str("\r\n");
    }
    if let Some(b) = &body
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("content-length"))
    {
        hdr.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    let hdr_w = wide(&hdr);

    // v1.85：`decode` 模式自动带 `Accept-Encoding`（调用方显式给了就不重复加）
    let mut hdr2 = hdr.clone();
    if tm.decode
        && !headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
    {
        hdr2.push_str("Accept-Encoding: gzip, deflate\r\n");
    }
    let hdr_w = if hdr2.len() == hdr.len() {
        hdr_w
    } else {
        wide(&hdr2)
    };
    let hdr = hdr2;

    // SAFETY: 这一段创建的句柄/缓冲区都在本函数内逐一关闭（见后面的 `WinHttpCloseHandle`），指针只在本调用期间交给系统。
    unsafe {
        let session = WinHttpOpen(
            agent.as_ptr(),
            ACCESS_TYPE_AUTOMATIC_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        );
        if session.is_null() {
            return Err("WinHttpOpen 失败".to_string());
        }
        // v1.62：接收超时按 `tm.recv` 单独设（下载给 1.5 s），其余超时照旧。
        //
        // 原来四个超时都用同一个值（下载时 12–60 s），于是用户点了"取消"之后，
        // 线程正阻塞在 `WinHttpReadData` 上时最长要等十几秒才轮到 sink 检查停机开关——
        // 体感就是"点了没反应，隔几秒才停"。接收超时压到 1.5 s 后，读循环至少每 1.5 s
        // 返回一次（正常下载有数据时不会触发超时，因为超时计的是"等下一块数据"的空闲时间），
        // 取消/暂停最迟一个 tick 就生效。
        let _ = WinHttpSetTimeouts(
            session,
            tm.connect as i32,
            tm.connect as i32,
            tm.total as i32,
            tm.recv as i32,
        );

        let connect = WinHttpConnect(session, host_w.as_ptr(), t.port, 0);
        if connect.is_null() {
            let e = std::io::Error::last_os_error();
            WinHttpCloseHandle(session);
            return Err(err_text(&format!("连接 {}:{} 失败", t.host, t.port), e));
        }

        let flags = if t.secure { FLAG_SECURE } else { 0 };
        let req = WinHttpOpenRequest(
            connect,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            flags,
        );
        if req.is_null() {
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err("WinHttpOpenRequest 失败".to_string());
        }

        // 允许自动跟随重定向（最多 10 跳）。
        // GitHub 的 browser_download_url 会 302 到 objects.githubusercontent.com，
        // WinHTTP 默认策略是 DISALLOWED，不设这一项真实下载会拿到空的 302 响应体。
        // 跨主机跳转时 WinHTTP 会自己丢掉 Authorization 头，不会把 PAT 泄露给 CDN。
        let policy: u32 = 2; // WINHTTP_OPTION_REDIRECT_POLICY_ALWAYS
        let _ = WinHttpSetOption(
            req,
            OPTION_REDIRECT_POLICY,
            &policy as *const u32 as *mut c_void,
            4,
        );

        // v1.85：让系统解压（前提是上面带了 `Accept-Encoding`；下载不开，免得字节数与
        // `Content-Length` 对不上，把体积预检和续传判断带偏）
        if tm.decode {
            let flags: u32 = DECOMPRESSION_ANY;
            let _ = WinHttpSetOption(
                req,
                OPTION_DECOMPRESSION,
                &flags as *const u32 as *mut c_void,
                4,
            );
        }

        let (opt_ptr, opt_len, total_len) = match &body {
            Some(b) => (b.as_ptr() as *const c_void, b.len() as u32, b.len() as u32),
            None => (std::ptr::null(), 0, 0),
        };
        let hdr_len = if hdr.is_empty() {
            0
        } else {
            // 不含结尾 NUL
            (hdr_w.len() - 1) as u32
        };

        let sent = WinHttpSendRequest(
            req,
            if hdr.is_empty() {
                std::ptr::null()
            } else {
                hdr_w.as_ptr()
            },
            hdr_len,
            opt_ptr,
            opt_len,
            total_len,
            0,
        );
        if sent == 0 {
            // 必须先取错误码再关句柄：CloseHandle 会把 last error 清零
            let e = std::io::Error::last_os_error();
            WinHttpCloseHandle(req);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err(err_text("发送请求失败", e));
        }

        if WinHttpReceiveResponse(req, std::ptr::null_mut()) == 0 {
            let e = std::io::Error::last_os_error();
            WinHttpCloseHandle(req);
            WinHttpCloseHandle(connect);
            WinHttpCloseHandle(session);
            return Err(err_text("等待响应失败", e));
        }

        // 状态码
        let mut status: u32 = 0;
        let mut len = std::mem::size_of::<u32>() as u32;
        let ok = WinHttpQueryHeaders(
            req,
            QUERY_STATUS_CODE | QUERY_FLAG_NUMBER,
            std::ptr::null(),
            &mut status as *mut u32 as *mut c_void,
            &mut len,
            std::ptr::null_mut(),
        );
        if ok == 0 {
            status = 0;
        }

        // 全部响应头（两次调用：一次探长度）
        let mut hlen: u32 = 0;
        WinHttpQueryHeaders(
            req,
            QUERY_RAW_HEADERS_CRLF,
            std::ptr::null(),
            std::ptr::null_mut(),
            &mut hlen,
            std::ptr::null_mut(),
        );
        let mut headers_str = String::new();
        if hlen > 2 {
            let mut buf = vec![0u16; (hlen as usize / 2) + 2];
            let mut got = (buf.len() * 2) as u32;
            if WinHttpQueryHeaders(
                req,
                QUERY_RAW_HEADERS_CRLF,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut c_void,
                &mut got,
                std::ptr::null_mut(),
            ) != 0
            {
                let used = (got as usize / 2).min(buf.len());
                let end = buf.iter().position(|&c| c == 0).unwrap_or(used);
                headers_str = String::from_utf16_lossy(&buf[..end]);
            }
        }

        // v1.61：把"最终落到的地址"塞成伪头，供直链更新判定从重定向目标里取版本号
        // （`/latest.zip` → `/LANDrop-2.2.1-win.zip` 这类站点，看到地址就知道版本变了）
        if let Some(u) = query_final_url(req) {
            headers_str.push_str("X-UDT-Final-Url: ");
            headers_str.push_str(&u);
            headers_str.push_str("\r\n");
        }

        // 响应体：流式读取，逐块交给 sink（上限防呆见 max_bytes）
        let mut chunk = vec![0u8; 64 * 1024];
        let mut total: u64 = 0;
        loop {
            let mut read: u32 = 0;
            if WinHttpReadData(
                req,
                chunk.as_mut_ptr() as *mut c_void,
                chunk.len() as u32,
                &mut read,
            ) == 0
            {
                let e = std::io::Error::last_os_error();
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err(err_text("读取响应失败", e));
            }
            if read == 0 {
                break;
            }
            total += read as u64;
            if total > max_bytes {
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                return Err(format!(
                    "响应体超过上限（{:.1} MB > {:.1} MB）",
                    total as f64 / 1048576.0,
                    max_bytes as f64 / 1048576.0
                ));
            }
            if let Err(e) = sink(status, &chunk[..read as usize]) {
                // v1.61：sink 主动喊停（"我要的字节够了"）不算失败——照常交回响应头，
                // 调用方要的采样数据已经在自己的缓冲里
                let early = e == EARLY_STOP;
                WinHttpCloseHandle(req);
                WinHttpCloseHandle(connect);
                WinHttpCloseHandle(session);
                if early {
                    return Ok((status, headers_str));
                }
                return Err(e);
            }
        }

        WinHttpCloseHandle(req);
        WinHttpCloseHandle(connect);
        WinHttpCloseHandle(session);

        Ok((status, headers_str))
    }
}

/// 响应体上限：源文件 / API 响应这类小 JSON，32 MB 足够防呆
const MAX_JSON: u64 = 32 * 1024 * 1024;

fn request(
    verb: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
    timeout_ms: u32,
) -> Result<Response, String> {
    let mut body_out: Vec<u8> = Vec::new();
    let mut sink = |_s: u32, c: &[u8]| -> Result<(), String> {
        body_out.extend_from_slice(c);
        Ok(())
    };
    let (status, headers_str) = exchange(
        verb,
        url,
        headers,
        body,
        Timing::all(timeout_ms),
        MAX_JSON,
        &mut sink,
    )?;
    drop(sink);
    Ok(Response {
        status,
        headers: headers_str,
        body: body_out,
    })
}

/// 下载结果
pub struct Download {
    pub status: u32,
    /// 下载结束后**文件里的总字节数**（续传时含上次已下的部分）
    pub bytes: u64,
    /// 服务端接受了 `Range`（206）并接着上次写，而不是从 0 重来
    pub resumed: bool,
    /// v1.42：半路被暂停 / 取消（`status` 此时是 0，文件里是停手那一刻的长度）
    pub stop: Option<Stop>,
}

impl Download {
    /// 有没有被外部喊停（暂停 / 取消都算"没下完但也不算失败"）
    pub fn stopped(&self) -> bool {
        self.stop.is_some()
    }
}

/// 同步 GET 并流式写入文件（用于 release 资产这类几十 MB 的二进制）。
///
/// 非 2xx 时**不删除**文件，由调用方判断后清理，便于把错误体打出来诊断。
/// 只在不需要进度时用；要进度走 [`get_to_file_progress`]。
#[allow(dead_code)]
pub fn get_to_file(
    url: &str,
    headers: &[(&str, &str)],
    dest: &std::path::Path,
    max_bytes: u64,
    timeout_ms: u32,
) -> Result<Download, String> {
    get_to_file_progress(url, headers, dest, max_bytes, timeout_ms, &mut |_| {})
}

/// 同 [`get_to_file`]，但每写一块就回调**累计已写入字节数**。
///
/// 用途是状态栏的下载进度条：几十 MB 的 release 资产要能实时看到走了多少，
/// 而不是等整个请求结束才知道。回调跑在下载线程上，必须够便宜（只记账 + 存原子量）。
pub fn get_to_file_progress(
    url: &str,
    headers: &[(&str, &str)],
    dest: &std::path::Path,
    max_bytes: u64,
    timeout_ms: u32,
    progress: &mut dyn FnMut(u64),
) -> Result<Download, String> {
    get_to_file_progress_from(
        url,
        headers,
        dest,
        max_bytes,
        timeout_ms,
        Halt::none(),
        0,
        progress,
    )
}

/// v1.39 断点续传的核心：`resume_from > 0` 时带 `Range: bytes=N-` 请求，
/// 服务端回 206 就**追加写**已有分片；万一服务端不认 Range 回了 200，
/// 先把文件截回 0 再整份重写（结果照样正确，只是白下了一遍）。
///
/// `resume_from` 只是"我以为已经有多少"，真实起点以磁盘上文件长度为准
/// （上次断电时文件可能比记录短），两者取实际文件长度，避免凭空跳过一段数据。
// 参数是"一次下载的完整描述"（地址/头/落地/上限/超时/停机开关/起点/回调），
// 拆成结构体反而让每个调用点都要多写一行字面量，这里保留平铺写法。
#[allow(clippy::too_many_arguments)]
pub fn get_to_file_progress_from(
    url: &str,
    headers: &[(&str, &str)],
    dest: &std::path::Path,
    max_bytes: u64,
    timeout_ms: u32,
    halt: Halt<'_>,
    resume_from: u64,
    progress: &mut dyn FnMut(u64),
) -> Result<Download, String> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    // 已有分片长度：`resume_from` 写了多少就以磁盘为准，没写就当 0（覆盖下载）
    let have = if resume_from > 0 {
        std::fs::metadata(dest).map(|m| m.len()).unwrap_or(0)
    } else {
        0
    };
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dest)
        .map_err(|e| format!("打开下载文件失败：{e}"))?;
    if have > 0 {
        // 追加写：指针放到末尾。不用 `.append(true)`——那种句柄在 Windows 上
        // 只有 FILE_APPEND_DATA，`set_len`（服务端不认 Range 时要截回 0）会被拒。
        f.seek(std::io::SeekFrom::End(0))
            .map_err(|e| format!("定位下载文件末尾失败：{e}"))?;
    } else {
        f.set_len(0).map_err(|e| format!("清空下载文件失败：{e}"))?;
    }

    // 带头（Range 只在有分片时加，且连同 HTTP 缓存一起绕过：
    // 中间代理缓存一个 200 的完整响应会让续传退化成重下，加 `no-cache` 更稳）
    let mut hdrs: Vec<(&str, &str)> = headers.to_vec();
    let range;
    if have > 0 {
        range = format!("bytes={have}-");
        hdrs.push(("Range", &range));
        hdrs.push(("Cache-Control", "no-cache"));
    }

    let mut bytes: u64 = have;
    let mut resumed = false;
    let mut started = false;
    let mut sink = |status: u32, c: &[u8]| -> Result<(), String> {
        use std::io::Write;
        // v1.42：每个数据块之前看一眼停机开关。块大小 64 KB，最迟一块就停手，
        // 用户点"暂停"不会有"卡住半天没反应"的体感
        if halt.stop().is_some() {
            return Err(STOP_MARK.to_string());
        }
        if !started {
            started = true;
            if bytes > 0 && status != 206 {
                // 服务端忽略了 Range（部分镜像/CDN 会这样）：截回 0，从头写
                f.set_len(0).map_err(|e| format!("重置下载文件失败：{e}"))?;
                f.seek(std::io::SeekFrom::Start(0))
                    .map_err(|e| format!("定位下载文件开头失败：{e}"))?;
                bytes = 0;
            }
            resumed = status == 206 && have > 0;
        }
        f.write_all(c)
            .map_err(|e| format!("写入下载文件失败：{e}"))?;
        bytes += c.len() as u64;
        progress(bytes);
        Ok(())
    };
    let r = exchange(
        "GET",
        url,
        &hdrs,
        None,
        Timing::dl(timeout_ms),
        max_bytes,
        &mut sink,
    );
    drop(sink);
    let (status, _h) = match r {
        Ok(v) => v,
        // 停机哨兵：不是错误——把已写下的字节刷盘，当成"下到这儿先停"
        Err(e) if e == STOP_MARK => {
            f.sync_all().map_err(|e| format!("同步下载文件失败：{e}"))?;
            return Ok(Download {
                status: 0,
                bytes,
                resumed,
                stop: halt.stop().or(Some(Stop::Pause)),
            });
        }
        Err(e) => return Err(e),
    };
    f.sync_all().map_err(|e| format!("同步下载文件失败：{e}"))?;
    Ok(Download {
        status,
        bytes,
        resumed,
        stop: None,
    })
}

/// 服务端不认 Range 时的哨兵：分片下载据此整体回退，绝不把全量写进某个分片。
pub const NO_RANGE: &str = "服务端不支持分段";

/// v1.65 分片下载：只取 `[start, end]`（含两端）这一段，写进一个**全新**的临时文件。
///
/// 与 [`get_to_file_progress_from`] 的区别是 Range **闭合**（`bytes=a-b`），
/// 而且服务端必须回 206；回 200（不认 Range 的镜像/CDN）直接返回 [`NO_RANGE`]，
/// 由上层整体放弃分片退回单连接——宁可慢，也不能拼出一份错位的文件。
///
/// 返回这一段实际落盘的字节数，由调用方核对是否等于段长（不等就是坏段）。
#[allow(clippy::too_many_arguments)]
pub fn get_range_to_file(
    url: &str,
    headers: &[(&str, &str)],
    dest: &std::path::Path,
    start: u64,
    end: u64,
    timeout_ms: u32,
    halt: Halt<'_>,
    progress: &mut dyn FnMut(u64),
) -> Result<u64, String> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("创建下载目录失败：{e}"))?;
    }
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(dest)
        .map_err(|e| format!("打开分片文件失败：{e}"))?;

    let mut hdrs: Vec<(&str, &str)> = headers.to_vec();
    let range = format!("bytes={start}-{end}");
    hdrs.push(("Range", &range));
    hdrs.push(("Cache-Control", "no-cache"));

    let mut bytes: u64 = 0;
    let mut started = false;
    let mut sink = |status: u32, c: &[u8]| -> Result<(), String> {
        use std::io::Write;
        if halt.stop().is_some() {
            return Err(STOP_MARK.to_string());
        }
        if !started {
            started = true;
            if status != 206 {
                return Err(NO_RANGE.to_string());
            }
        }
        f.write_all(c).map_err(|e| format!("写入分片失败：{e}"))?;
        bytes += c.len() as u64;
        progress(bytes);
        Ok(())
    };
    let want = end.saturating_sub(start) + 1;
    let r = exchange(
        "GET",
        url,
        &hdrs,
        None,
        Timing::dl(timeout_ms),
        // 防呆：比段长多给 64 KB 余量，多出来的一律当异常
        want + 64 * 1024,
        &mut sink,
    );
    drop(sink);
    match r {
        Ok((status, _)) if (200..=299).contains(&status) => {
            f.sync_all().map_err(|e| format!("同步分片失败：{e}"))?;
            Ok(bytes)
        }
        // 停机哨兵：不是错误，上层看 halt 状态收尾
        Err(e) if e == STOP_MARK => {
            let _ = f.sync_all();
            Err(STOP_MARK.to_string())
        }
        Err(e) => Err(e),
        Ok((status, _)) => Err(format!("分片请求失败：HTTP {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    /// 极简本地 HTTP 服务：按 `honor_range` 决定认不认 `Range`，只服务一次请求。
    /// 返回 (base_url, 收到的 Range 头)
    fn serve_once(
        body: Vec<u8>,
        honor_range: bool,
    ) -> (String, std::sync::mpsc::Receiver<Option<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").expect("绑定端口");
        let addr = l.local_addr().expect("取地址");
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut s, _) = l.accept().expect("accept");
            s.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .ok();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            // 只读到请求头结束（\r\n\r\n）
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match s.read(&mut tmp) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => buf.extend_from_slice(&tmp[..n]),
                }
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let range = head.lines().find_map(|l| {
                l.split_once(':').and_then(|(k, v)| {
                    k.eq_ignore_ascii_case("range")
                        .then(|| v.trim().to_string())
                })
            });
            let _ = tx.send(range.clone());

            let start = match (&range, honor_range) {
                (Some(r), true) => r
                    .trim_start_matches("bytes=")
                    .split('-')
                    .next()
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(0),
                _ => 0,
            };
            let part = &body[start.min(body.len())..];
            let (code, total) = if start > 0 && honor_range {
                (
                    "206 Partial Content",
                    format!(
                        "Content-Range: bytes {start}-{}/{}\r\n",
                        body.len() - 1,
                        body.len()
                    ),
                )
            } else {
                ("200 OK", String::new())
            };
            let resp = format!(
                "HTTP/1.1 {code}\r\nContent-Length: {}\r\n{total}Connection: close\r\n\r\n",
                part.len()
            );
            let _ = s.write_all(resp.as_bytes());
            let _ = s.write_all(part);
            let _ = s.flush();
        });
        (format!("http://{}", addr), rx)
    }

    fn payload() -> Vec<u8> {
        (0..300_000u32).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn resume_appends_when_server_honors_range() {
        let body = payload();
        let (url, range_rx) = serve_once(body.clone(), true);
        let dir = std::env::temp_dir().join(format!("udt-net-resume-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("a.bin");
        let part = &body[..100_000];
        std::fs::write(&dest, part).expect("写分片");

        let mut seen: u64 = 0;
        let d = get_to_file_progress_from(
            &url,
            &[],
            &dest,
            8 << 20,
            5_000,
            Halt::none(),
            100_000,
            &mut |n| seen = n,
        )
        .expect("续传成功");

        assert!(d.resumed, "服务端应返回 206");
        assert_eq!(d.status, 206);
        assert_eq!(d.bytes as usize, body.len(), "文件总长应等于完整载荷");
        assert_eq!(
            std::fs::read(&dest).expect("读回"),
            body,
            "内容必须与完整载荷一致"
        );
        assert_eq!(seen as usize, body.len(), "进度回调的终值应是总长");
        assert_eq!(
            range_rx.recv().ok().flatten().as_deref(),
            Some("bytes=100000-"),
            "必须带 Range 头"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_from_zero_when_server_ignores_range() {
        let body = payload();
        let (url, _rx) = serve_once(body.clone(), false);
        let dir = std::env::temp_dir().join(format!("udt-net-norange-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("b.bin");
        std::fs::write(&dest, &body[..100_000]).expect("写分片");

        let d = get_to_file_progress_from(
            &url,
            &[],
            &dest,
            8 << 20,
            5_000,
            Halt::none(),
            100_000,
            &mut |_| {},
        )
        .expect("应退化成整份重下");

        assert!(!d.resumed, "服务端没给 206，不能宣称续传");
        assert_eq!(d.status, 200);
        assert_eq!(d.bytes as usize, body.len());
        assert_eq!(std::fs::read(&dest).expect("读回"), body);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v1.42：暂停后**不删分片**，返回的字节数就是停手那一刻的长度
    #[test]
    fn pause_keeps_partial_file() {
        let body = payload();
        let (url, _rx) = serve_once(body.clone(), false);
        let dir = std::env::temp_dir().join(format!("udt-net-pause-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dest = dir.join("c.bin");
        let pause = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let pause_w = &pause;
        let mut seen: u64 = 0;
        let d = get_to_file_progress_from(
            &url,
            &[],
            &dest,
            8 << 20,
            5_000,
            Halt::new(&pause, &cancel),
            0,
            &mut |n| {
                seen = n;
                // 收到第一块就"用户点了暂停"
                pause_w.store(true, Ordering::Relaxed);
            },
        )
        .expect("暂停不是错误");

        assert_eq!(d.stop, Some(Stop::Pause), "应标记为暂停");
        assert!(dest.exists(), "暂停后分片必须还在");
        let left = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
        assert!(left > 0 && left < body.len() as u64, "分片应是半截：{left}");
        assert_eq!(left, seen, "返回的字节数与进度回调的终值一致");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
