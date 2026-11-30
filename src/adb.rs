//! adb 相关逻辑（从原 adb_core 精简搬入，单 crate 自包含，无 FFI）。

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const DEFAULT_HOST: &str = "127.0.0.1";
pub const DEFAULT_PORT: u16 = 5037;

#[derive(Debug)]
pub enum AdbError {
    Connect(String),
    Io(String),
    Protocol(String),
    ServerFail(String),
}

impl std::fmt::Display for AdbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdbError::Connect(m) => write!(f, "连接失败: {m}"),
            AdbError::Io(m) => write!(f, "IO 错误: {m}"),
            AdbError::Protocol(m) => write!(f, "协议错误: {m}"),
            AdbError::ServerFail(m) => write!(f, "adb 报错: {m}"),
        }
    }
}

fn connect(host: &str, port: u16) -> Result<TcpStream, AdbError> {
    let s = TcpStream::connect((host, port)).map_err(|e| AdbError::Connect(e.to_string()))?;
    s.set_nodelay(true).ok();
    Ok(s)
}

fn send_req<W: Write>(w: &mut W, payload: &str) -> Result<(), AdbError> {
    let head = format!("{:04x}", payload.len());
    w.write_all(head.as_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;
    w.write_all(payload.as_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;
    w.flush().map_err(|e| AdbError::Io(e.to_string()))?;
    Ok(())
}

fn read_exact<S: Read>(s: &mut S, n: usize) -> Result<Vec<u8>, AdbError> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf).map_err(|e| AdbError::Io(e.to_string()))?;
    Ok(buf)
}

fn expect_okay<S: Read>(s: &mut S) -> Result<(), AdbError> {
    let st = read_exact(s, 4)?;
    match &st[..] {
        b"OKAY" => Ok(()),
        b"FAIL" => {
            let len = read_exact(s, 4)?;
            let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap_or("0"), 16)
                .unwrap_or(0);
            let reason = read_exact(s, n).unwrap_or_default();
            Err(AdbError::ServerFail(String::from_utf8_lossy(&reason).into_owned()))
        }
        _ => Err(AdbError::Protocol(format!("非法状态: {st:?}"))),
    }
}

fn read_len_prefixed<S: Read>(s: &mut S) -> Result<String, AdbError> {
    let len = read_exact(s, 4)?;
    let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap_or("0"), 16)
        .map_err(|_| AdbError::Protocol("长度字段非法".into()))?;
    let body = read_exact(s, n)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

pub fn is_server_up(host: &str, port: u16) -> bool {
    TcpStream::connect_timeout(
        &format!("{host}:{port}").parse().unwrap(),
        Duration::from_millis(300),
    )
    .is_ok()
}

pub fn host_devices(host: &str, port: u16) -> Result<Vec<(String, String)>, AdbError> {
    let mut s = connect(host, port)?;
    send_req(&mut s, "host:devices")?;
    expect_okay(&mut s)?;
    let text = read_len_prefixed(&mut s)?;
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut it = line.split_whitespace();
        if let (Some(serial), Some(state)) = (it.next(), it.next()) {
            out.push((serial.to_string(), state.to_string()));
        }
    }
    Ok(out)
}

pub fn shell_run(serial: &str, cmd: &str) -> Result<String, AdbError> {
    shell_cmd(serial, cmd, DEFAULT_HOST, DEFAULT_PORT)
}

/// 把一行命令按 shell 规则切成参数（支持单/双引号、反斜杠转义空格）。
fn split_command_line(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut cur = String::new();
    let mut chars = cmd.chars().peekable();
    let mut quote: Option<char> = None;
    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if c == '\\' && (q == '"') {
                    // 双引号内反斜杠仅对特殊字符转义，这里简化：转义下一个字符
                    if let Some(&next) = chars.peek() {
                        if next == '"' || next == '\\' {
                            if let Some(n) = chars.next() {
                                cur.push(n);
                            }
                            continue;
                        }
                    }
                    cur.push(c);
                } else {
                    cur.push(c);
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else if c == '\\' {
                    // 引号外反斜杠转义下一个字符（含空格）
                    if let Some(&next) = chars.peek() {
                        if next.is_whitespace() || next == '\\' || next == '"' || next == '\'' {
                            if let Some(n) = chars.next() {
                                cur.push(n);
                            }
                            continue;
                        }
                    }
                    cur.push(c);
                } else if c.is_whitespace() {
                    if !cur.is_empty() {
                        args.push(std::mem::take(&mut cur));
                    }
                } else {
                    cur.push(c);
                }
            }
        }
    }
    if !cur.is_empty() {
        args.push(cur);
    }
    args
}

