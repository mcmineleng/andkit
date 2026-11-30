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
        "ro.sf.width",
        "ro.sf.height",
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
    let resolution = {
        let w = get(0);
        let h = get(1);
        if !w.is_empty() && !h.is_empty() {
            format!("{w} x {h}")
        } else {
            String::new()
        }
    };
    DeviceInfo {
        model: get(2),
        brand: get(3),
        device: get(4),
        product: get(5),
        android_version: get(6),
        sdk: get(7),
        abi: get(8),
        resolution,
        density: get(9),
        hostname: get(10),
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
        let args = term_run_args(t, shell_cmd);
        if try_spawn_env(t, &args, path_prepend).map_err(|e| format!("{t}: {e}"))? {
            return Ok(());
        }
    }
    Err("未找到可用终端".into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn term_run_args(term: &str, shell_cmd: &str) -> Vec<String> {
    match term {
        "gnome-terminal" | "kgx" => {
            vec!["--".into(), "sh".into(), "-c".into(), shell_cmd.into()]
        }
        "konsole" | "xterm" | "x-terminal-emulator" => {
            vec!["-e".into(), "sh".into(), "-c".into(), shell_cmd.into()]
        }
        "xfce4-terminal" => vec!["-x".into(), "sh".into(), "-c".into(), shell_cmd.into()],
        _ => vec![],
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
    let script = format!("tell application \"Terminal\" to do script \"{shell_cmd}\"");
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