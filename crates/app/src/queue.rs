//! 图片队列模型与格式化工具（对应 Python `gui/models.py` 的 `QueueItem` / `_fmt_size` / `human_size`）。

use flashcomp_core::{CompressionResult, Format};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImgStatus {
    Pending,
    Compressing,
    Done,
    Skipped,
    Failed,
}

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub path: PathBuf,
    pub root: Option<PathBuf>,
    pub fmt: Option<Format>,
    pub size: u64,
    pub status: ImgStatus,
    pub output_size: u64,
    pub output_path: Option<PathBuf>,
    pub error: String,
    pub scale_count: u32,
    pub skip_reason: String,
    pub encoder: String,
}

impl QueueItem {
    pub fn pending(path: PathBuf, root: Option<PathBuf>, fmt: Format, size: u64) -> Self {
        Self {
            path,
            root,
            fmt: Some(fmt),
            size,
            status: ImgStatus::Pending,
            output_size: 0,
            output_path: None,
            error: String::new(),
            scale_count: 0,
            skip_reason: String::new(),
            encoder: String::new(),
        }
    }

    /// 把压缩结果写回队列条目（对齐 Python `_on_item_done`）。
    pub fn apply_result(&mut self, r: &CompressionResult) {
        self.status = if r.success && !r.skipped {
            ImgStatus::Done
        } else if r.skipped {
            ImgStatus::Skipped
        } else {
            ImgStatus::Failed
        };
        self.output_size = r.output_size;
        self.output_path = r.output_path.clone();
        self.error = r.error.clone().unwrap_or_default();
        self.scale_count = r.scale_count;
        self.skip_reason = r.skip_reason.clone().unwrap_or_default();
        self.encoder = r.encoder.clone().unwrap_or_default();
        if self.fmt.is_none() {
            self.fmt = r.fmt;
        }
        if r.original_size > 0 {
            self.size = r.original_size;
        }
    }

    /// 状态列文案（对齐 Python `ImageQueueModel.data` 的状态列逻辑）。
    pub fn status_text(&self) -> String {
        match self.status {
            ImgStatus::Pending => "待处理".into(),
            ImgStatus::Compressing => "压缩中".into(),
            ImgStatus::Done => {
                if self.encoder.is_empty() {
                    "成功".into()
                } else {
                    format!("→{}", self.encoder)
                }
            }
            ImgStatus::Skipped => match self.skip_reason.as_str() {
                "larger" => "跳过(更大)".into(),
                "animated" => "跳过(动图)".into(),
                _ => "跳过".into(),
            },
            ImgStatus::Failed => "失败".into(),
        }
    }

    /// 悬停提示（对齐 Python 的 ToolTipRole）。
    pub fn tooltip(&self) -> String {
        let mut tip = format!("{}", self.path.display());
        if self.status == ImgStatus::Done && self.scale_count > 0 {
            tip.push_str(&format!("\n缩放 {} 次", self.scale_count));
        }
        if !self.error.is_empty() {
            tip.push_str(&format!("\n{}", self.error));
        }
        tip
    }
}

// ---------------------------------------------------------------------- #
//  视频模型（对应 Python `gui/models.py` 的 VideoItem / TargetItem）
// ---------------------------------------------------------------------- #

/// 左侧原始视频行。
#[derive(Debug, Clone)]
pub struct VideoItem {
    pub path: PathBuf,
    pub size: u64,
    /// 探测: 视频编码 (h264/hevc/...)
    pub vcodec: String,
    pub width: u32,
    pub height: u32,
    pub probe_ok: bool,
    pub probe_error: String,
    /// "V1.mp4"（分组后）
    pub target: String,
    /// 待探测/已探测/失败/待合并/合并中/已合并/跳过/组数超限/单组超限/已合并产物
    pub status: String,
}

impl VideoItem {
    pub fn new(path: PathBuf, size: u64) -> Self {
        Self {
            path,
            size,
            vcodec: String::new(),
            width: 0,
            height: 0,
            probe_ok: false,
            probe_error: String::new(),
            target: String::new(),
            status: "待探测".into(),
        }
    }

    /// 视频源表：格式列（扩展名大写）
    pub fn fmt_label(&self) -> String {
        self.path
            .extension()
            .map(|e| e.to_string_lossy().to_uppercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "?".into())
    }

    /// 视频源表：编码列
    pub fn codec_label(&self) -> String {
        if !self.vcodec.is_empty() {
            self.vcodec.clone()
        } else if !self.probe_ok {
            "?".into()
        } else {
            "—".into()
        }
    }