/// 直接调用 adb 二进制执行 `adb -s <serial> <cmd...>`，
/// 不往前面拼 `shell`，完全交给用户自由输入（如 `shell ls /data`、`devices`、
/// `install app.apk`、`logcat -d` 等）。返回合并后的 stdout/stderr。
pub fn run_device_command(serial: &str, cmd: &str) -> Result<String, AdbError> {
    let mut full: Vec<String> = Vec::new();
    full.push("-s".to_string());
    full.push(serial.to_string());
    full.extend(split_command_line(cmd));
    let refs: Vec<&str> = full.iter().map(|s| s.as_str()).collect();
    host_run(&refs)
}

/// 执行任意 `adb <args>` 命令（不经 shell: 协议，直接调 adb 可执行文件），
/// 返回合并后的标准输出与标准错误。适合需要完整 adb 能力的场景，
/// 如 install / pull / push / logcat -d / am start 等。
pub fn host_run(args: &[&str]) -> Result<String, AdbError> {
    use std::process::Command;
    let adb_exe = adb_path();
    let out = Command::new(&adb_exe)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| AdbError::Io(format!("执行 adb 失败: {e}（adb 是否在 PATH 中？）")))?;
    let mut text = String::new();
    if !out.stdout.is_empty() {
        text.push_str(&String::from_utf8_lossy(&out.stdout));
    }
    if !out.stderr.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    if !out.status.success() && text.trim().is_empty() {
        text = format!("adb 退出码: {:?}", out.status.code());
    }
    Ok(text)
}

fn shell_cmd(serial: &str, cmd: &str, host: &str, port: u16) -> Result<String, AdbError> {
    let mut s = connect(host, port)?;
    send_req(&mut s, &format!("host:transport:{serial}"))?;
    expect_okay(&mut s)?;
    send_req(&mut s, &format!("shell:{cmd}"))?;
    expect_okay(&mut s)?;
    Ok(read_to_end_lossy(&mut s))
}

fn read_to_end_lossy<S: Read>(s: &mut S) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn getprop(serial: &str, key: &str) -> String {
    match shell_cmd(serial, &format!("getprop {key}"), DEFAULT_HOST, DEFAULT_PORT) {
        Ok(v) => v.trim().to_string(),
        Err(_) => String::new(),
    }
}

/// 在一次 shell 会话里批量读取多个 prop，避免每个键都新建一条 TCP 连接。
/// 用 `\x1f`（单元分隔符）作为分隔，逐行输出 `值`，顺序与 keys 对应。
fn getprops_batch(serial: &str, keys: &[&str]) -> Vec<String> {
    if keys.is_empty() {
        return Vec::new();
    }
    // 拼一条命令：getprop k1; echo <sep>; getprop k2; echo <sep>; ...
    const SEP: &str = "__ANDKIT_SEP__";
    let mut cmd = String::new();
    for (i, k) in keys.iter().enumerate() {
        if i > 0 {
            cmd.push_str("; echo '");
            cmd.push_str(SEP);
            cmd.push_str("'; ");
        }
        cmd.push_str("getprop ");
        cmd.push_str(k);
    }
    let raw = match shell_cmd(serial, &cmd, DEFAULT_HOST, DEFAULT_PORT) {
        Ok(v) => v,
        Err(_) => return vec![String::new(); keys.len()],
    };
    let parts: Vec<String> = raw.split(SEP).map(|s| s.trim().to_string()).collect();
    // 对齐数量：不足补空，多余截断
    let mut out = vec![String::new(); keys.len()];
    for (i, slot) in out.iter_mut().enumerate() {
        if let Some(p) = parts.get(i) {
            *slot = p.clone();
        }
    }
    out
}

