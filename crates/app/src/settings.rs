//! 设置对话框 — 对应 Python `gui/settings_dialog.py`：
//! 5 页（压缩 / 输出与并行 / 动图转MP4 / 视频合并 / 界面与日志）、
//! 保存时通过 core `update_config_file` 逐项写回（保留注释与未知项）。

use eframe::egui::{self, RichText};
use flashcomp_core::{Config, ConfigValue};

pub struct SettingsState {
    pub open: bool,
    pub tab: usize,
    pub draft: Config,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsAction {
    None,
    Saved,
    Closed,
}

impl SettingsState {
    pub fn new(cfg: &Config) -> Self {
        Self {
            open: true,
            tab: 0,
            draft: cfg.clone(),
        }
    }

    pub fn ui(&mut self, ctx: &egui::Context, _p: crate::theme::Palette) -> SettingsAction {
        let mut action = SettingsAction::None;
        let mut open = self.open;
        let mut dismissed = false;
        let resp = egui::Window::new("设置")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(580.0)
            .show(ctx, |ui| {
                body(ui, self, &mut action);
            });
        if resp.is_none() || !open {
            dismissed = true;
        }
        if dismissed && action == SettingsAction::None {
            action = SettingsAction::Closed;
        }
        if action != SettingsAction::None {
            self.open = false;
        }
        action
    }
}

fn body(ui: &mut egui::Ui, st: &mut SettingsState, action: &mut SettingsAction) {
    ui.horizontal(|ui| {
        for (i, name) in [
            "压缩",
            "输出与并行",
            "动图转MP4",
            "视频合并",
            "界面与日志",
        ]
        .iter()
        .enumerate()
        {
            if ui.selectable_label(st.tab == i, *name).clicked() {
                st.tab = i;
            }
        }
    });
    ui.separator();
    let tab = st.tab;
    let d = &mut st.draft;
    egui::ScrollArea::vertical()
        .max_height(470.0)
        .auto_shrink([false, false])
        .show(ui, |ui| match tab {
            0 => page_compression(ui, d),
            1 => page_output(ui, d),
            2 => page_video(ui, d),
            3 => page_merge(ui, d),
            _ => page_misc(ui, d),
        });
    ui.separator();
    ui.horizontal(|ui| {
        if ui.button("保存").clicked() {
            *action = SettingsAction::Saved;
        }
        if ui.button("取消").clicked() {
            *action = SettingsAction::Closed;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new("保存时逐项写回 config.toml（用户目录），保留注释与其余内容")
                    .size(11.0)
                    .color(egui::Color32::from_gray(0x9a)),
            );
        });
    });
}

fn combo(ui: &mut egui::Ui, id: &str, current: &mut String, opts: &[&str]) {
    egui::ComboBox::from_id_salt(id)
        .selected_text(current.clone())
        .show_ui(ui, |ui| {
            for o in opts {
                ui.selectable_value(current, o.to_string(), *o);
            }
        });
}

fn grid(id: &str) -> egui::Grid {
    egui::Grid::new(id).num_columns(2).spacing([14.0, 8.0])
}

fn page_compression(ui: &mut egui::Ui, d: &mut Config) {
    grid("set_compression").show(ui, |ui| {
        ui.label("JPEG 质量");
        ui.add(egui::DragValue::new(&mut d.compression.quality).range(0..=100))
            .on_hover_text("0-100, 越高越清晰体积越大");
        ui.end_row();

        ui.label("目标体积上限");
        ui.add(
            egui::DragValue::new(&mut d.compression.target_size_mb)
                .range(0.1..=10000.0)
                .speed(0.5)
                .max_decimals(2)
                .suffix(" MB"),
        )
        .on_hover_text("超过此体积则循环缩小");
        ui.end_row();

        ui.label("输出格式");
        combo(
            ui,
            "set_out_fmt",
            &mut d.compression.output_format,
            &["jpeg", "png", "webp"],
        );
        ui.end_row();

        ui.label("透明填充底色");
        ui.horizontal(|ui| {
            egui::color_picker::color_edit_button_srgb(ui, &mut d.compression.background_color);
            ui.label(format!(
                "#{:02X}{:02X}{:02X}",
                d.compression.background_color[0],
                d.compression.background_color[1],
                d.compression.background_color[2]
            ));
        });
        ui.end_row();

        ui.label("渐进式 JPEG");
        ui.checkbox(&mut d.compression.progressive, "");
        ui.end_row();

        ui.label("优化 Huffman 表");
        ui.checkbox(&mut d.compression.optimize, "");
        ui.end_row();

        ui.label("强制格式转换");
        ui.checkbox(&mut d.compression.force_convert, "")
            .on_hover_text(
                "HEIC / WebP / PNG / BMP / TIFF / AVIF → JPEG 时，即使压出来比原图大也保留转换结果。\n关闭则恢复“变大即跳过”。",
            );
        ui.end_row();

        ui.label("缩放步长");
        ui.add(
            egui::DragValue::new(&mut d.compression.scale_step)
                .range(0.05..=0.99)
                .speed(0.01)
                .max_decimals(2),
        )
        .on_hover_text("预算算法接管, 一般无需修改");
        ui.end_row();

        ui.label("缩放轮数上限");
        ui.add(egui::DragValue::new(&mut d.compression.max_scale_iterations).range(1..=50))
            .on_hover_text("预算算法下通常 1-2 次即达标");
        ui.end_row();
    });
}

