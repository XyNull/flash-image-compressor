//! flash-image-compressor — 图片压缩工具箱（Rust + egui 版）。
//! release 构建按 GUI 子系统链接（不弹控制台窗口）；debug/test 保留控制台便于看输出。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod events;
mod flow;
mod queue;
mod scan;
mod settings;
mod theme;
mod worker;

use eframe::egui;
use std::path::PathBuf;

fn load_window_icon() -> egui::IconData {
    let img = image::load_from_memory_with_format(
        include_bytes!("../../../assets/app_icon.png"),
        image::ImageFormat::Png,
    )
    .expect("内嵌 app_icon.png 解码失败")
    .into_rgba8();
    let (width, height) = img.dimensions();
    egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    }
}

fn main() -> eframe::Result {
    // GUI 子系统下没有控制台可看 panic：追加写入 ~/.config/flash-image-compressor/logs/panic.log。
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let dir = flashcomp_core::default_log_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("panic.log"))
        {
            use std::io::Write;
            let _ = writeln!(f, "[panic] {info}");
        }
        default_hook(info);
    }));

    let config_path = flashcomp_core::default_config_path();
    let (cfg, cfg_err) = match flashcomp_core::load_config(&config_path) {
        Ok(c) => (c, None),
        Err(e) => (flashcomp_core::Config::default(), Some(e.to_string())),
    };
    let initial: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .collect();
    let title = cfg.ui.title.clone();
    let icon = load_window_icon();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1080.0, 760.0])
            .with_min_inner_size([820.0, 560.0])
            .with_icon(icon)
            .with_title(title.clone()),
        ..Default::default()
    };
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            Ok(Box::new(app::App::new(
                cc,
                cfg,
                config_path,
                initial,
                cfg_err,
            )))
        }),
    )
}
