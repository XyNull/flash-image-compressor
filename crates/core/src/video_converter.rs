//! 动图 → MP4 (H.265/HEVC) 转换 — 对应 Python `video_converter.py`。
//!
//! 编码器优先级取自 `config.video.encoder_priority`（nvidia→hevc_nvenc /
//! intel_qsv→hevc_qsv / cpu→libx265），按 ffmpeg -encoders 可用性选择；
//! 主编码器失败依次回退，最后兜底 libx265。
//!
//! 已知限制：FFmpeg 内置 webp 解码器不支持动画 WebP（ANIM/ANMF），Python 版用
//! Pillow 逐帧管道喂 rawvideo；Rust 版当前无 libwebp 解码器，动画 WebP 按
//! "animated" 跳过（静态 WebP 仍按普通图片压缩）。

use crate::compressor::CompressionResult;
use crate::config::Config;
use crate::detector::Format;
use crate::ffmpeg::{self, Semaphore};
use crate::hwaccel::HardwareAccelerator;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

/// 同时运行的最大 FFmpeg 动图转换进程数（避免耗尽 NVENC 会话）
static VIDEO_SEM: Semaphore = Semaphore::new(2);

fn hw_to_encoder(hw_type: &str) -> Option<&'static str> {
    match hw_type {
        "nvidia" => Some("hevc_nvenc"),
        "intel_qsv" => Some("hevc_qsv"),
        "cpu" => Some("libx265"),
        _ => None,
    }
}

fn list_encoders(ffmpeg: &Path) -> HashSet<String> {
    let args = vec!["-hide_banner".to_string(), "-encoders".to_string()];
    let out = ffmpeg::run_capture(ffmpeg, &args, Duration::from_secs(5));
    let mut set = HashSet::new();
    for line in out.stdout_text().lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 {
            set.insert(parts[1].to_string());
        }
    }
    set
}

fn is_session_error(text: &str) -> bool {
    let low = text.to_lowercase();
    [
        "No capable devices found",
        "OpenEncodeSessionEx failed",
        "incompatible client key",
        "Failed to create Direct3D",
        "D3D11VA",
        "not available",
        "device failed",
    ]
    .iter()
    .any(|m| low.contains(&m.to_lowercase()))
}

fn clip_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

struct Inner {
    ffmpeg: PathBuf,
    encoder: String,
    encoder_flags: Vec<String>,
    encoders: HashSet<String>,
}

pub struct VideoConverter {
    cfg: Config,
    init: OnceLock<Option<Inner>>,
    created_dirs: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
}