fn page_output(ui: &mut egui::Ui, d: &mut Config) {
    grid("set_output").show(ui, |ui| {
        ui.label("输出子目录名");
        ui.add(egui::TextEdit::singleline(&mut d.output.subdir_name).desired_width(240.0))
            .on_hover_text("子目录模式的输出目录名");
        ui.end_row();

        ui.label("默认模式");
        combo(
            ui,
            "set_default_mode",
            &mut d.output.default_mode,
            &["subdir", "overwrite"],
        );
        ui.end_row();

        ui.label("压缩线程数");
        ui.add(egui::DragValue::new(&mut d.parallel.max_workers).range(0..=64))
            .on_hover_text("0 = 自动 (CPU 核心数)");
        ui.end_row();

        ui.label("小文件预读阈值");
        ui.add(
            egui::DragValue::new(&mut d.io.small_file_threshold_mb)
                .range(0.0..=1000.0)
                .speed(0.5)
                .max_decimals(2)
                .suffix(" MB"),
        )
        .on_hover_text("小于此体积一次读入内存, 减少 SMB 往返");
        ui.end_row();

        ui.label("目录扫描线程数");
        ui.add(egui::DragValue::new(&mut d.io.scan_workers).range(1..=64))
            .on_hover_text("SMB/网络路径建议 8-16");
        ui.end_row();

        ui.label("覆盖重试次数");
        ui.add(egui::DragValue::new(&mut d.overwrite.retry_count).range(0..=10))
            .on_hover_text("覆盖/删除失败后的重试次数");
        ui.end_row();
    });
}

fn page_video(ui: &mut egui::Ui, d: &mut Config) {
    grid("set_video").show(ui, |ui| {
        ui.label("H.265 质量 (CRF)");
        ui.add(egui::DragValue::new(&mut d.video.crf).range(0..=51))
            .on_hover_text("越低越好, 28 为均衡");
        ui.end_row();

        ui.label("编码器优先级");
        ui.horizontal(|ui| {
            let mut nv = d.video.encoder_priority.iter().any(|s| s == "nvidia");
            let mut qsv = d.video.encoder_priority.iter().any(|s| s == "intel_qsv");
            let mut cpu = d.video.encoder_priority.iter().any(|s| s == "cpu");
            let c1 = ui.checkbox(&mut nv, "NVIDIA").changed();
            let c2 = ui.checkbox(&mut qsv, "Intel QSV").changed();
            let c3 = ui.checkbox(&mut cpu, "CPU").changed();
            if c1 || c2 || c3 {
                let mut v = Vec::new();
                if nv {
                    v.push("nvidia".to_string());
                }
                if qsv {
                    v.push("intel_qsv".to_string());
                }
                if cpu {
                    v.push("cpu".to_string());
                }
                d.video.encoder_priority = v;
            }
        });
        ui.end_row();

        ui.label("单文件超时");
        ui.add(
            egui::DragValue::new(&mut d.video.timeout)
                .range(30..=7200)
                .suffix(" 秒"),
        );
        ui.end_row();

        ui.label("输出扩展名");
        ui.add(egui::TextEdit::singleline(&mut d.video.extension).desired_width(120.0));
        ui.end_row();
    });
}

