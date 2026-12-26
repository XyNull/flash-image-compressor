//! UI 与后台线程之间的事件通道。
//!
//! 约定：工作线程只通过 `Sender<AppEvent>` 发事件并发 `ctx.request_repaint()`，
//! 绝不直接触碰 App 状态；UI 线程每帧 `drain` 有限条数，避免一次刷屏卡帧。

use crate::queue::VideoItem;
use crate::theme;
use flashcomp_core::{CompressionResult, Format, MergeReport, VideoProbe};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Ok,
    Warn,
    Error,
}

impl LogLevel {
    pub fn color(self, p: theme::Palette) -> eframe::egui::Color32 {
        match self {
            LogLevel::Info => p.info_text(),
            LogLevel::Ok => theme::OK,
            LogLevel::Warn => theme::WARN,
            LogLevel::Error => theme::ERR,
        }
    }
}

/// 扫描阶段产出的单个图片条目（尚未进入队列模型）。
#[derive(Debug, Clone)]
pub struct ScannedItem {
    pub path: PathBuf,
    pub root: Option<PathBuf>,
    pub fmt: Format,
    pub size: u64,
}

#[derive(Debug)]
pub enum AppEvent {
    /// 扫描线程完成：图片 / 视频 / 合并目录 / 覆盖残留 / 跳过的非媒体数 / 不存在的输入路径数
    ScanFinished {
        items: Vec<ScannedItem>,
        videos: Vec<VideoItem>,
        merge_dirs: Vec<PathBuf>,
        leftover: Vec<CompressionResult>,
        skipped: usize,
        missing: usize,
    },
    /// 单张图片压缩完成
    CompressItem {
        root: Option<PathBuf>,
        result: CompressionResult,
    },
    /// 整批压缩（含覆盖阶段）结束
    CompressFinished {
        processed: usize,
        cancelled: bool,
        elapsed: f32,
    },
    /// ffprobe 探测单个视频完成
    ProbeDone { probe: VideoProbe },
    /// 本轮探测全部结束
    ProbeFinished,
    /// 合并前复查（磁盘 vs 列表）完成
    RefreshDone {
        found: Vec<VideoItem>,
        missing: Vec<PathBuf>,
    },
    /// 合并流水线：某目录开始规划
    MergeDirStarted { dir: PathBuf },
    /// 合并流水线：某子任务开跑（concat / transcode）
    MergeTaskStarted {
        directory: PathBuf,
        name: String,
        phase: String,
    },
    /// 合并流水线：某目录收尾（含最终报告）
    MergeDirDone { report: MergeReport },
    /// 合并线程结束
    MergeFinished,
    /// 恢复覆盖线程结束
    RedoFinished {
        moved: u32,
        deleted: u32,
        failed: u32,
    },
    /// 展示 + 落盘日志
    Log { level: LogLevel, text: String },
}