impl VideoConverter {
    pub fn new(cfg: Config) -> Self {
        Self {
            cfg,
            init: OnceLock::new(),
            created_dirs: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    fn ensure(&self) -> Option<&Inner> {
        self.init
            .get_or_init(|| {
                let ffmpeg_path = ffmpeg::which("ffmpeg")?;
                let hw = HardwareAccelerator::detect();
                let encoders = list_encoders(&ffmpeg_path);
                let mut chosen: Option<String> = None;
                for hw_type in &self.cfg.video.encoder_priority {
                    let Some(enc) = hw_to_encoder(hw_type) else {
                        continue;
                    };
                    if hw_type == "cpu" || hw.kind.as_str() == hw_type.as_str() {
                        if encoders.contains(enc) {
                            chosen = Some(enc.to_string());
                            break;
                        }
                    }
                }
                let encoder = chosen?;
                let crf = self.cfg.video.crf;
                let quality_args = match encoder.as_str() {
                    "libx265" => vec!["-crf".to_string(), crf.to_string()],
                    "hevc_nvenc" => vec!["-cq".to_string(), crf.to_string()],
                    "hevc_qsv" => vec!["-q:v".to_string(), crf.to_string()],
                    _ => Vec::new(),
                };
                Some(Inner {
                    ffmpeg: ffmpeg_path,
                    encoder,
                    encoder_flags: quality_args,
                    encoders,
                })
            })
            .as_ref()
    }

    pub fn is_available(&self) -> bool {
        self.ensure().is_some()
    }

    /// 按配置优先级 + 可用性返回动图转码编码器名（无可用返回 None）。
    pub fn encoder_name(&self) -> Option<String> {
        self.ensure().map(|i| i.encoder.clone())
    }

    fn encoder_fallback_list(&self, inner: &Inner) -> Vec<String> {
        let mut tried: HashSet<String> = HashSet::new();
        let mut ordered: Vec<String> = Vec::new();
        if !inner.encoder.is_empty() && tried.insert(inner.encoder.clone()) {
            ordered.push(inner.encoder.clone());
        }
        for hw_type in &self.cfg.video.encoder_priority {
            if let Some(enc) = hw_to_encoder(hw_type) {
                if !tried.contains(enc) && inner.encoders.contains(enc) {
                    tried.insert(enc.to_string());
                    ordered.push(enc.to_string());
                }
            }
        }
        if !tried.contains("libx265") && inner.encoders.contains("libx265") {
            ordered.push("libx265".to_string());
        }
        ordered
    }

    fn quality_args_for(&self, inner: &Inner, encoder: &str) -> Vec<String> {
        if encoder == inner.encoder {
            return inner.encoder_flags.clone();
        }
        let crf = self.cfg.video.crf;
        match encoder {
            "libx265" => vec!["-crf".to_string(), crf.to_string()],
            "hevc_nvenc" => vec!["-cq".to_string(), crf.to_string()],
            "hevc_qsv" => vec!["-q:v".to_string(), crf.to_string()],
            _ => Vec::new(),
        }
    }

    fn output_path(&self, input_path: &Path, root_dir: Option<&Path>) -> PathBuf {
        let ext = &self.cfg.video.extension;
        let subdir = "compressed";
        let stem = input_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(root) = root_dir {
            if let Ok(rel) = input_path.strip_prefix(root) {
                let rel_stem = rel
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut out = root.join(subdir);
                if let Some(parent) = rel.parent() {
                    if !parent.as_os_str().is_empty() {
                        out = out.join(parent);
                    }
                }
                return out.join(format!("{rel_stem}.{ext}"));
            }
        }
        input_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default()
            .join(subdir)
            .join(format!("{stem}.{ext}"))
    }

    fn base_result(
        &self,
        input_path: &Path,
        original_size: u64,
        original_fmt: Option<&str>,
    ) -> CompressionResult {
        CompressionResult {
            input_path: input_path.to_path_buf(),
            original_size,
            fmt: original_fmt.and_then(Format::parse),
            ..Default::default()
        }
    }

    /// 转换动图（GIF/APNG 等）为 MP4 H.265；对齐 Python `VideoConverter.convert`。
    pub fn convert(
        &self,
        input_path: &Path,
        root_dir: Option<&Path>,
        original_fmt: Option<&str>,
        original_size: u64,
    ) -> CompressionResult {
        let original_size = if original_size == 0 {
            fs::metadata(input_path).map(|m| m.len()).unwrap_or(0)
        } else {
            original_size
        };

        let Some(inner) = self.ensure() else {
            // FFmpeg 或编码器不可用 → 按动图跳过（与 Python 一致）
            return CompressionResult {
                success: true,
                skipped: true,
                skip_reason: Some("animated".into()),
                ..self.base_result(input_path, original_size, original_fmt)
            };
        };

        // 动画 WebP：FFmpeg 内置 webp 解码器仅支持静态帧（见模块注释）
        if original_fmt == Some("webp") {
            return CompressionResult {
                success: true,
                skipped: true,
                skip_reason: Some("animated".into()),
                ..self.base_result(input_path, original_size, original_fmt)
            };
        }

        let output_path = self.output_path(input_path, root_dir);
        if let Some(parent) = output_path.parent() {
            if let Err(e) =
                crate::io_util::ensure_dir_cached(&self.created_dirs, parent)
            {
                return CompressionResult {
                    error: Some(e.to_string()),
                    ..self.base_result(input_path, original_size, original_fmt)
                };
            }
        }

        // 网络输出目录：MP4 封装含 +faststart（末尾回读重写 moov），直接在 SMB 上写会
        // 产生大量随机写/二次全文件流量。改为先写本地临时文件，成功后再整体顺序复制到目标。
        let stage_local = crate::io_util::is_network_path(&output_path);
        let enc_ext = self.cfg.video.extension.trim_start_matches('.').to_string();
        let stage_path = if stage_local {
            crate::io_util::unique_local_temp("anim", if enc_ext.is_empty() { "mp4" } else { &enc_ext })
        } else {
            output_path.clone()
        };

        let mut encoders_to_try = self.encoder_fallback_list(inner);
        if !encoders_to_try.contains(&inner.encoder) {
            encoders_to_try.insert(0, inner.encoder.clone());
        }

        let timeout = Duration::from_secs(self.cfg.video.timeout.max(1));
        let mut last_error = String::new();
        let last_idx = encoders_to_try.len().saturating_sub(1);

        for (idx, enc) in encoders_to_try.iter().enumerate() {
            let mut cmd: Vec<String> = vec![
                inner.ffmpeg.to_string_lossy().into_owned(),
                "-y".into(),
                "-i".into(),
                input_path.to_string_lossy().into_owned(),
                "-an".into(),
                "-c:v".into(),
                enc.clone(),
            ];
            cmd.extend(self.quality_args_for(inner, enc));
            cmd.extend(
                [
                    "-pix_fmt",
                    "yuv420p",
                    "-tag:v",
                    "hvc1",
                    "-movflags",
                    "+faststart",
                    "-loglevel",
                    "error",
                ]
                .iter()
                .map(|s| s.to_string()),
            );
            cmd.push(stage_path.to_string_lossy().into_owned());

            let out = {
                let _permit = VIDEO_SEM.acquire();
                ffmpeg::run_cmd_capture(&cmd, timeout)
            };

            if out.timed_out {
                let _ = fs::remove_file(&stage_path);
                return CompressionResult {
                    error: Some("FFmpeg 转换超时（>5分钟）".into()),
                    ..self.base_result(input_path, original_size, original_fmt)
                };
            }
            if let Some(e) = out.spawn_err.clone() {
                let _ = fs::remove_file(&stage_path);
                return CompressionResult {
                    error: Some(e),
                    ..self.base_result(input_path, original_size, original_fmt)
                };
            }
            if out.code != Some(0) {
                let _ = fs::remove_file(&stage_path);
                let err = out.stderr_text();
                last_error = clip_chars(&err, 200);
                if is_session_error(&err) && idx < last_idx {
                    continue; // 换下一个编码器重试
                }
                return CompressionResult {
                    error: Some(format!("FFmpeg: {}", clip_chars(&err, 200))),
                    ..self.base_result(input_path, original_size, original_fmt)
                };
            }

            let output_size = fs::metadata(&stage_path).map(|m| m.len()).unwrap_or(0);
            if output_size >= original_size && original_size > 0 {
                let _ = fs::remove_file(&stage_path);
                return CompressionResult {
                    success: true,
                    skipped: true,
                    skip_reason: Some("larger".into()),
                    output_size,
                    ..self.base_result(input_path, original_size, original_fmt)
                };
            }
            if stage_local {
                if let Err(e) = crate::io_util::move_file(&stage_path, &output_path) {
                    let _ = fs::remove_file(&stage_path);
                    return CompressionResult {
                        error: Some(format!("写入网络目录失败: {e}")),
                        ..self.base_result(input_path, original_size, original_fmt)
                    };
                }
            }
            return CompressionResult {
                success: true,
                output_path: Some(output_path),
                output_size,
                is_video: true,
                encoder: Some(enc.clone()),
                ..self.base_result(input_path, original_size, original_fmt)
            };
        }

        CompressionResult {
            error: Some(format!(
                "FFmpeg: 所有编码器均失败，最后错误: {last_error}"
            )),
            ..self.base_result(input_path, original_size, original_fmt)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_path_rules_match_python() {
        let c = VideoConverter::new(Config::default());
        let p = c.output_path(Path::new("D:/videos/a/anim.gif"), None);
        assert_eq!(p, PathBuf::from("D:/videos/a/compressed/anim.mp4"));
        let p2 = c.output_path(
            Path::new("D:/videos/sub/anim.gif"),
            Some(Path::new("D:/videos")),
        );
        assert_eq!(p2, PathBuf::from("D:/videos/compressed/sub/anim.mp4"));
    }

    #[test]
    fn session_error_detection() {
        assert!(is_session_error("OpenEncodeSessionEx failed: out of memory"));
        assert!(is_session_error("No capable devices found"));
        assert!(!is_session_error("Invalid argument"));
    }
}
