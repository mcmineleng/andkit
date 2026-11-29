//! adb 相关逻辑（从原 adb_core 精简搬入，单 crate 自包含，无 FFI）。
//!
//! - 列设备 / 取属性 / 安装 APK：直连 adb server(127.0.0.1:5037) 的极简协议实现。
//! - shell / 打开终端：不自己实现 PTY，直接让系统终端窗口去跑 `adb [-s serial] shell`，
//!   回显 / raw 模式 / 嵌套 ssh 全交给原生 adb（与原 adb_core::terminal 一致）。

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

/// adb server 是否在监听。
pub fn is_server_up(host: &str, port: u16) -> bool {
    match TcpStream::connect_timeout(
        &format!("{host}:{port}").parse().unwrap(),
        Duration::from_millis(300),
    ) {
        Ok(_) => true,
        Err(_) => false,
    }
}

/// 设备列表。返回 Vec<(serial, state)>。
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

/// 在指定设备上执行一条 shell 命令，返回 stdout 文本。
pub fn shell_run(serial: &str, cmd: &str) -> Result<String, AdbError> {
    shell_cmd(serial, cmd, DEFAULT_HOST, DEFAULT_PORT)
}

fn shell_cmd(serial: &str, cmd: &str, host: &str, port: u16) -> Result<String, AdbError> {
    let mut s = connect(host, port)?;
    let req = format!("host:transport:{serial}");
    send_req(&mut s, &req)?;
    expect_okay(&mut s)?;
    send_req(&mut s, &format!("shell:{cmd}"))?;
    expect_okay(&mut s)?;
    Ok(read_to_end_lossy(&mut s))
}

/// shell 通道没有长度头，一直读到对端关闭。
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

/// 取设备属性值（getprop），取不到返回空串。
fn getprop(serial: &str, key: &str) -> String {
    match shell_cmd(serial, &format!("getprop {key}"), DEFAULT_HOST, DEFAULT_PORT) {
        Ok(v) => v.trim().to_string(),
        Err(_) => String::new(),
    }
}

/// 设备详细信息。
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

/// 汇总一台设备的各项属性。
pub fn device_info(serial: &str) -> DeviceInfo {
    let w = getprop(serial, "ro.sf.width");
    let h = getprop(serial, "ro.sf.height");
    let resolution = if !w.is_empty() && !h.is_empty() {
        format!("{w} x {h}")
    } else {
        String::new()
    };
    DeviceInfo {
        model: getprop(serial, "ro.product.model"),
        brand: getprop(serial, "ro.product.brand"),
        device: getprop(serial, "ro.product.device"),
        product: getprop(serial, "ro.product.name"),
        android_version: getprop(serial, "ro.build.version.release"),
        sdk: getprop(serial, "ro.build.version.sdk"),
        abi: getprop(serial, "ro.product.cpu.abi"),
        resolution,
        density: getprop(serial, "ro.sf.lcd_density"),
        hostname: getprop(serial, "net.hostname"),
    }
}

// ========== sync push 协议（5037） ==========

fn write_sync_header<W: Write>(w: &mut W, id: &[u8; 4], len: u32) -> Result<(), AdbError> {
    w.write_all(id).map_err(|e| AdbError::Io(e.to_string()))?;
    w.write_all(&len.to_le_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;
    Ok(())
}

/// 通过 5037 sync 协议推送文件到设备。
/// progress 回调参数：(已发送字节, 总字节)
pub fn push_file(
    serial: &str,
    local_path: &str,
    remote_path: &str,
    mut progress: impl FnMut(u64, u64),
) -> Result<(), AdbError> {
    let data = std::fs::read(local_path).map_err(|e| AdbError::Io(format!("读取文件失败: {e}")))?;
    let total = data.len() as u64;

    let mut s = connect(DEFAULT_HOST, DEFAULT_PORT)?;

    // 1. 切到设备
    send_req(&mut s, &format!("host:transport:{serial}"))?;
    expect_okay(&mut s)?;

    // 2. 进入 sync 模式
    send_req(&mut s, "sync:")?;
    expect_okay(&mut s)?;

    // 3. SEND 请求：远端路径 + 权限（33206 = rw-rw-rw-）
    let send_payload = format!("{remote_path},33206");
    write_sync_header(&mut s, b"SEND", send_payload.len() as u32)?;
    s.write_all(send_payload.as_bytes()).map_err(|e| AdbError::Io(e.to_string()))?;

    // 4. 分块发送 DATA，每块不超过 64KB
    const CHUNK: usize = 64 * 1024;
    let mut sent: u64 = 0;
    for chunk in data.chunks(CHUNK) {
        write_sync_header(&mut s, b"DATA", chunk.len() as u32)?;
        s.write_all(chunk).map_err(|e| AdbError::Io(e.to_string()))?;
        sent += chunk.len() as u64;
        progress(sent, total);
    }

    // 5. DONE（mtime 传 0 即可）
    write_sync_header(&mut s, b"DONE", 0)?;

    // 6. 读 OKAY 确认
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

// ========== install_apk（走 5037，带进度） ==========

/// 安装 APK：先通过 5037 sync 推送，再通过 shell 通道执行 pm install。
/// progress 回调参数：(状态文本, 可选百分比 0-100)
pub fn install_apk(
    serial: &str,
    apk_path: &str,
    mut progress: impl FnMut(&str, Option<f64>),
) -> Result<String, String> {
    let remote_path = "/data/local/tmp/andkit_install.apk";

    // 阶段 1：推送（有进度）
    progress("正在发送安装包", Some(0.0));
    push_file(serial, apk_path, remote_path, |sent, total| {
        let pct = if total > 0 { sent as f64 / total as f64 * 100.0 } else { 0.0 };
        progress("正在发送安装包", Some(pct));
    })
    .map_err(|e| format!("推送失败: {e}"))?;

    // 阶段 2：安装（无进度，只显示状态）
    progress("正在安装中…", None);
    let result = shell_cmd(
        serial,
        &format!("pm install -r {remote_path}"),
        DEFAULT_HOST,
        DEFAULT_PORT,
    )
    .map_err(|e| format!("安装命令失败: {e}"))?;

    // 清理临时文件
    let _ = shell_cmd(serial, &format!("rm -f {remote_path}"), DEFAULT_HOST, DEFAULT_PORT);

    // 解析结果并汉化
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

// ========== 终端相关（保持原样，不经过 5037） ==========

/// 定位 adb 可执行文件：
///   1. 优先当前 exe 同目录下的 `adb`（绿色部署，即 tools/ 里的 adb）；
///   2. 否则从 PATH 搜 `adb`；
///   3. 都没有则原样返回 `"adb"`（由终端报“找不到命令”，与手敲一致）。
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

/// 当前 adb 是否来自系统 PATH（而非项目自带 tools/）。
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

/// 自带 adb 所在目录（exe 同目录下有 adb 才算，即 tools/ 绿色部署）。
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

/// 打开 ADB 终端（第 4 页用）。
pub fn open_adb_terminal() -> Result<(), String> {
    let adb_dir = bundled_adb_dir();
    open_terminal_interactive(adb_dir.as_deref())
}

/// 打开交互式 `adb shell`（第 3 页 Shell 用）。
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
    Err("未找到可用终端（xdg-terminal-exec / gnome-terminal / konsole / xfce4-terminal / xterm 均不可用）".into())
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
        Err("未找到可用终端（xdg-terminal-exec / gnome-terminal / konsole / xfce4-terminal / xterm 均不可用）".into())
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

// ========== 内嵌交互式 shell 会话（保留，未被 UI 使用） ==========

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

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法获取 shell stdin".to_string())?;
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