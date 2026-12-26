//! 硬件加速探测 — 对应 Python `hwaccel.py`（只做探测与命名，不做 GPU 缩放：
//! GPU 缩放在 Rust 版由 SIMD 缩放替代）。

use crate::ffmpeg;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwType {
    Nvidia,
    IntelQsv,
    Cpu,
}

impl HwType {
    pub fn as_str(self) -> &'static str {
        match self {
            HwType::Nvidia => "nvidia",
            HwType::IntelQsv => "intel_qsv",
            HwType::Cpu => "cpu",
        }
    }
}

#[derive(Debug, Clone)]
pub struct HardwareAccelerator {
    pub kind: HwType,
    pub gpu_name: Option<String>,
    /// 完整展示名（日志 / 启动面板）
    pub name: String,
    /// 紧凑展示名（状态栏）
    pub short_name: String,
}

fn clip(text: &str, limit: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= limit {
        return text.to_string();
    }
    let mut s: String = chars[..limit.saturating_sub(1).max(1)].iter().collect();
    s.push('…');
    s
}

fn query_nvidia() -> (Option<String>, bool) {
    let Some(smi) = ffmpeg::which("nvidia-smi") else {
        return (None, false);
    };
    let args: Vec<String> = ["--query-gpu=name", "--format=csv,noheader"]
        .iter()
        .map(|s| s.to_string())
        .collect();
    let out = ffmpeg::run_capture(&smi, &args, Duration::from_secs(5));
    if out.ok() {
        let text = out.stdout_text();
        if let Some(first) = text.lines().map(|l| l.trim()).find(|l| !l.is_empty()) {
            return (Some(first.to_string()), true);
        }
    }
    (None, false)
}

pub fn check_intel_qsv() -> bool {
    let Some(ffmpeg_path) = ffmpeg::which("ffmpeg") else {
        return false;
    };
    let args = vec!["-hwaccels".to_string()];
    let out = ffmpeg::run_capture(&ffmpeg_path, &args, Duration::from_secs(5));
    out.stdout_text().to_lowercase().contains("qsv")
}

fn cpu_name() -> String {
    if let Some(wmic) = ffmpeg::which("wmic") {
        let args: Vec<String> = ["cpu", "get", "name"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let out = ffmpeg::run_capture(&wmic, &args, Duration::from_secs(5));
        if out.ok() {
            if let Some(line) = out
                .stdout_text()
                .lines()
                .map(|l| l.trim().to_string())
                .find(|l| !l.is_empty() && l != "Name")
            {
                return line;
            }
        }
    }
    std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| "Software".into())
}

impl HardwareAccelerator {
    /// 探测：NVIDIA (nvidia-smi) → Intel QSV (ffmpeg -hwaccels) → CPU。
    pub fn detect() -> Self {
        let (gpu_name, is_nvidia) = query_nvidia();
        let kind = if is_nvidia {
            HwType::Nvidia
        } else if check_intel_qsv() {
            HwType::IntelQsv
        } else {
            HwType::Cpu
        };
        let name = match kind {
            HwType::Nvidia => match &gpu_name {
                Some(g) => format!("NV {g}"),
                None => "NVIDIA GPU".into(),
            },
            HwType::IntelQsv => "Intel QuickSync".into(),
            HwType::Cpu => format!("CPU ({})", cpu_name()),
        };
        let short_name = match kind {
            HwType::Nvidia => {
                let mut gpu = gpu_name.clone().unwrap_or_default();
                for token in ["NVIDIA ", "GeForce ", "Laptop ", "GPU "] {
                    gpu = gpu.replace(token, "");
                }
                let mut gpu = gpu.trim().to_string();
                if let Some(stripped) = gpu.strip_suffix(" GPU") {
                    gpu = stripped.trim().to_string();
                }
                let short = if gpu.is_empty() {
                    "NVIDIA".to_string()
                } else {
                    format!("NV {gpu}")
                };
                clip(&short, 16)
            }
            HwType::IntelQsv => "Intel QSV".into(),
            HwType::Cpu => "CPU".into(),
        };
        Self {
            kind,
            gpu_name,
            name,
            short_name,
        }
    }

    /// NVENC 是否可用（Python GUI 头部徽标口径：nvidia 判定）
    pub fn is_nvidia(&self) -> bool {
        self.kind == HwType::Nvidia
    }

    /// 记录当前 ffmpeg 是否存在（供界面/日志）
    pub fn ffmpeg_path() -> Option<PathBuf> {
        ffmpeg::which("ffmpeg")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_returns_consistent_names() {
        let hw = HardwareAccelerator::detect();
        assert!(!hw.name.is_empty());
        assert!(!hw.short_name.is_empty());
        assert!(hw.short_name.chars().count() <= 16);
        assert!(matches!(
            hw.kind,
            HwType::Nvidia | HwType::IntelQsv | HwType::Cpu
        ));
    }

    #[test]
    fn clip_adds_ellipsis_when_over_limit() {
        assert_eq!(clip("abcdef", 6), "abcdef");
        let c = clip("0123456789", 5);
        assert_eq!(c.chars().count(), 5);
        assert!(c.ends_with('…'));
    }
}
