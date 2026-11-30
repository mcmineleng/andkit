mod adb;

slint::include_modules!();

fn main() -> Result<(), slint::PlatformError> {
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

    // Shell 切换
    let ui_weak = ui.as_weak();
    ui.on_toggle_shell(move |interactive| {
        ui_weak.unwrap().set_shell_interactive(interactive);
    });

    // 执行 Shell（单条命令）
    let ui_weak = ui.as_weak();
    ui.on_run_shell(move || {
        let ui = ui_weak.unwrap();
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        let cmd = ui.get_shell_cmd().to_string();
        if !sn.is_empty() && !cmd.is_empty() {
            let out = adb::shell_run(&sn, &cmd).unwrap_or_else(|e| format!("错误: {e}"));
            ui.set_shell_out(out.into());
            ui.set_status_text("命令执行完成".into());
        }
    });

    // 打开终端
    let ui_weak = ui.as_weak();
    ui.on_open_terminal(move || {
        let ui = ui_weak.unwrap();
        let display = ui.get_selected_device().to_string();
        let sn = extract_sn(&display);
        if sn.is_empty() { return; }
        if ui.get_shell_interactive() {
            match adb::open_shell_terminal(&sn) {
                Ok(()) => ui.set_status_text("已在系统终端打开 adb shell".into()),
                Err(e) => ui.set_status_text(format!("打开终端失败: {e}").into()),
            }
        } else {
            match adb::open_adb_terminal() {
                Ok(()) => ui.set_status_text("已打开 ADB 终端".into()),
                Err(e) => ui.set_status_text(format!("打开终端失败: {e}").into()),
            }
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