#[derive(Debug, Default, Clone)]
pub struct DeviceInfo {
    pub model: String,
    pub brand: String,
    pub device: String,
    pub product: String,
    pub android_version: String,
    pub sdk: String,
    pub abi: String,
    pub resolution: String,
    pub density: String,
    pub hostname: String,
}

pub fn device_info(serial: &str) -> DeviceInfo {
    const KEYS: &[&str] = &[
        "ro.product.model",
        "ro.product.brand",
        "ro.product.device",
        "ro.product.name",
        "ro.build.version.release",
        "ro.build.version.sdk",
        "ro.product.cpu.abi",
        "ro.sf.lcd_density",
        "net.hostname",
    ];
    let v = getprops_batch(serial, KEYS);
    // 顺序与 KEYS 对应；用辅助闭包安全取值，避免下标越界
    let get = |i: usize| v.get(i).cloned().unwrap_or_default();
    DeviceInfo {
        model: get(0),
        brand: get(1),
        device: get(2),
        product: get(3),
        android_version: get(4),
        sdk: get(5),
        abi: get(6),
        resolution: read_resolution(serial),
        density: get(7),
        hostname: get(8),
    }
}

/// 读取屏幕分辨率。ro.sf.width/height 在绝大多数真机上并不存在，
/// 权威做法是 `wm size`：优先取 Override size（用户改过的逻辑分辨率），
/// 否则取 Physical size；都失败再用 dumpsys 兜底。
fn read_resolution(serial: &str) -> String {
    // 1) wm size
    if let Ok(out) = shell_cmd(serial, "wm size", DEFAULT_HOST, DEFAULT_PORT) {
        // 形如：
        //   Physical size: 1080x2400
        //   Override size: 1080x2160   （可选）
        let mut physical = None;
        let mut override_size = None;
        for line in out.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("Physical size:") {
                physical = Some(rest.trim().to_string());
            } else if let Some(rest) = t.strip_prefix("Override size:") {
                override_size = Some(rest.trim().to_string());
            }
        }
        // 优先返回用户实际生效的 Override，否则 Physical
        if let Some(o) = override_size.filter(|s| !s.is_empty()) {
            return normalize_resolution(&o);
        }
        if let Some(p) = physical.filter(|s| !s.is_empty()) {
            return normalize_resolution(&p);
        }
    }

    // 2) dumpsys window displays 兜底：init=1080x1920 / cur=1080x1920
    if let Ok(out) = shell_cmd(serial, "dumpsys window displays", DEFAULT_HOST, DEFAULT_PORT) {
        for line in out.lines() {
            if let Some(idx) = line.find("init=") {
                let seg = &line[idx + "init=".len()..];
                let token = seg.split(|c: char| c == ' ' || c == ',' || c == '}').next().unwrap_or("");
                if token.contains('x') {
                    return normalize_resolution(token);
                }
            }
        }
    }

    String::new()
}

/// 把 "1080x2400" 统一成 "1080 x 2400"（兼容全角 x / X）
fn normalize_resolution(s: &str) -> String {
    let s = s.trim();
    let cleaned: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    let parts: Vec<&str> = cleaned.split(|c| c == 'x' || c == 'X').collect();
    if parts.len() == 2 && !parts[0].is_empty() && !parts[1].is_empty() {
        format!("{} x {}", parts[0], parts[1])
    } else {
        s.to_string()
    }
}

// ========== sync push ==========

