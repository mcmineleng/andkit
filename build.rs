fn main() {
    // 显式选用 Fluent 风格（Slint 1.16 起默认即 Fluent），
    // 允许通过 SLINT_STYLE 环境变量覆盖，便于切换/预览其它风格。
    let style = std::env::var("SLINT_STYLE").unwrap_or_else(|_| "fluent".to_string());
    let config = slint_build::CompilerConfiguration::new()
        .with_style(style);
    slint_build::compile_with_config("ui/app-window.slint", config)
        .expect("Slint build failed");
}