fn page_merge(ui: &mut egui::Ui, d: &mut Config) {
    grid("set_merge").show(ui, |ui| {
        ui.label("首选编码器");
        combo(
            ui,
            "set_vm_encoder",
            &mut d.video_merge.encoder,
            &["av1_qsv", "libsvtav1", "libaom-av1"],
        );
        ui.end_row();

        ui.label("回退编码器");
        combo(
            ui,
            "set_vm_fallback",
            &mut d.video_merge.fallback_encoder,
            &["libsvtav1", "libaom-av1", "av1_qsv"],
        );
        ui.end_row();

        ui.label("AV1 质量");
        ui.add(egui::DragValue::new(&mut d.video_merge.quality).range(0..=63))
            .on_hover_text("CRF 标度, 越低越清晰; QSV 自动换算 QP (26≈VMAF97.7 / 30≈96.8 / 34≈95.9)");
        ui.end_row();

        ui.label("QSV 预设");
        combo(
            ui,
            "set_vm_preset",
            &mut d.video_merge.qsv_preset,
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
            ],
        );
        ui.end_row();

        ui.label("QSV Profile");
        combo(ui, "set_vm_profile", &mut d.video_merge.qsv_profile, &["main"]);
        ui.end_row();

        ui.label("关键帧间隔");
        ui.add(
            egui::DragValue::new(&mut d.video_merge.keyframe_interval)
                .range(1.0..=10.0)
                .speed(0.5)
                .max_decimals(2)
                .suffix(" 秒"),
        )
        .on_hover_text("关键帧越密 seek 越快, 体积略增");
        ui.end_row();

        ui.label("音频编码器");
        ui.add(egui::TextEdit::singleline(&mut d.video_merge.audio_codec).desired_width(120.0));
        ui.end_row();

        ui.label("音频规格");
        ui.add(egui::TextEdit::singleline(&mut d.video_merge.audio_profile).desired_width(120.0));
        ui.end_row();

        ui.label("音频码率 (2ch 基准)");
        ui.add(egui::TextEdit::singleline(&mut d.video_merge.audio_bitrate).desired_width(120.0))
            .on_hover_text("实际按声道数自动放大: 5.1 源 ×2 (192k→384k), 8ch ×2.5");
        ui.end_row();

        ui.label("保持原声道数");
        ui.checkbox(&mut d.video_merge.keep_channels, "");
        ui.end_row();

        ui.label("分辨率容差");
        ui.add(
            egui::DragValue::new(&mut d.video_merge.tolerance_px)
                .range(0..=500)
                .suffix(" px"),
        )
        .on_hover_text("宽高差 ≤ 此值视为同分辨率");
        ui.end_row();

        ui.label("单组视频上限");
        ui.add(egui::DragValue::new(&mut d.video_merge.max_videos_per_group).range(2..=1000));
        ui.end_row();

        ui.label("目标文件数上限");
        ui.add(egui::DragValue::new(&mut d.video_merge.max_output_files).range(1..=100))
            .on_hover_text("分组数超过此值整目录跳过");
        ui.end_row();

        ui.label("输出文件名前缀");
        ui.add(egui::TextEdit::singleline(&mut d.video_merge.output_prefix).desired_width(120.0))
            .on_hover_text("V1.mp4 / V2.mp4");
        ui.end_row();

        ui.label("输出扩展名");
        ui.add(egui::TextEdit::singleline(&mut d.video_merge.output_extension).desired_width(120.0));
        ui.end_row();

        ui.label("目标已存在时覆盖");
        ui.checkbox(&mut d.video_merge.overwrite_existing, "");
        ui.end_row();

        ui.label("编码不一致时统一转码合并");
        ui.checkbox(&mut d.video_merge.mixed_codec_merge, "")
            .on_hover_text(
                "组内视频编码不同 (如 h264+hevc) 时: 逐源统一分辨率/帧率后拼接并转 AV1 (只编码一次), 而不是跳过该组",
            );
        ui.end_row();

        ui.label("合并超时");
        ui.add(
            egui::DragValue::new(&mut d.video_merge.timeout)
                .range(1..=1440)
                .suffix(" 分钟"),
        );
        ui.end_row();

        ui.label("视频合并并发数");
        ui.add(egui::DragValue::new(&mut d.video_merge.concat_workers).range(1..=32))
            .on_hover_text("阶段1 复制流拼接同时进行的组数 (默认 10)");
        ui.end_row();

        ui.label("转AV1并发数");
        ui.add(egui::DragValue::new(&mut d.video_merge.transcode_workers).range(1..=8))
            .on_hover_text("阶段2 AV1 转码同时进行的组数; QSV 硬编建议 1-2 (默认 2)");
        ui.end_row();

        ui.label("genpts 补全时间戳");
        ui.checkbox(&mut d.video_merge.concat_genpts, "")
            .on_hover_text("concat 输入加 -fflags +genpts");
        ui.end_row();

        ui.label("转码前重排视频时间戳");
        ui.checkbox(&mut d.video_merge.normalize_pts, "")
            .on_hover_text("setpts=N/fps/TB, 修复时长虚增+冻结帧");
        ui.end_row();

        ui.label("合并后校验时长");
        ui.checkbox(&mut d.video_merge.duration_check, "")
            .on_hover_text("成片时长 vs 源视频时长之和, 偏差过大标红色感叹号");
        ui.end_row();

        ui.label("时长偏差容忍");
        ui.add(
            egui::DragValue::new(&mut d.video_merge.duration_tolerance_pct)
                .range(0.1..=50.0)
                .speed(0.5)
                .max_decimals(1)
                .suffix(" %"),
        )
        .on_hover_text("相对百分比; 与下方绝对秒数取较大者");
        ui.end_row();

        ui.label("时长偏差容忍下限");
        ui.add(
            egui::DragValue::new(&mut d.video_merge.duration_tolerance_min_s)
                .range(0.1..=60.0)
                .speed(0.1)
                .max_decimals(1)
                .suffix(" 秒"),
        )
        .on_hover_text("短视频用固定秒数兜底");
        ui.end_row();

        ui.label("时长异常时自动修复");
        ui.checkbox(&mut d.video_merge.duration_repair, "")
            .on_hover_text("从 concat 列表重转码(setpts 重排); 仍异常才标红");
        ui.end_row();
    });
}