fn write_sync_header<W: Write>(w: &mut W, id: &[u8; 4], len: u32) -> Result<(), AdbError> {
    w.write_all(id).map_err(|e| AdbError::Io(e.to_string()))?;
    w.write_all(&len.to_le_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;
    Ok(())
}

pub fn push_file(
    serial: &str,
    local_path: &str,
    remote_path: &str,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), AdbError> {
    use std::io::Read as _;

    let mut file = std::fs::File::open(local_path)
        .map_err(|e| AdbError::Io(format!("读取文件失败: {e}")))?;
    let total = file
        .metadata()
        .map_err(|e| AdbError::Io(format!("读取文件信息失败: {e}")))?
        .len();

    let mut s = connect(DEFAULT_HOST, DEFAULT_PORT)?;
    send_req(&mut s, &format!("host:transport:{serial}"))?;
    expect_okay(&mut s)?;
    send_req(&mut s, "sync:")?;
    expect_okay(&mut s)?;

    let send_payload = format!("{remote_path},33206");
    write_sync_header(&mut s, b"SEND", send_payload.len() as u32)?;
    s.write_all(send_payload.as_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;

    // 流式读取并分块发送，避免把整个 APK 一次性载入内存
    const CHUNK: usize = 64 * 1024;
    let mut buf = vec![0u8; CHUNK];
    let mut sent: u64 = 0;
    loop {
        let n = file.read(&mut buf).map_err(|e| AdbError::Io(e.to_string()))?;
        if n == 0 {
            break;
        }
        write_sync_header(&mut s, b"DATA", n as u32)?;
        s.write_all(&buf[..n]).map_err(|e| AdbError::Io(e.to_string()))?;
        sent += n as u64;
        progress(sent, total);
    }

    write_sync_header(&mut s, b"DONE", 0)?;

    let mut resp = [0u8; 4];
    s.read_exact(&mut resp).map_err(|e| AdbError::Io(e.to_string()))?;
    if &resp != b"OKAY" {
        return Err(AdbError::Protocol(format!(
            "push 失败，响应: {:?}",
            String::from_utf8_lossy(&resp)
        )));
    }
    Ok(())
}

// ========== 安装 ==========

pub fn install_apk(
    serial: &str,
    apk_path: &str,
    mut progress: impl FnMut(&str, Option<f64>),
) -> Result<String, String> {
    let remote_path = "/data/local/tmp/andkit_install.apk";

    progress("正在发送安装包", Some(0.0));
    push_file(serial, apk_path, remote_path, |sent, total| {
        let pct = if total > 0 { sent as f64 / total as f64 * 100.0 } else { 0.0 };
        progress("正在发送安装包", Some(pct));
    })
    .map_err(|e| format!("推送失败: {e}"))?;

    progress("正在安装中…", None);
    let result = shell_cmd(
        serial,
        &format!("pm install -r {remote_path}"),
        DEFAULT_HOST,
        DEFAULT_PORT,
    )
    .map_err(|e| format!("安装命令失败: {e}"))?;

    let _ = shell_cmd(serial, &format!("rm -f {remote_path}"), DEFAULT_HOST, DEFAULT_PORT);

    let trimmed = result.trim();
    if trimmed.contains("Success") {
        Ok("安装成功".to_string())
    } else if let Some(idx) = trimmed.find("INSTALL_FAILED_") {
        let err = &trimmed[idx..];
        let err = err.split(|c: char| c == ']' || c == ' ').next().unwrap_or(err);
        Ok(format!("安装失败: {}", translate_install_error(err)))
    } else if trimmed.contains("Failure") {
        Ok(format!("安装失败: {trimmed}"))
    } else {
        Ok(format!("安装完成: {trimmed}"))
    }
}

fn translate_install_error(code: &str) -> &'static str {
    match code {
        "INSTALL_FAILED_INSUFFICIENT_STORAGE" => "设备存储空间不足",
        "INSTALL_FAILED_OLDER_SDK" => "设备 Android 版本低于 APK 要求",
        "INSTALL_FAILED_UPDATE_INCOMPATIBLE" => "新旧 APK 签名冲突，需先卸载旧版",
        "INSTALL_FAILED_NO_MATCHING_ABIS" => "APK 缺少设备所需的 CPU 架构库",
        "INSTALL_FAILED_VERSION_DOWNGRADE" => "设备上已安装更高版本",
        "INSTALL_FAILED_ALREADY_EXISTS" => "应用已存在",
        "INSTALL_FAILED_INVALID_APK" => "APK 文件无效或已损坏",
        _ => "未知错误（可查看设备日志了解详情）",
    }
}

// ========== 无线配对 / 连接 / 断开 ==========

/// 配对无线调试设备。直接传配对码，避免交互模式。
pub fn pair_device(addr: &str, code: &str) -> Result<String, String> {
    let adb = adb_path();
    let output = Command::new(&adb)
        .args(["pair", addr, code])
        .output()
        .map_err(|e| format!("启动 adb pair 失败: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined = format!("{stdout}{stderr}");

    if output.status.success() && combined.contains("Successfully paired") {
        Ok(combined)
    } else {
        Err(combined)
    }
}

/// 通过 5037 协议连接无线设备。addr 格式为 "ip:port"。
pub fn host_connect(addr: &str) -> Result<String, AdbError> {
    let mut s = connect(DEFAULT_HOST, DEFAULT_PORT)?;
    send_req(&mut s, &format!("host:connect:{addr}"))?;
    expect_okay(&mut s)?;
    read_len_prefixed(&mut s)
}

/// 通过 5037 协议断开无线设备。
pub fn host_disconnect(addr: &str) -> Result<String, AdbError> {
    let mut s = connect(DEFAULT_HOST, DEFAULT_PORT)?;
    send_req(&mut s, &format!("host:disconnect:{addr}"))?;
    expect_okay(&mut s)?;
    read_len_prefixed(&mut s)
}

/// 判断 serial 是否像无线设备（ip:port 格式）。
pub fn is_wireless_serial(serial: &str) -> bool {
    serial.contains(':') && !serial.starts_with("emulator-")
}

// ========== adb 路径 / 终端 ==========

pub fn adb_path() -> String {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(windows)]
            let cand = dir.join("adb.exe");
            #[cfg(not(windows))]
            let cand = dir.join("adb");
            if cand.is_file() {
                return cand.to_string_lossy().into_owned();
            }
        }
    }
    if let Some(p) = which("adb") {
        return p.to_string_lossy().into_owned();
    }
    "adb".to_string()
}

