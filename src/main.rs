mod adb;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
    // 二次 fork 中的“pause 程序”入口：由终端带 `__pause_run` 拉起本程序自身，
    // 再由它 fork/exec 真正的 adb 二进制，adb 退出后 pause 住以保留输出。
    // 命中该分支时只做“跑命令 + pause”，不启动 GUI。
    if std::env::args().nth(1).as_deref() == Some("__pause_run") {
        return run_pause_wrapper();
    }

    let ui = AppWindow::new()?;
    let mut app_state = AppState::default();
    app_state.refresh_devices();
    sync_devices(&ui, &app_state);

    // 导航
    let ui_weak = ui.as_weak();
    ui.on_select_page(move |page| {
        ui_weak.unwrap().set_current_page(page);
    });

    // 刷新设备
    let ui_weak = ui.as_weak();
    ui.on_refresh_devices(move || {
        let ui = ui_weak.unwrap();
        refresh_and_sync(&ui);
        ui.set_status_text(format!("已刷新设备列表").into());
    });

    // ComboBox 选择设备
    let ui_weak = ui.as_weak();
    ui.on_device_selected(move |display_text| {
        let ui = ui_weak.unwrap();
        let sn = extract_sn(&display_text);
        ui.set_selected_device(display_text.clone());
        ui.set_selected_is_wireless(adb::is_wireless_serial(&sn));
        ui.set_has_info(false);
        ui.set_status_text(format!("已选择设备: {}", display_text).into());
    });

    // 读取信息
    let ui_weak = ui.as_weak();
    ui.on_load_info(move || {
        let ui = ui_weak.unwrap();
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        if !sn.is_empty() {
            let info = adb::device_info(&sn);
            ui.set_info_model(info.model.into());
            ui.set_info_brand(info.brand.into());
            ui.set_info_android(info.android_version.into());
            ui.set_info_sdk(info.sdk.into());
            ui.set_info_resolution(info.resolution.into());
            ui.set_info_density(info.density.into());
            ui.set_has_info(true);
            ui.set_status_text("已读取设备信息".into());
        }
    });

    // 浏览 APK
    let ui_weak = ui.as_weak();
    ui.on_browse_apk(move || {
        let ui = ui_weak.unwrap();
        if let Some(path) = rfd::FileDialog::new().add_filter("APK", &["apk"]).pick_file() {
            ui.set_apk_path(path.to_string_lossy().as_ref().into());
        }
    });

    // 安装 APK（后台线程 + 进度）
    let ui_weak = ui.as_weak();
    ui.on_install_apk(move || {
        let ui = match ui_weak.upgrade() { Some(u) => u, None => return };
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        let apk = ui.get_apk_path().to_string();
        if sn.is_empty() || apk.is_empty() { return; }

        ui.set_install_in_progress(true);
        ui.set_install_progress(0.0);
        ui.set_install_status("正在发送安装包".into());
        ui.set_install_log("".into());

        let ui_weak2 = ui.as_weak();
        std::thread::spawn(move || {
            let result = adb::install_apk(&sn, &apk, |status, pct| {
                let ui3 = ui_weak2.clone();
                let status_owned = status.to_string();
                slint::invoke_from_event_loop(move || {
                    if let Some(u) = ui3.upgrade() {
                        u.set_install_status(status_owned.into());
                        if let Some(p) = pct { u.set_install_progress(p as f32); }
                    }
                }).ok();
            });

            let ui4 = ui_weak2.clone();
            slint::invoke_from_event_loop(move || {
                if let Some(u) = ui4.upgrade() {
                    u.set_install_in_progress(false);
                    u.set_install_progress(0.0);
                    match result {
                        Ok(msg) => {
                            u.set_install_log(msg.into());
                            u.set_install_status("".into());
                            u.set_status_text("安装完成".into());
                        }
                        Err(e) => {
                            u.set_install_log(e.into());
                            u.set_install_status("安装失败".into());
                            u.set_status_text("安装失败".into());
                        }
                    }
                }
            }).ok();
        });
    });

    // Shell 模式切换（单条命令 / 交互式）
    let ui_weak = ui.as_weak();
    ui.on_toggle_shell(move |interactive| {
        ui_weak.unwrap().set_shell_interactive(interactive);
    });

    // 执行单条命令：不开窗口、不要 pty，后台直接调 adb 二进制执行
    // `adb -s <serial> <cmd>`（不拼 shell），捕获输出打到内置文本框。
    let ui_weak = ui.as_weak();
    ui.on_run_shell(move || {
        let ui = match ui_weak.upgrade() { Some(u) => u, None => return };
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        let cmd = ui.get_shell_cmd().to_string().trim().to_string();
        if sn.is_empty() {
            ui.set_status_text("请先选择设备".into());
            return;
        }
        if cmd.is_empty() {
            ui.set_status_text("请输入要执行的 adb 命令".into());
            return;
        }
        ui.set_shell_out("执行中…\n".into());
        let ui_weak2 = ui.as_weak();
        std::thread::spawn(move || {
            let result = adb::run_command_captured(&sn, &cmd);
            slint::invoke_from_event_loop(move || {
                if let Some(u) = ui_weak2.upgrade() {
                    match result {
                        Ok(out) => {
                            u.set_shell_out(out.into());
                            u.set_status_text("命令执行完成".into());
                        }
                        Err(e) => {
                            u.set_shell_out(format!("执行失败: {e}").into());
                            u.set_status_text("命令执行失败".into());
                        }
                    }
                }
            }).ok();
        });
    });

    // 启动交互式命令：二次 fork + pause，在新终端里跑 `adb -s <serial> [<cmd>]`（不拼 shell）。
    // 输入框可填初始 adb 命令（如 shell、logcat），留空则进入 adb 交互模式。
    let ui_weak = ui.as_weak();
    ui.on_start_shell(move || {
        let ui = ui_weak.unwrap();
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        let cmd = ui.get_shell_interactive_cmd().to_string().trim().to_string();
        if sn.is_empty() {
            ui.set_status_text("请先选择设备".into());
            return;
        }
        match adb::run_interactive_paused_with(&sn, &cmd) {
            Ok(()) => ui.set_status_text("已在新终端启动交互式 adb".into()),
            Err(e) => ui.set_status_text(format!("启动失败: {e}").into()),
        }
    });

    // 手机终端：打开新终端并自动执行 `adb -s <serial> shell`（不二次 fork、不 pause）。
    let ui_weak = ui.as_weak();
    ui.on_open_terminal(move || {
        let ui = ui_weak.unwrap();
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        if sn.is_empty() { return; }
        match adb::open_shell_terminal(&sn) {
            Ok(()) => ui.set_status_text("已在手机终端打开 adb shell".into()),
            Err(e) => ui.set_status_text(format!("打开终端失败: {e}").into()),
        }
    });

    // 配对
    let ui_weak = ui.as_weak();
    ui.on_pair_requested(move |addr, code| {
        let ui = ui_weak.unwrap();
        let addr = addr.to_string();
        let code = code.to_string();

        if addr.trim().is_empty() || code.trim().is_empty() {
            ui.set_pair_error("请填写 IP:端口 和 配对码".into());
            return;
        }
        if !addr.contains(':') {
            ui.set_pair_error("格式应为 IP:端口".into());
            return;
        }
        ui.set_pair_error("".into());

        let ui_weak2 = ui.as_weak();
        std::thread::spawn(move || {
            let result = adb::pair_device(&addr, &code);
            let ui3 = ui_weak2.clone();
            slint::invoke_from_event_loop(move || {
                if let Some(u) = ui3.upgrade() {
                    match result {
                        Ok(_) => {
                            u.set_pair_popup_open(false);
                            u.set_status_text("配对成功，请点击添加设备输入连接端口".into());
                        }
                        Err(e) => u.set_pair_error(format!("配对失败: {e}").into()),
                    }
                }
            }).ok();
        });
    });

    // 添加设备（连接）
    let ui_weak = ui.as_weak();
    ui.on_connect_requested(move |addr| {
        let ui = ui_weak.unwrap();
        let addr = addr.to_string();

        if addr.trim().is_empty() || !addr.contains(':') {
            ui.set_connect_error("请填写 IP:连接端口".into());
            return;
        }
        ui.set_connect_error("".into());

        let ui_weak2 = ui.as_weak();
        std::thread::spawn(move || {
            let result = adb::host_connect(&addr);
            let ui3 = ui_weak2.clone();
            slint::invoke_from_event_loop(move || {
                if let Some(u) = ui3.upgrade() {
                    match result {
                        Ok(msg) => {
                            u.set_connect_popup_open(false);
                            u.set_status_text(format!("已连接: {msg}").into());
                            refresh_and_sync(&u);
                        }
                        Err(e) => u.set_connect_error(format!("连接失败: {e}").into()),
                    }
                }
            }).ok();
        });
    });

    // 断开无线设备
    let ui_weak = ui.as_weak();
    ui.on_disconnect_requested(move |serial| {
        let ui = ui_weak.unwrap();
        let sn = extract_sn(&serial.to_string());

        let ui_weak2 = ui.as_weak();
        std::thread::spawn(move || {
            let result = adb::host_disconnect(&sn);
            let ui3 = ui_weak2.clone();
            slint::invoke_from_event_loop(move || {
                if let Some(u) = ui3.upgrade() {
                    match result {
                        Ok(_) => {
                            u.set_status_text("已断开".into());
                            refresh_and_sync(&u);
                        }
                        Err(e) => u.set_status_text(format!("断开失败: {e}").into()),
                    }
                }
            }).ok();
        });
    });

    ui.run()
}