    /// 视频源表：分辨率列
    pub fn resolution_label(&self) -> String {
        if self.probe_ok && self.width > 0 {
            format!("{}×{}", self.width, self.height)
        } else if self.probe_ok {
            "—".into()
        } else {
            "?".into()
        }
    }
}

/// 右侧目标文件行（一组原始视频 → 一个输出文件）。
#[derive(Debug, Clone)]
pub struct TargetItem {
    pub directory: PathBuf,
    pub name: String,
    pub video_count: usize,
    /// 组内原始大小之和（节省率分母）
    pub orig_total: u64,
    /// 合并后实际大小
    pub output_size: u64,
    pub output_path: Option<PathBuf>,
    pub status: String,
    /// 源视频时长之和（秒）
    pub duration_expected: f64,
    /// 成片实际时长（秒）
    pub duration_actual: f64,
}

impl TargetItem {
    pub fn new(
        directory: PathBuf,
        name: String,
        video_count: usize,
        orig_total: u64,
        status: String,
    ) -> Self {
        Self {
            directory,
            name,
            video_count,
            orig_total,
            output_size: 0,
            output_path: None,
            status,
            duration_expected: 0.0,
            duration_actual: 0.0,
        }
    }
}

/// 与 Python `human_size` 一致：0 → `0 B`，其余保留 1 位小数（浮点换算，不丢小数）。
pub fn human_size(n: u64) -> String {
    if n == 0 {
        return "0 B".into();
    }
    let mut v = n as f64;
    for unit in ["B", "KB", "MB", "GB"] {
        if v < 1024.0 || unit == "GB" {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{v:.1} {unit}")
            };
        }
        v /= 1024.0;
    }
    format!("{v:.1} GB")
}

/// 表格体积列口径：0（未知）显示 `—`。
pub fn fmt_size(n: u64) -> String {
    if n == 0 {
        "—".into()
    } else {
        human_size(n)
    }
}

/// 从剪贴板文本解析路径（对齐 Python `parse_paths`：支持带引号路径与空白分隔）。
pub fn parse_paths(text: &str) -> Vec<PathBuf> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' {
            if let Some(end) = chars[i + 1..].iter().position(|&x| x == '"') {
                let s: String = chars[i + 1..i + 1 + end].iter().collect();
                let s = s.trim().trim_matches('\'').trim();
                if !s.is_empty() {
                    out.push(PathBuf::from(s));
                }
                i += end + 2;
                continue;
            }
        }
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && !chars[i].is_whitespace() {
            i += 1;
        }
        let s: String = chars[start..i].iter().collect();
        let s = s.trim().trim_matches('"').trim_matches('\'').trim();
        if !s.is_empty() {
            out.push(PathBuf::from(s));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_size_matches_python() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1024), "1.0 KB");
        assert_eq!(human_size(1024 * 1024 * 3 / 2), "1.5 MB");
        assert_eq!(fmt_size(0), "—");
    }

    #[test]
    fn video_item_labels_match_python_columns() {
        let mut v = VideoItem::new(PathBuf::from("D:/v/clip.MKV"), 123);
        assert_eq!(v.fmt_label(), "MKV");
        assert_eq!(v.codec_label(), "?");
        assert_eq!(v.resolution_label(), "?");
        v.probe_ok = true;
        v.vcodec = "hevc".into();
        v.width = 1920;
        v.height = 1080;
        assert_eq!(v.codec_label(), "hevc");
        assert_eq!(v.resolution_label(), "1920×1080");
        let mut v2 = VideoItem::new(PathBuf::from("D:/v/noext"), 0);
        assert_eq!(v2.fmt_label(), "?");
        v2.probe_ok = true;
        assert_eq!(v2.codec_label(), "—");
        assert_eq!(v2.resolution_label(), "—");
    }

    #[test]
    fn parse_paths_handles_quotes_and_spaces() {
        let v = parse_paths("\"D:/a b/c.png\" D:/x.jpg 'D:/q.png'");
        assert_eq!(
            v,
            vec![
                PathBuf::from("D:/a b/c.png"),
                PathBuf::from("D:/x.jpg"),
                PathBuf::from("D:/q.png"),
            ]
        );
    }

    #[test]
    fn status_text_maps_skip_reasons() {
        let mut it = QueueItem::pending(PathBuf::from("a.png"), None, Format::Png, 10);
        it.status = ImgStatus::Skipped;
        it.skip_reason = "larger".into();
        assert_eq!(it.status_text(), "跳过(更大)");
        it.skip_reason = "animated".into();
        assert_eq!(it.status_text(), "跳过(动图)");
        it.status = ImgStatus::Done;
        it.encoder = "av1".into();
        assert_eq!(it.status_text(), "→av1");
    }
}