pub fn adb_is_from_system() -> bool {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            #[cfg(windows)]
            let cand = dir.join("adb.exe");
            #[cfg(not(windows))]
            let cand = dir.join("adb");
            if cand.is_file() {
                return false;
            }
        }
    }
    which("adb").is_some()
}

fn bundled_adb_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.to_path_buf();
    #[cfg(windows)]
    let cand = dir.join("adb.exe");
    #[cfg(not(windows))]
    let cand = dir.join("adb");
    if cand.is_file() {
        Some(dir)
    } else {
        None
    }
}

pub fn open_adb_terminal() -> Result<(), String> {
    let adb_dir = bundled_adb_dir();
    open_terminal_interactive(adb_dir.as_deref())
}

// ========== 二次 fork + pause：单条命令 / 交互式命令 ==========
//
// 目标：无论单条还是交互式，都直接调用 adb 二进制、不往前面拼 `shell`，
// 并且用“二次 fork”确保 adb 退出后输出仍可见：
//   第一次：GUI 打开一个新终端，在其中启动本程序自身并带 `__pause_run` 参数——
//           这个自身进程就是“拥有 pause 功能的简单程序”。
//   第二次：该 pause 程序再 fork/exec 真正的 adb 二进制（继承终端 stdio）。
//   adb 退出后，pause 程序 pause 住等待回车，窗口不关闭，输出得以保留。
// “直接打开手机终端”功能不走这条路，不 pause（见 open_adb_terminal）。