fn page_misc(ui: &mut egui::Ui, d: &mut Config) {
    grid("set_misc").show(ui, |ui| {
        ui.label("窗口标题");
        ui.add(egui::TextEdit::singleline(&mut d.ui.title).desired_width(260.0));
        ui.end_row();

        ui.label("日志目录");
        ui.add(egui::TextEdit::singleline(&mut d.logging.log_dir).desired_width(260.0))
            .on_hover_text("默认 ./logs → ~/.config/flash-image-compressor/logs；也可填绝对路径");
        ui.end_row();
    });
}

/// 把草稿配置展开成写回列表（全部字段，除 `overwrite.retry_delay_ms` 外）。
pub fn collect_updates(d: &Config) -> Vec<(&'static str, &'static str, ConfigValue)> {
    use ConfigValue::*;
    let mut v: Vec<(&'static str, &'static str, ConfigValue)> = Vec::new();
    let c = &d.compression;
    v.push(("compression", "quality", Int(c.quality as i64)));
    v.push(("compression", "target_size_mb", Float(c.target_size_mb)));
    v.push(("compression", "scale_step", Float(c.scale_step)));
    v.push((
        "compression",
        "max_scale_iterations",
        Int(c.max_scale_iterations as i64),
    ));
    v.push(("compression", "output_format", Str(c.output_format.clone())));
    v.push((
        "compression",
        "background_color",
        IntArray(c.background_color.iter().map(|&x| x as i64).collect()),
    ));
    v.push(("compression", "progressive", Bool(c.progressive)));
    v.push(("compression", "optimize", Bool(c.optimize)));
    v.push(("compression", "force_convert", Bool(c.force_convert)));

    v.push(("output", "subdir_name", Str(d.output.subdir_name.clone())));
    v.push(("output", "default_mode", Str(d.output.default_mode.clone())));
    v.push(("parallel", "max_workers", Int(d.parallel.max_workers as i64)));
    v.push((
        "io",
        "small_file_threshold_mb",
        Float(d.io.small_file_threshold_mb),
    ));
    v.push(("io", "scan_workers", Int(d.io.scan_workers as i64)));
    v.push(("overwrite", "retry_count", Int(d.overwrite.retry_count as i64)));

    v.push(("video", "crf", Int(d.video.crf as i64)));
    v.push((
        "video",
        "encoder_priority",
        StrArray(d.video.encoder_priority.clone()),
    ));
    v.push(("video", "timeout", Int(d.video.timeout as i64)));
    v.push(("video", "extension", Str(d.video.extension.clone())));

    let m = &d.video_merge;
    v.push(("video_merge", "encoder", Str(m.encoder.clone())));
    v.push((
        "video_merge",
        "fallback_encoder",
        Str(m.fallback_encoder.clone()),
    ));
    v.push(("video_merge", "quality", Int(m.quality as i64)));
    v.push(("video_merge", "qsv_preset", Str(m.qsv_preset.clone())));
    v.push(("video_merge", "qsv_profile", Str(m.qsv_profile.clone())));
    v.push((
        "video_merge",
        "keyframe_interval",
        Float(m.keyframe_interval),
    ));
    v.push(("video_merge", "audio_codec", Str(m.audio_codec.clone())));
    v.push(("video_merge", "audio_profile", Str(m.audio_profile.clone())));
    v.push(("video_merge", "audio_bitrate", Str(m.audio_bitrate.clone())));
    v.push(("video_merge", "keep_channels", Bool(m.keep_channels)));
    v.push(("video_merge", "tolerance_px", Int(m.tolerance_px as i64)));
    v.push((
        "video_merge",
        "max_videos_per_group",
        Int(m.max_videos_per_group as i64),
    ));
    v.push((
        "video_merge",
        "max_output_files",
        Int(m.max_output_files as i64),
    ));
    v.push(("video_merge", "output_prefix", Str(m.output_prefix.clone())));
    v.push((
        "video_merge",
        "output_extension",
        Str(m.output_extension.clone()),
    ));
    v.push((
        "video_merge",
        "overwrite_existing",
        Bool(m.overwrite_existing),
    ));
    v.push((
        "video_merge",
        "mixed_codec_merge",
        Bool(m.mixed_codec_merge),
    ));
    v.push(("video_merge", "timeout", Int(m.timeout as i64)));
    v.push((
        "video_merge",
        "concat_workers",
        Int(m.concat_workers as i64),
    ));
    v.push((
        "video_merge",
        "transcode_workers",
        Int(m.transcode_workers as i64),
    ));
    v.push(("video_merge", "concat_genpts", Bool(m.concat_genpts)));
    v.push(("video_merge", "normalize_pts", Bool(m.normalize_pts)));
    v.push(("video_merge", "duration_check", Bool(m.duration_check)));
    v.push((
        "video_merge",
        "duration_tolerance_pct",
        Float(m.duration_tolerance_pct),
    ));
    v.push((
        "video_merge",
        "duration_tolerance_min_s",
        Float(m.duration_tolerance_min_s),
    ));
    v.push(("video_merge", "duration_repair", Bool(m.duration_repair)));

    v.push(("ui", "title", Str(d.ui.title.clone())));
    v.push(("logging", "log_dir", Str(d.logging.log_dir.clone())));
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use flashcomp_core::{load_config, update_config_file, CONFIG_TEMPLATE};
    use std::fs;
    use std::path::PathBuf;

    #[test]
    fn collect_updates_covers_all_dialog_fields() {
        let u = collect_updates(&Config::default());
        assert_eq!(u.len(), 47, "对话框可写回字段数");
        assert!(u.iter().any(|(s, k, _)| *s == "video_merge" && *k == "mixed_codec_merge"));
        assert!(u.iter().any(|(s, k, _)| *s == "compression" && *k == "background_color"));
    }

    #[test]
    fn updates_write_back_into_template_and_reload_equal_defaults() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("settings_rt_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.toml");
        fs::write(&path, CONFIG_TEMPLATE).unwrap();

        let mut draft = Config::default();
        // 改动几个字段验证写回生效
        draft.compression.quality = 77;
        draft.video_merge.quality = 31;
        draft.video_merge.keep_channels = false;
        draft.video.encoder_priority = vec!["cpu".into(), "nvidia".into()];
        draft.compression.background_color = [1, 2, 3];
        let updates = collect_updates(&draft);
        let written = update_config_file(&path, &updates).unwrap();
        assert_eq!(written.len(), updates.len(), "模板应包含全部字段");

        let reloaded = load_config(&path).unwrap();
        assert_eq!(reloaded.compression.quality, 77);
        assert_eq!(reloaded.video_merge.quality, 31);
        assert!(!reloaded.video_merge.keep_channels);
        assert_eq!(reloaded.video.encoder_priority, vec!["cpu", "nvidia"]);
        assert_eq!(reloaded.compression.background_color, [1, 2, 3]);
        // 其余字段与默认一致（模板值 = 默认值）
        let mut expect = Config::default();
        expect.compression.quality = 77;
        expect.video_merge.quality = 31;
        expect.video_merge.keep_channels = false;
        expect.video.encoder_priority = vec!["cpu".into(), "nvidia".into()];
        expect.compression.background_color = [1, 2, 3];
        assert_eq!(reloaded, expect);
    }
}
