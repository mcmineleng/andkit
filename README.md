# AndKit

纯 Rust + egui / fluent-egui 的 ADB 图形工具。单 crate，无 Qt / 无 CMake / 无 C++。

## 构建与运行

```bash
cargo run                 # 开发构建并运行
cargo build --release     # 发布构建，产物在 outputs/.build/release/andkit
```

> 产物统一落在 `outputs/`（见 `.cargo/config.toml` 的 `target-dir = "outputs/.build"`），
> 项目根不再生成 `target/`。

## 功能

左侧可折叠侧边菜单（点「◀ 收起 / ▶」在「图标+文字」与「仅图标」间切换），四个页面：

1. **设备信息**：刷新设备 → 选设备 → 读取信息，显示型号 / 品牌 / Android 版本 / SDK / 分辨率 / 密度等。
2. **安装 APK**：选电脑上的 `.apk`，装到所选设备（`adb install -r`）。
3. **Shell**：输入命令在所选设备上执行并查看输出。
4. **ADB 终端**：打开系统终端窗口跑 `adb shell`；系统 adb 直接用，自带 adb（tools/）则把 exe 目录前置进 PATH。

## 说明

- 列设备 / 取属性 / shell 直连 adb server（127.0.0.1:5037）；安装与终端走 `adb` 命令行。
- adb 定位：优先 exe 同目录下的 `adb`（绿色部署 / tools/），否则走 PATH。
- 中文若显示成方块：给 fluent-egui 的字体表加一个中文字体（如 Noto Sans CJK SC / 微软雅黑）。