/// 对单个参数做 POSIX shell 转义，便于拼进 `sh -c` 的命令串。
fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars().all(|c| {
            c.is_ascii_alphanumeric()
                || matches!(c, '-' | '_' | '.' | '/' | ':' | '=' | '@' | '+')
        })
    {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// 拼出 pause-wrapper 命令串：`<andkit_exe> __pause_run <adb> <args...>`。
#[cfg(windows)]
fn ps_quote(s: &str) -> String {
    "'" + &s.replace('\'', "''") + "'"
}

fn pause_runner_command(adb: &str, args: &[String]) -> Result<String, String> {
    let exe = std::env::current_exe()
        .map_err(|e| format!("获取当前程序路径失败: {e}"))?;
    #[cfg(windows)]
    {
        // PowerShell：用调用运算符 & 执行，参数按 PowerShell 单引号规则转义
        let mut parts = Vec::with_capacity(args.len() + 2);
        parts.push(ps_quote(&exe.to_string_lossy()));
        parts.push("__pause_run".to_string());
        parts.push(ps_quote(adb));
        for a in args {
            parts.push(ps_quote(a));
        }
        Ok(format!("& {}", parts.join(" ")))
    }
    #[cfg(not(windows))]
    {
        let mut parts = Vec::with_capacity(args.len() + 2);
        parts.push(shell_quote(&exe.to_string_lossy()));
        parts.push("__pause_run".to_string());
        parts.push(shell_quote(adb));
        for a in args {
            parts.push(shell_quote(a));
        }
        Ok(parts.join(" "))
    }
}

/// 单条命令：在新终端里执行 `adb -s <serial> <cmd...>`，adb 退出后 pause 保留输出。
pub fn run_command_paused(serial: &str, cmd: &str) -> Result<(), String> {
    let adb = adb_path();
    let mut args = vec!["-s".to_string(), serial.to_string()];
    args.extend(split_command_line(cmd));
    if args.len() <= 2 {
        return Err("请输入要执行的 adb 命令".into());
    }
    let runner = pause_runner_command(&adb, &args)?;
    let adb_dir = bundled_adb_dir();
    open_terminal_run(adb_dir.as_deref(), &runner)
}

/// 判断是否为「无需指定设备」的 host 级服务，并返回对应的协议 payload。
/// 参照 adb client 的分发：这些命令由 adb server 自己处理，走 `host:...`，不经设备 transport。
fn host_service_payload(args: &[String]) -> Option<String> {
    let cmd = args.first()?.as_str();
    match cmd {
        // 设备枚举 / server 管理
        "devices" => Some("host:devices".into()),
        "version" => Some("host:version".into()),
        "kill-server" => Some("host:kill-server".into()),
        "start-server" => Some("host:start-server".into()),
        "transport-any" => Some("host:transport-any".into()),
        // 无线连接：`adb connect HOST[:PORT]`
        "connect" => args.get(1).map(|a| format!("host:connect:{a}")),
        "disconnect" => {
            let addr = args.get(1).map(|s| s.as_str()).unwrap_or("");
            Some(format!("host:disconnect:{addr}"))
        }
        _ => None,
    }
}

/// 单条命令（内置文本框用）：真正的非交互式——直接走 adb host server 协议（TCP 5037），
/// 不开新窗口、不要 pty、不 spawn adb 二进制。
/// - host 级服务（devices / version / connect / disconnect ...）走 `host:...`；
/// - 设备级命令先 `host:transport:<serial>` 再发 `shell:...`（默认）或 `exec:...`（`adb exec` 原始流）；
///   不自动补 `shell`，输入 `shell ls /data`、`logcat -d`、`exec cmd` 都按原文处理。
/// 回传 stdout/stderr 合并文本，供界面展示。
pub fn run_command_captured(serial: &str, cmd: &str) -> Result<String, String> {
    let args = split_command_line(cmd);
    if args.is_empty() {
        return Err("请输入要执行的 adb 命令".into());
    }

    // 1) host 级服务：直接问 server，不经设备
    if let Some(payload) = host_service_payload(&args) {
        let mut s = connect(DEFAULT_HOST, DEFAULT_PORT).map_err(|e| e.to_string())?;
        send_req(&mut s, &payload).map_err(|e| e.to_string())?;
        expect_okay(&mut s).map_err(|e| e.to_string())?;
        let out = read_len_prefixed(&mut s).unwrap_or_default();
        return Ok(if out.trim().is_empty() { "(无输出)".into() } else { out });
    }

    // 2) 设备级命令：切到设备 transport 后再发 shell:/exec:
    let payload = match args[0].as_str() {
        "shell" => {
            if args.len() < 2 {
                return Err("shell 后请填写要执行的命令".into());
            }
            format!("shell:{}", args[1..].join(" "))
        }
        "exec" => {
            if args.len() < 2 {
                return Err("exec 后请填写要执行的命令".into());
            }
            format!("exec:{}", args[1..].join(" "))
        }
        // 未显式写 shell/exec 时，默认当作设备上的 shell 命令
        _ => format!("shell:{}", args.join(" ")),
    };

    let mut s = connect(DEFAULT_HOST, DEFAULT_PORT).map_err(|e| e.to_string())?;
    send_req(&mut s, &format!("host:transport:{serial}")).map_err(|e| e.to_string())?;
    expect_okay(&mut s).map_err(|e| e.to_string())?;
    send_req(&mut s, &payload).map_err(|e| e.to_string())?;
    expect_okay(&mut s).map_err(|e| e.to_string())?;
    let out = read_to_end_lossy(&mut s);
    Ok(if out.trim().is_empty() { "(无输出)".into() } else { out })
}

/// 交互式命令：在新终端里执行 `adb -s <serial> [<cmd...>]`（不拼 shell），退出后 pause 保留输出。
/// cmd 为空则只打开 `adb -s <serial>`，进入 adb 自身的交互模式。
pub fn run_interactive_paused_with(serial: &str, cmd: &str) -> Result<(), String> {
    let adb = adb_path();
    let mut args = vec!["-s".to_string(), serial.to_string()];
    args.extend(split_command_line(cmd));
    let runner = pause_runner_command(&adb, &args)?;
    let adb_dir = bundled_adb_dir();
    open_terminal_run(adb_dir.as_deref(), &runner)
}

/// 交互式命令（不带初始命令）：只打开 `adb -s <serial>` 交互模式。
pub fn run_interactive_paused(serial: &str) -> Result<(), String> {
    run_interactive_paused_with(serial, "")
}

/// 手机终端：打开新终端并自动执行 `adb -s <serial> shell`（不二次 fork、不 pause）。
pub fn open_shell_terminal(serial: &str) -> Result<(), String> {
    let adb_dir = bundled_adb_dir();
    let shell_cmd = format!("adb -s {serial} shell");
    open_terminal_run(adb_dir.as_deref(), &shell_cmd)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn open_terminal_run(
    path_prepend: Option<&std::path::Path>,
    shell_cmd: &str,
) -> Result<(), String> {
    for t in [
        "xdg-terminal-exec",
        "gnome-terminal",
        "kgx",
        "konsole",
        "xfce4-terminal",
        "x-terminal-emulator",
        "xterm",
    ] {
        let args = match term_run_args(t, shell_cmd) {
            Some(a) => a,
            None => continue,
        };
        if try_spawn_env(t, &args, path_prepend).map_err(|e| format!("{t}: {e}"))? {
            return Ok(());
        }
    }
    Err("未找到可用终端".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn term_run_args(term: &str, shell_cmd: &str) -> Option<Vec<String>> {
    let sh = |a: Vec<&str>| Some(a.iter().map(|x| x.to_string()).chain([shell_cmd.into()]).collect());
    match term {
        // xdg-terminal-exec 约定：-e <程序> <参数...>
        "xdg-terminal-exec" => sh(vec!["-e", "sh", "-c"]),
        // 新版 gnome-terminal 只接受 --command/-e 之一；-- 仅旧版支持，这里用 --command 最通用
        "gnome-terminal" => Some(vec![
            "--command".into(),
            format!("sh -c {}", shell_quote(shell_cmd)),
        ]),
        "kgx" => sh(vec!["--", "sh", "-c"]),
        "konsole" | "xterm" | "x-terminal-emulator" => sh(vec!["-e", "sh", "-c"]),
        "xfce4-terminal" => sh(vec!["-x", "sh", "-c"]),
        _ => None,
    }
}

#[cfg(windows)]
fn open_terminal_run(
    path_prepend: Option<&std::path::Path>,
    shell_cmd: &str,
) -> Result<(), String> {
    if try_spawn_env(
        "powershell",
        &["-NoExit".into(), "-Command".into(), shell_cmd.into()],
        path_prepend,
    )
    .map_err(|e| format!("powershell: {e}"))?
    {
        return Ok(());
    }
    if try_spawn_env("cmd", &["/k".into(), shell_cmd.into()], path_prepend)
        .map_err(|e| format!("cmd: {e}"))?
    {
        return Ok(());
    }
    Err("未找到 powershell 或 cmd".into())
}

#[cfg(target_os = "macos")]
fn open_terminal_run(
    path_prepend: Option<&std::path::Path>,
    shell_cmd: &str,
) -> Result<(), String> {
    let escaped = shell_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!("tell application \"Terminal\" to do script \"{escaped}\"");
    if try_spawn_env("osascript", &["-e".into(), script], path_prepend)
        .map_err(|e| format!("osascript: {e}"))?
    {
        return Ok(());
    }
    Err("未找到 osascript".into())
}

fn open_terminal_interactive(path_prepend: Option<&std::path::Path>) -> Result<(), String> {
    #[cfg(windows)]
    {
        if try_spawn_env("powershell", &[], path_prepend).map_err(|e| format!("powershell: {e}"))? {
            return Ok(());
        }
        if try_spawn_env("cmd", &[], path_prepend).map_err(|e| format!("cmd: {e}"))? {
            return Ok(());
        }
        Err("未找到 powershell 或 cmd".into())
    }
    #[cfg(target_os = "macos")]
    {
        if try_spawn_env(
            "osascript",
            &["-e".into(), "tell application \"Terminal\" to activate".into()],
            path_prepend,
        )
        .map_err(|e| format!("osascript: {e}"))?
        {
            return Ok(());
        }
        Err("未找到 osascript".into())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        for t in [
            "xdg-terminal-exec",
            "gnome-terminal",
            "kgx",
            "konsole",
            "xfce4-terminal",
            "x-terminal-emulator",
            "xterm",
        ] {
            if try_spawn_env(t, &[], path_prepend).map_err(|e| format!("{t}: {e}"))? {
                return Ok(());
            }
        }
        Err("未找到可用终端".into())
    }
}

fn try_spawn_env(
    program: &str,
    args: &[String],
    path_prepend: Option<&std::path::Path>,
) -> std::io::Result<bool> {
    let Some(path) = which(program) else {
        return Ok(false);
    };
    let mut cmd = Command::new(path);
    cmd.args(args);
    if let Some(dir) = path_prepend {
        let old = std::env::var_os("PATH").unwrap_or_default();
        let mut paths = std::env::split_paths(&old).collect::<Vec<_>>();
        paths.insert(0, dir.to_path_buf());
        if let Ok(new) = std::env::join_paths(paths) {
            cmd.env("PATH", new);
        }
    }
    cmd.spawn()?;
    Ok(true)
}

fn which(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        #[cfg(windows)]
        for ext in [".exe", ".cmd", ".bat"] {
            let with_ext = dir.join(format!("{name}{ext}"));
            if with_ext.is_file() {
                return Some(with_ext);
            }
        }
    }
    None
}

// ========== 内嵌交互式 shell 会话（保留） ==========

type SharedBuf = Arc<Mutex<Vec<u8>>>;

pub struct ShellSession {
    child: Child,
    stdin: ChildStdin,
    buf: SharedBuf,
}

impl ShellSession {
    fn spawn_reader<R: Read + Send + 'static>(mut stream: R, buf: SharedBuf) {
        thread::spawn(move || {
            let mut chunk = [0u8; 1024];
            loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Ok(mut v) = buf.lock() {
                            v.extend_from_slice(&chunk[..n]);
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    pub fn spawn(serial: &str) -> Result<Self, String> {
        let adb = adb_path();
        let mut child = Command::new(&adb)
            .args(["-s", serial, "shell"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("启动 adb shell 失败: {e}"))?;

        let stdin = child.stdin.take().ok_or("无法获取 shell stdin".to_string())?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let buf: SharedBuf = Arc::new(Mutex::new(Vec::new()));
        if let Some(s) = stdout {
            Self::spawn_reader(s, Arc::clone(&buf));
        }
        if let Some(s) = stderr {
            Self::spawn_reader(s, Arc::clone(&buf));
        }

        Ok(ShellSession { child, stdin, buf })
    }

    pub fn write_line(&mut self, line: &str) -> Result<(), String> {
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("写入 shell 失败: {e}"))
    }

    pub fn take_output(&self) -> String {
        match self.buf.lock() {
            Ok(v) => String::from_utf8_lossy(v.as_slice()).into_owned(),
            Err(_) => String::new(),
        }
    }

    pub fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}