/// `__pause_run` 子命令主体：本函数所在的进程即“拥有 pause 功能的简单程序”。
/// 它 fork/exec 出真正的 adb 二进制（继承当前终端的 stdio），等 adb 退出后
/// pause 住等待回车，从而保证 adb 退出后其输出仍停留在终端里可见。
fn run_pause_wrapper() -> Result<(), slint::PlatformError> {
    use std::io::Read as _;

    let args: Vec<String> = std::env::args().skip(2).collect();
    if args.is_empty() {
        eprintln!("__pause_run: 缺少要执行的程序");
        std::process::exit(1);
    }
    let prog = args[0].clone();
    let rest = &args[1..];

    let status = std::process::Command::new(&prog).args(rest).status();
    println!();
    match status {
        Ok(s) => println!("--- adb 已退出（{s}），按回车键关闭窗口 ---"),
        Err(e) => println!("--- 执行失败：{e}，按回车键关闭窗口 ---"),
    }
    // pause：阻塞读取一个字节（回车），保持窗口不关闭
    let _ = std::io::stdin().read_exact(&mut [0u8; 1]);
    Ok(())
}

fn extract_sn(display: &str) -> String {
    // 显示名格式由 sync_devices 生成为 "{sn} [{state}]"，
    // 这里取最后一个 " [" 之前的片段作为序列号，比按空格切分更稳
    // （即便状态段里含空格也不会误切）。
    let sn = match display.rfind(" [") {
        Some(idx) => &display[..idx],
        None => display,
    };
    sn.trim().to_string()
}

struct AppState {
    devices: Vec<(String, String)>,
    selected: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self { devices: Vec::new(), selected: None }
    }
}

impl AppState {
    fn refresh_devices(&mut self) {
        if let Ok(list) = adb::host_devices(adb::DEFAULT_HOST, adb::DEFAULT_PORT) {
            self.devices = list;
            self.selected = self.devices.first().map(|(sn, _)| sn.clone());
        }
    }
}

/// 统一的“刷新设备 + 同步到 UI”入口：所有需要刷新设备的地方都走这里，
/// 复用同一套 AppState 生命周期，避免在各回调里各自 `AppState::default()` 重复握手。
fn refresh_and_sync(ui: &AppWindow) {
    let mut state = AppState::default();
    state.refresh_devices();
    sync_devices(ui, &state);
}

fn sync_devices(ui: &AppWindow, app: &AppState) {
    let names: Vec<slint::SharedString> = app.devices.iter()
        .map(|(sn, state)| format!("{sn} [{state}]").into())
        .collect();
    ui.set_device_display_names(slint::ModelRc::new(slint::VecModel::from(names)));
    if let Some(sel) = &app.selected {
        ui.set_selected_device(sel.as_str().into());
        ui.set_selected_is_wireless(adb::is_wireless_serial(sel));
    }
}