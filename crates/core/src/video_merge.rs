//! 同目录视频合并 + AV1 转码 — 对应 Python `video_merge.py`。
//!
//! 架构：
//!   plan_directory：扫描顶层视频 → ffprobe 探测 → 分辨率容差分组 →
//!     剔除"前期合并产物"(已是 AV1 的 V*.mp4 且同分辨率独苗) → 限制检查 →
//!     编码不一致组标记 mixed（统一规格拼接一次编码）/ 目标已存在跳过。
//!   run_pipeline：阶段1 复制流合并（concat_workers 并发）→ 阶段2 AV1 转码
//!     （transcode_workers 并发，concat 完成即入池）；复制流失败/时长异常
//!     退回 mixed 重编码。
//!   校验：成片视频流时长 vs 源时长之和，偏差超容差 → setpts 重排重转修复；
//!     仍异常记入 duration_issues。
//!
//! 关键经验值：av1_qsv 质量必须 -q:v（CRF→QP 查表换算）；QSV preset veryfast、
//! profile 仅 main；音频码率按声道数放大（2ch 1× / 4ch 1.5× / 6ch 2× / >6ch 2.5×）；
//! normalize_pts 用 setpts=N/fps/TB；混编组用 concat 滤镜逐源统一规格。

use crate::ffmpeg::{self, py_round};
use crate::config::Config;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// 常见视频扩展名（小写，与 Python `VIDEO_EXTS` 一致）
pub const VIDEO_EXTS: &[&str] = &[
    ".mp4", ".mkv", ".mov", ".avi", ".wmv", ".flv", ".webm", ".m4v", ".ts", ".m2ts", ".mpg",
    ".mpeg", ".3gp", ".rmvb", ".vob", ".mts",
];

const ENCODER_FALLBACK_ORDER: [&str; 3] = ["av1_qsv", "libsvtav1", "libaom-av1"];

/// quality（CRF 标度 0-63）→ av1_qsv 的 QP（AV1 0-255）对齐点表
const QSV_QP_TABLE: [(i32, i32); 9] = [
    (18, 11),
    (22, 24),
    (26, 36),
    (30, 49),
    (34, 61),
    (38, 74),
    (42, 86),
    (46, 99),
    (51, 114),
];

/// 声道数 → 音频码率放大系数
const AUDIO_FACTOR_TABLE: [(i32, f64); 4] = [(2, 1.0), (4, 1.5), (6, 2.0), (8, 2.5)];

/// quality → av1_qsv QP：表内线性插值，表外按端段斜率外推并夹到 [1, 255]。
pub fn qsv_qp_for_quality(quality: i32) -> i32 {
    let q = quality.clamp(0, 63);
    let pts = &QSV_QP_TABLE;
    if q <= pts[0].0 {
        let ((q0, p0), (q1, p1)) = (pts[0], pts[1]);
        let v = p0 as f64 + (q - q0) as f64 * (p1 - p0) as f64 / (q1 - q0) as f64;
        return py_round(v).max(1) as i32;
    }
    if q >= pts[pts.len() - 1].0 {
        let ((q0, p0), (q1, p1)) = (pts[pts.len() - 2], pts[pts.len() - 1]);
        let v = p1 as f64 + (q - q1) as f64 * (p1 - p0) as f64 / (q1 - q0) as f64;
        return py_round(v).clamp(1, 255) as i32;
    }
    for w in pts.windows(2) {
        let ((q0, p0), (q1, p1)) = (w[0], w[1]);
        if q0 <= q && q <= q1 {
            let v = p0 as f64 + (q - q0) as f64 * (p1 - p0) as f64 / (q1 - q0) as f64;
            return py_round(v) as i32;
        }
    }
    pts[pts.len() - 1].1
}

/// 按声道数放大音频码率（base 支持 192k / 192K / 192000 / 0.19M；解析失败原样返回）。
pub fn audio_bitrate_for(base: &str, channels: i32) -> String {
    let s = base.trim();
    // 手动解析: 数字 + 可选单位 k/K/m/M
    let mut num_end = 0usize;
    let bytes = s.as_bytes();
    let mut seen_dot = false;
    while num_end < bytes.len() {
        let c = bytes[num_end] as char;
        if c.is_ascii_digit() {
            num_end += 1;
        } else if c == '.' && !seen_dot {
            seen_dot = true;
            num_end += 1;
        } else {
            break;
        }
    }
    if num_end == 0 {
        return base.to_string();
    }
    let Ok(val) = s[..num_end].parse::<f64>() else {
        return base.to_string();
    };
    let unit = s[num_end..].trim().to_lowercase();
    if unit.is_empty() {
    } else if unit == "k" || unit == "m" {
    } else {
        return base.to_string();
    }
    let bps = val
        * match unit.as_str() {
            "k" => 1_000.0,
            "m" => 1_000_000.0,
            _ => 1.0,
        };
    let ch = channels.max(0);
    let mut factor = 1.0;
    let mut matched = false;
    for (limit, f) in AUDIO_FACTOR_TABLE {
        if ch <= limit {
            factor = f;
            matched = true;
            break;
        }
    }
    if !matched {
        factor = AUDIO_FACTOR_TABLE[AUDIO_FACTOR_TABLE.len() - 1].1;
    }
    if factor == 1.0 {
        return base.to_string();
    }
    format!("{}k", py_round(bps * factor / 1000.0))
}

/// 秒 → `M:SS.s` / `H:MM:SS.s`；非正数返回 `—`。
pub fn fmt_duration(sec: f64) -> String {
    if sec <= 0.0 {
        return "—".into();
    }
    let h = (sec / 3600.0).floor() as i64;
    let mut s = sec - h as f64 * 3600.0;
    let m = (s / 60.0).floor() as i64;
    s -= m as f64 * 60.0;
    if h > 0 {
        format!("{h}:{m:02}:{s:04.1}")
    } else {
        format!("{m}:{s:04.1}")
    }
}

#[derive(Debug, Clone, Default)]
pub struct VideoProbe {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub vcodec: String,
    /// 视频流时长（秒，容器时长兜底）；解析失败为 0
    pub duration: f64,
    pub ok: bool,
    pub error: String,
}

#[derive(Debug, Clone, Default)]
pub struct AudioInfo {
    pub has_audio: bool,
    pub codec: String,
    pub channels: i32,
    pub layout: String,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Default)]
pub struct MergeGroup {
    pub width: u32,
    pub height: u32,
    pub videos: Vec<PathBuf>,
    /// 组内源视频时长之和（秒）
    pub duration_sum: f64,
}

#[derive(Debug, Clone, Default)]
pub struct MergeReport {
    pub directory: PathBuf,
    pub total_videos: usize,
    pub groups: usize,
    pub merged: usize,
    pub skipped: usize,
    pub mixed_groups: usize,
    pub already_merged: usize,
    pub outputs: Vec<PathBuf>,
    pub messages: Vec<String>,
    /// 时长异常: (输出, 期望s, 实际s)
    pub duration_issues: Vec<(PathBuf, f64, f64)>,
    /// 时长校验数据: (输出, 期望s, 实际s) —— 含全部正常输出
    pub duration_info: Vec<(PathBuf, f64, f64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Pending,
    ConcatOk,
    ConcatFail,
    Done,
    TranscodeFail,
    Cancelled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Pending => "pending",
            TaskState::ConcatOk => "concat_ok",
            TaskState::ConcatFail => "concat_failed",
            TaskState::Done => "done",
            TaskState::TranscodeFail => "transcode_failed",
            TaskState::Cancelled => "cancelled",
        }
    }
}

/// 一个待合并组（跨目录流水线的调度单元）。
pub struct GroupTask {
    pub directory: PathBuf,
    pub group: MergeGroup,
    pub out_path: PathBuf,
    pub fps: f64,
    pub report: Arc<Mutex<MergeReport>>,
    probe_by_path: HashMap<PathBuf, VideoProbe>,
    tmpdir: PathBuf,
    list_file: PathBuf,
    merged_tmp: PathBuf,
    state: Mutex<TaskState>,
    mixed: AtomicBool,
    /// 复制流产物体检不过被强制改走重编码
    mixed_forced: AtomicBool,
}

impl GroupTask {
    pub fn state(&self) -> TaskState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn set_state(&self, st: TaskState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = st;
    }
    pub fn is_mixed(&self) -> bool {
        self.mixed.load(Ordering::Relaxed)
    }
    pub fn is_mixed_forced(&self) -> bool {
        self.mixed_forced.load(Ordering::Relaxed)
    }
}

/// plan_directory 的产出：报告（共享，流水线会更新）+ 任务列表。
pub struct MergePlan {
    pub report: Arc<Mutex<MergeReport>>,
    pub tasks: Vec<GroupTask>,
}

impl MergePlan {
    pub fn snapshot(&self) -> MergeReport {
        self.report.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn rep_msg(report: &Arc<Mutex<MergeReport>>, msg: impl Into<String>) {
    report
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .messages
        .push(msg.into());
}

type Say<'a> = &'a (dyn Fn(&str) + Sync);
type OnStart<'a> = &'a (dyn Fn(&Path, &str, &str) + Sync);

fn make_tmpdir(fallback_parent: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let base = std::env::temp_dir().join(format!("vmerge_{pid}_{n}"));
    if fs::create_dir_all(&base).is_ok() {
        return base;
    }
    let alt = fallback_parent.join(format!(".vmerge_tmp_{pid}_{n}"));
    let _ = fs::create_dir_all(&alt);
    alt
}

// 全局探测缓存（跨 VideoMerger 实例共享：GUI 预探测 → 合并规划 → 混编音轨探测不重复 spawn ffprobe）。
// 键含文件大小与修改时间（纳秒），文件变化自动失效；命中只需一次轻量 stat。
type ProbeCacheKey = (PathBuf, u64, u128);
static VIDEO_PROBE_CACHE: OnceLock<Mutex<HashMap<ProbeCacheKey, VideoProbe>>> = OnceLock::new();
static AUDIO_PROBE_CACHE: OnceLock<Mutex<HashMap<ProbeCacheKey, AudioInfo>>> = OnceLock::new();

fn probe_cache_key(path: &Path) -> Option<ProbeCacheKey> {
    let m = fs::metadata(path).ok()?;
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    Some((path.to_path_buf(), m.len(), mtime))
}

fn build_small_pool(workers: usize) -> Option<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(workers.max(1).min(32))
        .start_handler(|_| crate::win_perf::boost_current_thread())
        .build()
        .ok()
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn fmt_g(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.6}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

pub struct VideoMerger {
    cfg: Config,
    ffmpeg: Option<PathBuf>,
    ffprobe: Option<PathBuf>,
    encoder_cache: Mutex<Option<Option<String>>>,
    encoders_cache: Mutex<Option<HashSet<String>>>,
}

impl VideoMerger {
    pub fn new(cfg: Config) -> Self {
        Self {
            ffmpeg: ffmpeg::which("ffmpeg"),
            ffprobe: ffmpeg::which("ffprobe"),
            cfg,
            encoder_cache: Mutex::new(None),
            encoders_cache: Mutex::new(None),
        }
    }

    pub fn is_available(&self) -> bool {
        self.ffmpeg.is_some() && self.ffprobe.is_some()
    }

    pub fn ffmpeg_path(&self) -> Option<&Path> {
        self.ffmpeg.as_deref()
    }

    fn encoders_set(&self) -> HashSet<String> {
        let mut g = self.encoders_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = g.as_ref() {
            return set.clone();
        }
        let mut set = HashSet::new();
        if let Some(ff) = &self.ffmpeg {
            let args = vec!["-hide_banner".to_string(), "-encoders".to_string()];
            let out = ffmpeg::run_capture(ff, &args, Duration::from_secs(10));
            for line in out.stdout_text().lines() {
                let parts: Vec<&str> = line.split_whitespace().collect();
                if parts.len() >= 2 {
                    set.insert(parts[1].to_string());
                }
            }
        }
        *g = Some(set.clone());
        set
    }

    pub fn has_encoder(&self, encoder: &str) -> bool {
        self.encoders_set().contains(encoder)
    }

    /// 按配置选用可用 AV1 编码器：encoder → fallback → av1_qsv/libsvtav1/libaom-av1（缓存）。
    pub fn pick_encoder(&self) -> Option<String> {
        let mut g = self.encoder_cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = g.as_ref() {
            return cached.clone();
        }
        let result = if self.ffmpeg.is_none() {
            None
        } else {
            let available = self.encoders_set();
            let vm = &self.cfg.video_merge;
            let mut order: Vec<String> = Vec::new();
            for enc in [&vm.encoder, &vm.fallback_encoder] {
                if !enc.is_empty() && !order.contains(enc) {
                    order.push(enc.clone());
                }
            }
            for enc in ENCODER_FALLBACK_ORDER {
                if !order.iter().any(|e| e == enc) {
                    order.push(enc.to_string());
                }
            }
            order.into_iter().find(|e| available.contains(e))
        };
        *g = Some(result.clone());
        result
    }

    pub fn encoder_display(&self) -> String {
        match self.pick_encoder() {
            None => "无可用 AV1 编码器".into(),
            Some(enc) if enc == "av1_qsv" => "av1_qsv (Intel QSV 硬件)".into(),
            Some(enc) => format!("{enc} (CPU)"),
        }
    }

    // ------------------------------------------------------------------ #
    //  探测
    // ------------------------------------------------------------------ #

    pub fn probe(&self, path: &Path) -> VideoProbe {
        let key = probe_cache_key(path);
        if let Some(k) = key.as_ref() {
            if let Some(cached) = VIDEO_PROBE_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(k)
            {
                return cached.clone();
            }
        }
        let probe = self.probe_uncached(path);
        if let Some(k) = key {
            let mut g = VIDEO_PROBE_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.len() >= 8192 {
                g.clear();
            }
            g.insert(k, probe.clone());
        }
        probe
    }

    fn probe_uncached(&self, path: &Path) -> VideoProbe {
        let mut probe = VideoProbe {
            path: path.to_path_buf(),
            ..Default::default()
        };
        let Some(ffprobe) = &self.ffprobe else {
            probe.error = "ffprobe 不可用".into();
            return probe;
        };
        let args: Vec<String> = vec![
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "v:0".into(),
            "-show_entries".into(),
            "stream=width,height,r_frame_rate,codec_name,duration:format=duration".into(),
            "-of".into(),
            "json".into(),
            path.to_string_lossy().into_owned(),
        ];
        let out = ffmpeg::run_capture(ffprobe, &args, Duration::from_secs(30));
        if out.code != Some(0) {
            let e = out.err_text();
            probe.error = e.chars().take(200).collect();
            return probe;
        }
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&out.stdout_text()) else {
            probe.error = "ffprobe JSON 解析失败".into();
            return probe;
        };
        let stream = data
            .get("streams")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        let as_u64 = |v: Option<&serde_json::Value>| -> u64 {
            match v {
                Some(serde_json::Value::Number(n)) => n.as_u64().or_else(|| n.as_f64().map(|f| f as u64)).unwrap_or(0),
                Some(serde_json::Value::String(s)) => s.trim().parse::<u64>().unwrap_or(0),
                _ => 0,
            }
        };
        let as_str = |v: Option<&serde_json::Value>| -> String {
            match v {
                Some(serde_json::Value::String(s)) => s.clone(),
                _ => String::new(),
            }
        };
        probe.width = as_u64(stream.get("width")) as u32;
        probe.height = as_u64(stream.get("height")) as u32;
        probe.vcodec = as_str(stream.get("codec_name"));
        probe.fps = parse_fps(&as_str(stream.get("r_frame_rate")));
        probe.duration = parse_duration_value(stream.get("duration"));
        if probe.duration <= 0.0 {
            probe.duration = parse_duration_value(data.get("format").and_then(|f| f.get("duration")));
        }
        probe.ok = probe.width > 0 && probe.height > 0;
        if !probe.ok {
            probe.error = "未探测到视频流/分辨率".into();
        }
        probe
    }

    /// ffprobe 读取视频流时长（秒；容器时长兜底）；失败返回 0。
    ///
    /// 单次 ffprobe 同时输出 stream=duration 与 format=duration，首行正数即流时长，
    /// 缺失/异常时取容器时长——相比原来两次 ffprobe 进程少一半启动与 SMB 打开开销。
    pub fn probe_duration(&self, path: &Path) -> f64 {
        let Some(ffprobe) = &self.ffprobe else {
            return 0.0;
        };
        let args: Vec<String> = vec![
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "v:0".into(),
            "-show_entries".into(),
            "stream=duration:format=duration".into(),
            "-of".into(),
            "default=noprint_wrappers=1:nokey=1".into(),
            path.to_string_lossy().into_owned(),
        ];
        let out = ffmpeg::run_capture(ffprobe, &args, Duration::from_secs(30));
        out.stdout_text()
            .lines()
            .map(|l| parse_duration_str(l))
            .find(|d| *d > 0.0)
            .unwrap_or(0.0)
    }

    /// 并行探测多个视频（保留输入顺序，内部走 `probe` 缓存）。
    pub fn probe_many(&self, paths: &[PathBuf], workers: usize) -> Vec<VideoProbe> {
        if paths.len() <= 1 {
            return paths.iter().map(|p| self.probe(p)).collect();
        }
        use rayon::prelude::*;
        let w = workers.max(1).min(16);
        if let Some(pool) = build_small_pool(w) {
            pool.install(|| paths.par_iter().map(|p| self.probe(p)).collect())
        } else {
            paths.iter().map(|p| self.probe(p)).collect()
        }
    }

    /// 并行探测多个文件的音轨信息（保留输入顺序，内部走缓存）。
    pub fn probe_audio_many(&self, paths: &[PathBuf]) -> Vec<AudioInfo> {
        if paths.len() <= 1 {
            return paths.iter().map(|p| self.probe_audio(p)).collect();
        }
        use rayon::prelude::*;
        if let Some(pool) = build_small_pool(paths.len().min(8)) {
            pool.install(|| paths.par_iter().map(|p| self.probe_audio(p)).collect())
        } else {
            paths.iter().map(|p| self.probe_audio(p)).collect()
        }
    }

    /// 探测首个音频流（有无 / 声道 / 布局 / 采样率）；失败按"无音轨"。
    pub fn probe_audio(&self, path: &Path) -> AudioInfo {
        let key = probe_cache_key(path);
        if let Some(k) = key.as_ref() {
            if let Some(cached) = AUDIO_PROBE_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(k)
            {
                return cached.clone();
            }
        }
        let info = self.probe_audio_uncached(path);
        if let Some(k) = key {
            let mut g = AUDIO_PROBE_CACHE
                .get_or_init(|| Mutex::new(HashMap::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if g.len() >= 8192 {
                g.clear();
            }
            g.insert(k, info.clone());
        }
        info
    }

    fn probe_audio_uncached(&self, path: &Path) -> AudioInfo {
        let mut info = AudioInfo::default();
        let Some(ffprobe) = &self.ffprobe else {
            return info;
        };
        let args: Vec<String> = vec![
            "-v".into(),
            "error".into(),
            "-select_streams".into(),
            "a:0".into(),
            "-show_entries".into(),
            "stream=codec_name,channels,channel_layout,sample_rate".into(),
            "-of".into(),
            "json".into(),
            path.to_string_lossy().into_owned(),
        ];
        let out = ffmpeg::run_capture(ffprobe, &args, Duration::from_secs(30));
        if out.code != Some(0) {
            return info;
        }
        let Ok(data) = serde_json::from_str::<serde_json::Value>(&out.stdout_text()) else {
            return info;
        };
        let Some(s) = data
            .get("streams")
            .and_then(|s| s.as_array())
            .and_then(|a| a.first())
        else {
            return info;
        };
        info.has_audio = true;
        info.codec = s.get("codec_name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        info.channels = s
            .get("channels")
            .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|x| x.parse().ok())))
            .unwrap_or(0) as i32;
        info.layout = s.get("channel_layout").and_then(|v| v.as_str()).unwrap_or("").to_string();
        info.sample_rate = s
            .get("sample_rate")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|x| x.parse().ok())))
            .unwrap_or(0) as u32;
        info
    }

    // ------------------------------------------------------------------ #
    //  扫描 & 分组
    // ------------------------------------------------------------------ #

    /// 扫描目录**顶层**视频文件（不递归；隐藏文件跳过；排序输出）。
    pub fn scan_videos(directory: &Path) -> Vec<PathBuf> {
        let mut videos = Vec::new();
        let Ok(rd) = fs::read_dir(directory) else {
            return videos;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_file() {
                continue;
            }
            let lower = name.to_lowercase();
            if VIDEO_EXTS.iter().any(|e| lower.ends_with(e)) {
                videos.push(entry.path());
            }
        }
        videos.sort();
        videos
    }

    fn is_output_name(&self, name: &str) -> bool {
        let vm = &self.cfg.video_merge;
        let prefix = if vm.output_prefix.is_empty() {
            "V"
        } else {
            vm.output_prefix.as_str()
        };
        let ext = vm.output_extension.trim_start_matches('.');
        let ext = if ext.is_empty() { "mp4" } else { ext };
        let lower = name.to_lowercase();
        let pl = prefix.to_lowercase();
        let el = ext.to_lowercase();
        if !lower.starts_with(&pl) {
            return false;
        }
        let rest = &lower[pl.len()..];
        let Some(dot) = rest.rfind('.') else { return false };
        let digits = &rest[..dot];
        let suffix = &rest[dot + 1..];
        !digits.is_empty()
            && digits.chars().all(|c| c.is_ascii_digit())
            && suffix == el
    }

    /// 划出"前期合并产物"：输出命名 + 已是 AV1 + 本目录同分辨率独苗。
    pub fn detect_merged_outputs(
        &self,
        groups: &[MergeGroup],
        probe_by_path: &HashMap<PathBuf, VideoProbe>,
    ) -> Vec<PathBuf> {
        let mut merged = Vec::new();
        for g in groups {
            if g.videos.len() != 1 {
                continue;
            }
            let p = &g.videos[0];
            let Some(pr) = probe_by_path.get(p) else { continue };
            if !pr.ok {
                continue;
            }
            if !self.is_output_name(&file_name(p)) {
                continue;
            }
            if !pr.vcodec.to_lowercase().starts_with("av1") {
                continue;
            }
            merged.push(p.clone());
        }
        merged
    }

    /// 按分辨率分组（宽高差 ≤ tolerance_px 视为同分辨率；按面积降序建组）。
    pub fn group_videos(&self, probes: &[VideoProbe]) -> Vec<MergeGroup> {
        let tol = self.cfg.video_merge.tolerance_px as i64;
        let mut sorted: Vec<&VideoProbe> = probes.iter().collect();
        sorted.sort_by_key(|p| std::cmp::Reverse(p.width as u64 * p.height as u64));
        let mut groups: Vec<MergeGroup> = Vec::new();
        for p in sorted {
            let found = groups.iter_mut().find(|g| {
                (g.width as i64 - p.width as i64).abs() <= tol
                    && (g.height as i64 - p.height as i64).abs() <= tol
            });
            match found {
                Some(g) => g.videos.push(p.path.clone()),
                None => groups.push(MergeGroup {
                    width: p.width,
                    height: p.height,
                    videos: vec![p.path.clone()],
                    duration_sum: 0.0,
                }),
            }
        }
        groups
    }

    // ------------------------------------------------------------------ #
    //  规划
    // ------------------------------------------------------------------ #

    /// 扫描→探测→分组→限制检查，返回共享报告 + 待合并任务。
    pub fn plan_directory(
        &self,
        directory: &Path,
        exclude: Option<&HashSet<PathBuf>>,
        say: Say<'_>,
    ) -> MergePlan {
        let report = Arc::new(Mutex::new(MergeReport {
            directory: directory.to_path_buf(),
            ..Default::default()
        }));

        if !self.is_available() {
            say("FFmpeg/ffprobe 不可用，无法执行视频合并。");
            rep_msg(&report, "FFmpeg/ffprobe 不可用");
            return MergePlan { report, tasks: Vec::new() };
        }

        let vm = &self.cfg.video_merge;
        say(&format!("扫描目录: {}", directory.display()));

        let mut videos = Self::scan_videos(directory);
        if let Some(ex) = exclude {
            let excluded: Vec<&PathBuf> = videos.iter().filter(|v| ex.contains(*v)).collect();
            if !excluded.is_empty() {
                say(&format!(
                    "  按用户选择排除 {} 个视频（如: {}）",
                    excluded.len(),
                    file_name(excluded[0])
                ));
            }
            videos.retain(|v| !ex.contains(v));
        }
        report.lock().unwrap_or_else(|e| e.into_inner()).total_videos = videos.len();
        if videos.is_empty() {
            say("  未发现视频文件，跳过。");
            rep_msg(&report, "无视频文件");
            return MergePlan { report, tasks: Vec::new() };
        }
        say(&format!("  发现 {} 个视频文件", videos.len()));

        let mut probes: Vec<VideoProbe> = Vec::new();
        let workers = self.cfg.io.scan_workers.clamp(1, 16);
        for (v, p) in videos.iter().zip(self.probe_many(&videos, workers)) {
            if p.ok {
                probes.push(p);
            } else {
                say(&format!(
                    "  探测失败，跳过: {} ({})",
                    file_name(v),
                    p.error
                ));
                let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                r.skipped += 1;
                r.messages.push(format!("探测失败: {}", file_name(v)));
            }
        }
        if probes.is_empty() {
            say("  所有视频均无法探测，跳过。");
            return MergePlan { report, tasks: Vec::new() };
        }

        let mut groups = self.group_videos(&probes);
        let probe_by_path: HashMap<PathBuf, VideoProbe> =
            probes.iter().map(|p| (p.path.clone(), p.clone())).collect();

        let done_outputs = self.detect_merged_outputs(&groups, &probe_by_path);
        if !done_outputs.is_empty() {
            let done_set: HashSet<&PathBuf> = done_outputs.iter().collect();
            for g in groups.iter_mut() {
                g.videos.retain(|v| !done_set.contains(v));
            }
            groups.retain(|g| !g.videos.is_empty());
            let names: Vec<String> = done_outputs.iter().take(3).map(|p| file_name(p)).collect();
            let more = if done_outputs.len() > 3 {
                format!(" 等 {} 个", done_outputs.len())
            } else {
                String::new()
            };
            say(&format!(
                "  跳过 {} 个前期合并产物（已是 AV1 成品且无可合并对象）: {}{}",
                done_outputs.len(),
                names.join("、"),
                more
            ));
            let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
            r.already_merged = done_outputs.len();
            r.messages.push(format!("跳过 {} 个已合并产物", done_outputs.len()));
            if groups.is_empty() {
                drop(r);
                say("  其余无可合并的组，跳过。");
                rep_msg(&report, "无待合并组");
                return MergePlan { report, tasks: Vec::new() };
            }
        }

        report.lock().unwrap_or_else(|e| e.into_inner()).groups = groups.len();
        say(&format!("  按分辨率分组: {} 组", groups.len()));
        for g in groups.iter_mut() {
            g.duration_sum = g
                .videos
                .iter()
                .filter_map(|v| probe_by_path.get(v).map(|p| p.duration))
                .sum();
            say(&format!(
                "    {}x{}: {} 个 · 共 {}",
                g.width,
                g.height,
                g.videos.len(),
                fmt_duration(g.duration_sum)
            ));
        }

        // 限制 1: 分辨率组数上限
        if groups.len() > vm.max_output_files as usize {
            say(&format!(
                "  分辨率组数 {} 超过上限 {}，本目录不合并。",
                groups.len(),
                vm.max_output_files
            ));
            rep_msg(
                &report,
                format!("分组数 {} > {}，不合并", groups.len(), vm.max_output_files),
            );
            return MergePlan { report, tasks: Vec::new() };
        }

        // 限制 2: 单组视频数上限
        for g in groups.iter_mut() {
            if g.videos.len() > vm.max_videos_per_group as usize {
                say(&format!(
                    "  组 {}x{} 有 {} 个视频，超过上限 {}，跳过该组。",
                    g.width,
                    g.height,
                    g.videos.len(),
                    vm.max_videos_per_group
                ));
                let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                r.messages.push(format!(
                    "{}x{} 组 {} > {}，跳过",
                    g.width,
                    g.height,
                    g.videos.len(),
                    vm.max_videos_per_group
                ));
                r.skipped += 1;
                g.videos.clear();
            }
        }

        // 构建任务
        let mut tasks: Vec<GroupTask> = Vec::new();
        let mut out_index = 0usize;
        for g in groups.iter() {
            if g.videos.is_empty() {
                continue;
            }
            out_index += 1;
            let out_name = format!("{}{}.{}", vm.output_prefix, out_index, vm.output_extension);
            let out_path = directory.join(&out_name);
            if out_path.exists() && !vm.overwrite_existing {
                say(&format!("  目标文件已存在，跳过: {out_name}"));
                let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                r.skipped += 1;
                r.messages.push(format!("{out_name} 已存在，跳过"));
                continue;
            }
            let vcodes: HashSet<String> = g
                .videos
                .iter()
                .filter_map(|v| probe_by_path.get(v))
                .filter(|p| !p.vcodec.is_empty())
                .map(|p| p.vcodec.clone())
                .collect();
            let mixed = vcodes.len() > 1;
            if mixed {
                let mut sorted: Vec<String> = vcodes.iter().cloned().collect();
                sorted.sort();
                let codec_str = sorted.join(", ");
                if !vm.mixed_codec_merge {
                    say(&format!(
                        "  组 {}x{} 视频编码不一致 ({codec_str})，跳过合并。",
                        g.width, g.height
                    ));
                    let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                    r.messages
                        .push(format!("{}x{} 编码不一致，跳过", g.width, g.height));
                    r.skipped += 1;
                    continue;
                }
                say(&format!(
                    "  组 {}x{} 视频编码不一致 ({codec_str}) → 逐源统一规格后拼接并转 AV1",
                    g.width, g.height
                ));
                let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                r.messages.push(format!(
                    "{}x{} 编码不一致 ({codec_str}) → 统一转码后合并",
                    g.width, g.height
                ));
                r.mixed_groups += 1;
            }
            let fps = g
                .videos
                .iter()
                .filter_map(|v| probe_by_path.get(v))
                .map(|p| p.fps)
                .find(|f| *f > 0.0)
                .unwrap_or(0.0);
            let tmpdir = make_tmpdir(directory);
            let list_file = tmpdir.join("concat.txt");
            let merged_tmp = tmpdir.join("merged.mp4");
            tasks.push(GroupTask {
                directory: directory.to_path_buf(),
                group: g.clone(),
                out_path,
                fps,
                report: report.clone(),
                probe_by_path: probe_by_path.clone(),
                tmpdir,
                list_file,
                merged_tmp,
                state: Mutex::new(TaskState::Pending),
                mixed: AtomicBool::new(mixed),
                mixed_forced: AtomicBool::new(false),
            });
        }
        MergePlan { report, tasks }
    }

    // ------------------------------------------------------------------ #
    //  两级并发流水线
    // ------------------------------------------------------------------ #

    /// 执行所有任务：阶段1 复制流合并（concat_workers）→ 阶段2 AV1 转码
    /// （transcode_workers，concat 完成即入池）。`on_start(目录, 输出名, 阶段)`。
    pub fn run_pipeline(
        &self,
        plans: &[MergePlan],
        say: Say<'_>,
        cancelled: Option<&AtomicBool>,
        on_start: Option<OnStart<'_>>,
    ) {
        let tasks: Vec<&GroupTask> = plans.iter().flat_map(|p| p.tasks.iter()).collect();
        if tasks.is_empty() {
            return;
        }
        let Some(encoder) = self.pick_encoder() else {
            say("无可用 AV1 编码器（av1_qsv / libsvtav1 / libaom-av1 均不可用）。");
            for t in &tasks {
                t.set_state(TaskState::TranscodeFail);
                rep_msg(&t.report, "无可用 AV1 编码器");
            }
            return;
        };
        let vm = &self.cfg.video_merge;
        let cw = (vm.concat_workers as usize).max(1);
        let tw = (vm.transcode_workers as usize).max(1);
        let mut q_desc = format!("质量 {}", vm.quality);
        if encoder == "av1_qsv" {
            q_desc += &format!(" → QSV QP {}", qsv_qp_for_quality(vm.quality));
        }
        say(&format!(
            "  编码器: {}，{}，关键帧 {}s，音频 {} {} {}(2ch 基准，按声道放大)，并发: 合并 {} / 转码 {}",
            self.encoder_display(),
            q_desc,
            fmt_g(vm.keyframe_interval),
            vm.audio_codec,
            vm.audio_profile,
            vm.audio_bitrate,
            cw,
            tw
        ));

        let is_cancelled = || cancelled.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false);

        // 通道/队列全部建在 scope 之外，线程闭包只借用外层局部变量
        let (cat_q_tx, cat_q_rx) = mpsc::channel::<usize>();
        let (enc_tx, enc_rx) = mpsc::channel::<usize>();
        let (cat_done_tx, cat_done_rx) = mpsc::channel::<(usize, bool)>();

        let mut concat_count = 0usize;
        for (i, t) in tasks.iter().enumerate() {
            let t = *t;
            if is_cancelled() {
                t.set_state(TaskState::Cancelled);
                rep_msg(&t.report, "已停止，未处理");
                continue;
            }
            if t.is_mixed() {
                if let Some(cb) = on_start {
                    cb(&t.directory, &file_name(&t.out_path), "transcode");
                }
                let _ = enc_tx.send(i);
            } else {
                let _ = cat_q_tx.send(i);
                concat_count += 1;
            }
        }
        for _ in 0..cw {
            let _ = cat_q_tx.send(usize::MAX);
        }
        let cat_q_rx = Mutex::new(cat_q_rx);
        let enc_rx = Mutex::new(enc_rx);
        let tasks_ref = &tasks;
        let encoder_ref = &encoder;

        std::thread::scope(|s| {
            // 阶段1 线程池
            let mut cat_handles = Vec::new();
            for _ in 0..cw {
                let tx = cat_done_tx.clone();
                let rx = &cat_q_rx;
                cat_handles.push(s.spawn(move || loop {
                    let next = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match next {
                        Ok(usize::MAX) | Err(_) => break,
                        Ok(i) => {
                            let t = &tasks_ref[i];
                            let ok = self.concat_task(t, say);
                            let _ = tx.send((i, ok));
                        }
                    }
                }));
            }

            // 阶段2 线程池
            let mut enc_handles = Vec::new();
            for _ in 0..tw {
                let rx = &enc_rx;
                enc_handles.push(s.spawn(move || loop {
                    let next = {
                        let guard = rx.lock().unwrap_or_else(|e| e.into_inner());
                        guard.recv()
                    };
                    match next {
                        Ok(usize::MAX) | Err(_) => break,
                        Ok(i) => {
                            let t = &tasks_ref[i];
                            let _ = self.transcode_task(t, encoder_ref, say);
                        }
                    }
                }));
            }

            // 调度：concat 完成 → 入转码池 / 失败退回混编重编码
            let mut remaining = concat_count;
            while remaining > 0 {
                let Ok((i, ok)) = cat_done_rx.recv() else {
                    break;
                };
                remaining -= 1;
                let t = &tasks_ref[i];
                let cancelled_now = is_cancelled();
                if !ok && vm.mixed_codec_merge && !cancelled_now {
                    say(&format!(
                        "↩ [{}] 复制流拼接失败 → 退回统一规格重编码",
                        file_name(&t.out_path)
                    ));
                    t.mixed.store(true, Ordering::Relaxed);
                    t.mixed_forced.store(true, Ordering::Relaxed);
                    if let Some(cb) = on_start {
                        cb(&t.directory, &file_name(&t.out_path), "transcode");
                    }
                    let _ = enc_tx.send(i);
                    continue;
                }
                if ok && !cancelled_now {
                    if let Some(cb) = on_start {
                        cb(&t.directory, &file_name(&t.out_path), "transcode");
                    }
                    let _ = enc_tx.send(i);
                } else if t.state() == TaskState::ConcatOk {
                    t.set_state(TaskState::Cancelled);
                    rep_msg(&t.report, "已停止，未转码");
                }
            }
            for _ in 0..tw {
                let _ = enc_tx.send(usize::MAX);
            }
            for h in cat_handles {
                let _ = h.join();
            }
            for h in enc_handles {
                let _ = h.join();
            }
        });

        // 收尾留痕：未产出的任务写明原因
        for t in &tasks {
            if t.state() == TaskState::Done {
                continue;
            }
            let reason = match t.state() {
                TaskState::Pending => "未提交执行",
                TaskState::Cancelled => "已取消(停止)",
                TaskState::ConcatFail => "复制流合并失败",
                TaskState::TranscodeFail => "转码失败",
                TaskState::ConcatOk => "未提交转码",
                TaskState::Done => "",
            };
            let name = file_name(&t.out_path);
            say(&format!("⚠ [{name}] 未产出: {reason}"));
            rep_msg(&t.report, format!("{name} 未产出: {reason}"));
        }
        // 清理临时目录
        for t in &tasks {
            let _ = fs::remove_dir_all(&t.tmpdir);
        }
    }

    fn concat_task(&self, task: &GroupTask, say: Say<'_>) -> bool {
        let g = &task.group;
        let vm = &self.cfg.video_merge;
        let out_name = file_name(&task.out_path);
        let Some(ff) = &self.ffmpeg else {
            task.set_state(TaskState::ConcatFail);
            return false;
        };
        let mut entries = String::new();
        for v in &g.videos {
            let abs = std::path::absolute(v).unwrap_or_else(|_| v.clone());
            let p = abs
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            entries.push_str(&format!("file '{p}'\n"));
        }
        if let Err(e) = fs::write(&task.list_file, entries) {
            task.set_state(TaskState::ConcatFail);
            say(&format!("✗ [{out_name}] 复制流合并失败: {e}"));
            return false;
        }
        say(&format!(
            "  [{out_name}] 复制流合并 ({}x{}, {} 个视频)…",
            g.width,
            g.height,
            g.videos.len()
        ));
        let mut cmd: Vec<String> = vec![
            ff.to_string_lossy().into_owned(),
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];
        if vm.concat_genpts {
            cmd.push("-fflags".into());
            cmd.push("+genpts".into());
        }
        cmd.extend(
            [
                "-f", "concat", "-safe", "0", "-i",
                &task.list_file.to_string_lossy(),
                "-c", "copy",
                &task.merged_tmp.to_string_lossy(),
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        let out = ffmpeg::run_cmd_capture(&cmd, Duration::from_secs(vm.timeout.max(1)));
        if !out.ok() {
            let err = out.err_text();
            let clipped: String = err.chars().take(200).collect();
            say(&format!("✗ [{out_name}] 复制流合并失败: {clipped}"));
            task.set_state(TaskState::ConcatFail);
            rep_msg(&task.report, format!("{out_name} 复制流合并失败"));
            return false;
        }
        if vm.duration_check {
            let expected = g.duration_sum;
            let actual = self.probe_duration(&task.merged_tmp);
            let tol = vm
                .duration_tolerance_min_s
                .max(expected * vm.duration_tolerance_pct / 100.0);
            let broken = actual > 0.0
                && expected > 0.0
                && (actual < expected - tol || actual > expected * 2.0 + tol);
            if broken {
                say(&format!(
                    "⚠ [{out_name}] 复制流拼接产物时长异常（{} / 期望 {}）→ 退回统一规格重编码",
                    fmt_duration(actual),
                    fmt_duration(expected)
                ));
                task.set_state(TaskState::ConcatFail);
                rep_msg(
                    &task.report,
                    format!(
                        "{out_name} 复制流产物时长异常 ({}/{})",
                        fmt_duration(actual),
                        fmt_duration(expected)
                    ),
                );
                return false;
            }
        }
        task.set_state(TaskState::ConcatOk);
        true
    }

    fn task_codecs(task: &GroupTask) -> String {
        let mut names: Vec<String> = task
            .group
            .videos
            .iter()
            .filter_map(|v| task.probe_by_path.get(v))
            .filter(|p| !p.vcodec.is_empty())
            .map(|p| p.vcodec.clone())
            .collect();
        names.sort();
        names.dedup();
        if names.is_empty() {
            "?".into()
        } else {
            names.join(", ")
        }
    }

    fn transcode_task(&self, task: &GroupTask, encoder: &str, say: Say<'_>) -> bool {
        let vm = &self.cfg.video_merge;
        let out_path = &task.out_path;
        let out_name = file_name(out_path);
        if self.ffmpeg.is_none() {
            task.set_state(TaskState::TranscodeFail);
            return false;
        }
        if task.is_mixed() {
            let cause = if task.is_mixed_forced() {
                "复制流产物异常".to_string()
            } else {
                format!("编码不一致 ({})", Self::task_codecs(task))
            };
            say(&format!(
                "  [{out_name}] {cause} → 逐源统一规格后拼接转 AV1 …"
            ));
        } else {
            say(&format!("  [{out_name}] 转码 AV1 …"));
        }
        // 网络输出目录：转码成品先写本地临时目录（+faststart 本地 seek 极快、时长校验本地读），
        // 校验/修复全部通过后再一次性顺序复制到 SMB 目标路径，避免远端随机写与二次回读。
        let stage_local = crate::io_util::is_network_path(out_path);
        let enc_out = if stage_local {
            task.tmpdir.join("encoded_out.mp4")
        } else {
            out_path.clone()
        };

        let mut enc = encoder.to_string();
        let timeout = Duration::from_secs(vm.timeout.max(1));
        let cmd = self.encode_cmd(task, &enc, &enc_out, say);
        let mut out = ffmpeg::run_cmd_capture(&cmd, timeout);
        if !out.ok() {
            let fallback = if enc == "libsvtav1" {
                "libaom-av1"
            } else {
                "libsvtav1"
            };
            if fallback != enc && self.has_encoder(fallback) {
                say(&format!(
                    "⚠ [{out_name}] {enc} 转码失败，回退 {fallback}…"
                ));
                enc = fallback.to_string();
                let cmd2 = self.encode_cmd(task, &enc, &enc_out, say);
                out = ffmpeg::run_cmd_capture(&cmd2, timeout);
            }
        }
        if !out.ok() {
            let err = out.err_text();
            let clipped: String = err.chars().take(200).collect();
            say(&format!("✗ [{out_name}] 转码失败: {clipped}"));
            let _ = fs::remove_file(&enc_out);
            rep_msg(&task.report, format!("{out_name} 转码失败"));
            task.set_state(TaskState::TranscodeFail);
            return false;
        }
        self.verify_and_finish(task, &enc, &enc_out, stage_local, say)
    }

    fn encode_cmd(
        &self,
        task: &GroupTask,
        encoder: &str,
        dst: &Path,
        say: Say<'_>,
    ) -> Vec<String> {
        if task.is_mixed() {
            return self.build_mixed_cmd(task, encoder, dst, say);
        }
        let channels = self.probe_audio(&task.merged_tmp).channels;
        self.build_transcode_cmd(&task.merged_tmp, dst, encoder, task.fps, channels)
    }

    fn verify_and_finish(
        &self,
        task: &GroupTask,
        encoder: &str,
        cur_out: &Path,
        stage_local: bool,
        say: Say<'_>,
    ) -> bool {
        let vm = &self.cfg.video_merge;
        let g = &task.group;
        let out_path = &task.out_path;
        let out_name = file_name(out_path);
        let expected = g.duration_sum;
        let mut actual = if vm.duration_check {
            self.probe_duration(cur_out)
        } else {
            0.0
        };
        if vm.duration_check && expected > 0.0 && actual > 0.0 {
            task.report
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .duration_info
                .push((out_path.clone(), expected, actual));
            let tol = vm
                .duration_tolerance_min_s
                .max(expected * vm.duration_tolerance_pct / 100.0);
            if (actual - expected).abs() > tol {
                say(&format!(
                    "⚠ [{out_name}] 时长异常: 期望 {} / 实际 {}（偏差 {:.1}s > 容差 {:.1}s）",
                    fmt_duration(expected),
                    fmt_duration(actual),
                    (actual - expected).abs(),
                    tol
                ));
                let mut repaired = false;
                if vm.duration_repair {
                    say(&format!("  [{out_name}] 尝试 setpts 重排时间戳修复…"));
                    let (ok, new_actual) =
                        self.repair_timestamps(task, encoder, say, expected, cur_out);
                    repaired = ok;
                    actual = new_actual;
                }
                if !repaired {
                    say(&format!(
                        "✗ {out_name} 时长异常未修复 (期望 {} / 实际 {}) — 请检查该文件",
                        fmt_duration(expected),
                        fmt_duration(actual)
                    ));
                    let mut r = task.report.lock().unwrap_or_else(|e| e.into_inner());
                    r.duration_issues.push((out_path.clone(), expected, actual));
                    r.messages.push(format!(
                        "{out_name} 时长异常: {} / 期望 {}",
                        fmt_duration(actual),
                        fmt_duration(expected)
                    ));
                }
            }
        } else if vm.duration_check {
            say(&format!(
                "  [{out_name}] 时长校验: {} (期望 {})",
                fmt_duration(actual),
                fmt_duration(expected)
            ));
        }
        let size_mb = fs::metadata(cur_out)
            .map(|m| m.len() as f64 / (1024.0 * 1024.0))
            .unwrap_or(0.0);
        if stage_local {
            if let Err(e) = crate::io_util::move_file(cur_out, out_path) {
                say(&format!("✗ [{out_name}] 成品写入目标失败: {e}"));
                rep_msg(&task.report, format!("{out_name} 成品写入目标失败"));
                task.set_state(TaskState::TranscodeFail);
                return false;
            }
        }
        let warn = {
            let r = task.report.lock().unwrap_or_else(|e| e.into_inner());
            if r.duration_issues.iter().any(|(o, _, _)| o == out_path) {
                " ⚠时长异常"
            } else {
                ""
            }
        };
        say(&format!(
            "✓ 完成 → {out_name} ({}x{}, {:.1} MB, {encoder}{warn})",
            g.width, g.height, size_mb
        ));
        task.set_state(TaskState::Done);
        true
    }

    fn repair_timestamps(
        &self,
        task: &GroupTask,
        encoder: &str,
        say: Say<'_>,
        expected: f64,
        cur_out: &Path,
    ) -> (bool, f64) {
        let vm = &self.cfg.video_merge;
        let Some(ff) = &self.ffmpeg else {
            return (false, self.probe_duration(cur_out));
        };
        let repair_tmp = task.tmpdir.join("repair.mp4");
        let cmd: Vec<String> = if task.is_mixed() {
            self.build_mixed_cmd(task, encoder, &repair_tmp, say)
        } else {
            let mut c: Vec<String> = vec![
                ff.to_string_lossy().into_owned(),
                "-y".into(),
                "-hide_banner".into(),
                "-loglevel".into(),
                "error".into(),
            ];
            if vm.concat_genpts {
                c.push("-fflags".into());
                c.push("+genpts".into());
            }
            c.extend(
                [
                    "-f".to_string(),
                    "concat".into(),
                    "-safe".into(),
                    "0".into(),
                    "-i".into(),
                    task.list_file.to_string_lossy().into_owned(),
                    "-map".into(),
                    "0:v:0".into(),
                    "-map".into(),
                    "0:a:0?".into(),
                    "-vf".into(),
                    setpts_filter(task.fps),
                ]
                .into_iter(),
            );
            let ch = self.probe_audio(&task.merged_tmp).channels;
            c.extend(self.encode_args(encoder, task.fps, ch));
            c.push("-movflags".into());
            c.push("+faststart".into());
            c.push(repair_tmp.to_string_lossy().into_owned());
            c
        };
        let out = ffmpeg::run_cmd_capture(&cmd, Duration::from_secs(vm.timeout.max(1)));
        if !out.ok() {
            let err: String = out.err_text().chars().take(160).collect();
            say(&format!("  修复转码失败: {err} — 保留原输出。"));
            return (false, self.probe_duration(cur_out));
        }
        let actual = self.probe_duration(&repair_tmp);
        let tol = vm
            .duration_tolerance_min_s
            .max(expected * vm.duration_tolerance_pct / 100.0);
        if actual <= 0.0 || (actual - expected).abs() > tol {
            say(&format!(
                "  修复后时长仍异常 ({}), 保留原输出。",
                fmt_duration(actual)
            ));
            return (false, self.probe_duration(cur_out));
        }
        let _ = fs::remove_file(cur_out);
        if move_file(&repair_tmp, cur_out).is_err() {
            say("  修复文件替换失败 — 保留原输出。");
            return (false, self.probe_duration(cur_out));
        }
        say(&format!(
            "✓ 修复成功: {} (期望 {})",
            fmt_duration(actual),
            fmt_duration(expected)
        ));
        (true, actual)
    }

    fn mixed_audio_plan(
        &self,
        audio: &[AudioInfo],
        probe_by_path: &HashMap<PathBuf, VideoProbe>,
        paths: &[PathBuf],
    ) -> (bool, String, u32, BTreeMap<usize, f64>) {
        let vm = &self.cfg.video_merge;
        let with_audio: Vec<usize> = audio
            .iter()
            .enumerate()
            .filter(|(_, a)| a.has_audio)
            .map(|(i, _)| i)
            .collect();
        if with_audio.is_empty() {
            return (false, String::new(), 0, BTreeMap::new());
        }
        let (layout, sr) = if !vm.keep_channels {
            ("stereo".to_string(), 48000u32)
        } else {
            let first = &audio[with_audio[0]];
            let layout = if first.layout.is_empty() {
                if first.channels <= 2 {
                    "stereo".to_string()
                } else {
                    "5.1".to_string()
                }
            } else {
                first.layout.clone()
            };
            let sr = if first.sample_rate == 0 {
                48000
            } else {
                first.sample_rate
            };
            (layout, sr)
        };
        let mut silences: BTreeMap<usize, f64> = BTreeMap::new();
        for (i, p) in paths.iter().enumerate() {
            if audio[i].has_audio {
                continue;
            }
            let dur = probe_by_path.get(p).map(|pr| pr.duration).unwrap_or(0.0);
            if dur <= 0.0 {
                return (false, String::new(), 0, BTreeMap::new());
            }
            silences.insert(i, dur);
        }
        (true, layout, sr, silences)
    }

    fn build_mixed_cmd(
        &self,
        task: &GroupTask,
        encoder: &str,
        dst: &Path,
        say: Say<'_>,
    ) -> Vec<String> {
        let vm = &self.cfg.video_merge;
        let g = &task.group;
        let paths = &g.videos;
        let n = paths.len();
        let (w, h) = even_size(g.width, g.height);
        let fps = if task.fps > 0.0 { task.fps } else { 30.0 };
        let audio: Vec<AudioInfo> = self.probe_audio_many(paths);
        let (use_audio, layout, sr, silences) =
            self.mixed_audio_plan(&audio, &task.probe_by_path, paths);
        let channels = audio
            .iter()
            .find(|a| a.has_audio)
            .map(|a| a.channels)
            .unwrap_or(0);
        let out_name = file_name(&task.out_path);
        if !silences.is_empty() {
            say(&format!(
                "  [{out_name}] {} 条源无音轨, 按等长静音补齐",
                silences.len()
            ));
        } else if !use_audio && audio.iter().any(|a| a.has_audio) {
            say(&format!(
                "⚠ [{out_name}] 无音轨源时长不可知, 本组不带音轨"
            ));
        }

        let Some(ff) = &self.ffmpeg else {
            return Vec::new();
        };
        let mut cmd: Vec<String> = vec![
            ff.to_string_lossy().into_owned(),
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
        ];
        if vm.concat_genpts {
            cmd.push("-fflags".into());
            cmd.push("+genpts".into());
        }
        for p in paths {
            cmd.push("-i".into());
            cmd.push(p.to_string_lossy().into_owned());
        }
        // 静音源接在视频输入之后
        let mut silent_in: BTreeMap<usize, usize> = BTreeMap::new();
        for (k, (i, dur)) in silences.iter().enumerate() {
            silent_in.insert(*i, n + k);
            cmd.push("-f".into());
            cmd.push("lavfi".into());
            cmd.push("-t".into());
            cmd.push(format!("{dur:.3}"));
            cmd.push("-i".into());
            cmd.push(format!(
                "anullsrc=channel_layout={layout}:sample_rate={sr}"
            ));
        }

        let mut parts: Vec<String> = Vec::new();
        for i in 0..n {
            parts.push(format!(
                "[{i}:v]scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={},format=yuv420p,setpts=PTS-STARTPTS[v{i}]",
                fmt_g(fps)
            ));
        }
        let mut vconcat = String::new();
        for i in 0..n {
            vconcat.push_str(&format!("[v{i}]"));
        }
        vconcat.push_str(&format!("concat=n={n}:v=1:a=0[vout]"));
        parts.push(vconcat);
        if use_audio {
            for i in 0..n {
                let src = silent_in.get(&i).copied().unwrap_or(i);
                let mut chain = format!(
                    "[{src}:a]aformat=sample_fmts=fltp:sample_rates={sr}:channel_layouts={layout}"
                );
                let vdur = task
                    .probe_by_path
                    .get(&paths[i])
                    .map(|pr| pr.duration)
                    .unwrap_or(0.0);
                if vdur > 0.0 && !silent_in.contains_key(&i) {
                    chain.push_str(&format!(",atrim=0:{vdur:.3},apad,atrim=0:{vdur:.3}"));
                }
                chain.push_str(&format!(",asetpts=PTS-STARTPTS[a{i}]"));
                parts.push(chain);
            }
            let mut aconcat = String::new();
            for i in 0..n {
                aconcat.push_str(&format!("[a{i}]"));
            }
            aconcat.push_str(&format!("concat=n={n}:v=0:a=1[aout]"));
            parts.push(aconcat);
        }
        cmd.push("-filter_complex".into());
        cmd.push(parts.join(";"));
        cmd.push("-map".into());
        cmd.push("[vout]".into());
        if use_audio {
            cmd.push("-map".into());
            cmd.push("[aout]".into());
        }
        cmd.extend(self.encode_args(encoder, fps, if use_audio { channels } else { 0 }));
        cmd.push("-movflags".into());
        cmd.push("+faststart".into());
        cmd.push(dst.to_string_lossy().into_owned());
        cmd
    }

    fn build_transcode_cmd(
        &self,
        src: &Path,
        dst: &Path,
        encoder: &str,
        fps: f64,
        channels: i32,
    ) -> Vec<String> {
        let vm = &self.cfg.video_merge;
        let Some(ff) = &self.ffmpeg else {
            return Vec::new();
        };
        let mut cmd: Vec<String> = vec![
            ff.to_string_lossy().into_owned(),
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "error".into(),
            "-i".into(),
            src.to_string_lossy().into_owned(),
        ];
        if vm.normalize_pts {
            cmd.push("-vf".into());
            cmd.push(setpts_filter(fps));
        }
        cmd.extend(self.encode_args(encoder, fps, channels));
        cmd.push("-movflags".into());
        cmd.push("+faststart".into());
        cmd.push(dst.to_string_lossy().into_owned());
        cmd
    }

    fn encode_args(&self, encoder: &str, fps: f64, channels: i32) -> Vec<String> {
        let vm = &self.cfg.video_merge;
        let mut args: Vec<String> = Vec::new();
        if encoder == "av1_qsv" {
            args.extend(
                [
                    "-c:v".to_string(),
                    encoder.to_string(),
                    "-q:v".to_string(),
                    qsv_qp_for_quality(vm.quality).to_string(),
                ]
                .into_iter(),
            );
        } else {
            let quality_arg = match encoder {
                "libsvtav1" | "libaom-av1" => "-crf",
                _ => "-crf",
            };
            args.extend(
                [
                    "-c:v".to_string(),
                    encoder.to_string(),
                    quality_arg.to_string(),
                    vm.quality.to_string(),
                ]
                .into_iter(),
            );
        }
        let fps_eff = if fps <= 0.0 { 30.0 } else { fps };
        let g = py_round(fps_eff * vm.keyframe_interval.max(1.0)).max(1);
        args.extend(
            ["-g".to_string(), g.to_string(), "-keyint_min".to_string(), g.to_string()]
                .into_iter(),
        );
        if encoder == "av1_qsv" {
            let preset = if vm.qsv_preset.is_empty() {
                "veryfast".to_string()
            } else {
                vm.qsv_preset.clone()
            };
            args.push("-preset".into());
            args.push(preset);
            let prof = vm.qsv_profile.trim().to_lowercase();
            let prof = if prof.is_empty() || prof == "unknown" || prof != "main" {
                ""
            } else {
                prof.as_str()
            };
            if !prof.is_empty() {
                args.push("-profile:v".into());
                args.push(prof.to_string());
            }
        }
        let keep_ch = vm.keep_channels;
        let mut bitrate = vm.audio_bitrate.clone();
        if keep_ch && channels > 2 {
            bitrate = audio_bitrate_for(&bitrate, channels);
        }
        args.extend(
            [
                "-c:a".to_string(),
                vm.audio_codec.clone(),
                "-profile:a".to_string(),
                vm.audio_profile.clone(),
                "-b:a".to_string(),
                bitrate,
            ]
            .into_iter(),
        );
        if !keep_ch {
            args.push("-ac".into());
            args.push("2".into());
        }
        args.push("-sn".into());
        args
    }

    /// 按任务状态累计 merged/skipped 并生成目录摘要（纯文本）。
    pub fn finalize_report(&self, report: &mut MergeReport, tasks: &[GroupTask]) -> String {
        for t in tasks {
            match t.state() {
                TaskState::Done => {
                    report.merged += 1;
                    report.outputs.push(t.out_path.clone());
                }
                TaskState::Pending => {
                    report.skipped += 1;
                    report
                        .messages
                        .push(format!("{} 未处理", file_name(&t.out_path)));
                }
                TaskState::Cancelled | TaskState::TranscodeFail | TaskState::ConcatFail
                | TaskState::ConcatOk => {
                    report.skipped += 1;
                }
            }
        }
        let summary = if report.merged > 0 {
            let extra = if report.mixed_groups > 0 {
                format!("，其中 {} 组编码不一致已统一转码", report.mixed_groups)
            } else {
                String::new()
            };
            let done = if report.already_merged > 0 {
                format!("，{} 个已合并产物未重复处理", report.already_merged)
            } else {
                String::new()
            };
            let outs: Vec<String> = report.outputs.iter().map(|p| file_name(p)).collect();
            format!(
                "✓ 目录合并完成: 成功 {} 组{}{}，输出 {}",
                report.merged,
                if report.skipped > 0 {
                    format!("，跳过 {} 组", report.skipped)
                } else {
                    String::new()
                },
                format!("{extra}{done}"),
                outs.join(", ")
            )
        } else {
            let done = if report.already_merged > 0 {
                format!("（{} 个已合并产物未重复处理）", report.already_merged)
            } else {
                String::new()
            };
            format!("目录合并未产生输出（跳过 {} 组）{}。", report.skipped, done)
        };
        report.messages.push(summary.clone());
        summary
    }

    /// 兼容入口：单目录 规划→流水线→汇总。
    pub fn merge_directory(
        &self,
        directory: &Path,
        say: Say<'_>,
        exclude: Option<&HashSet<PathBuf>>,
        cancelled: Option<&AtomicBool>,
    ) -> MergeReport {
        let plan = self.plan_directory(directory, exclude, say);
        self.run_pipeline(std::slice::from_ref(&plan), say, cancelled, None);
        let mut report = plan.snapshot();
        let summary = self.finalize_report(&mut report, &plan.tasks);
        if report.groups > 0 {
            say("");
            say(&summary);
        }
        report
    }
}

// ---------------------------------------------------------------------- #
//  纯函数工具
// ---------------------------------------------------------------------- #

fn parse_duration_str(s: &str) -> f64 {
    s.trim().parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(0.0)
}

fn parse_duration_value(v: Option<&serde_json::Value>) -> f64 {
    match v {
        Some(serde_json::Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(serde_json::Value::String(s)) => parse_duration_str(s),
        _ => 0.0,
    }
}

/// '30000/1001' → 29.970；'25/1' → 25.0；异常 → 0。
pub fn parse_fps(r_frame_rate: &str) -> f64 {
    let (num_s, den_s) = match r_frame_rate.split_once('/') {
        Some((a, b)) => (a, Some(b)),
        None => (r_frame_rate, None),
    };
    let Ok(num) = num_s.trim().parse::<f64>() else {
        return 0.0;
    };
    let den = match den_s {
        Some(d) if !d.trim().is_empty() => match d.trim().parse::<f64>() {
            Ok(v) => v,
            Err(_) => return 0.0,
        },
        _ => 1.0,
    };
    if den > 0.0 && num > 0.0 {
        // Python round(x, 3)（银行家舍入仅影响极少数边界值，此处常规四舍五入到 3 位）
        ((num / den) * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// yuv420p 要求偶数宽高
pub fn even_size(w: u32, h: u32) -> (u32, u32) {
    ((w - w % 2).max(2), (h - h % 2).max(2))
}

/// 视频时间戳重排滤镜: setpts=N/fps/TB（帧率未知用 FRAME_RATE）。
pub fn setpts_filter(fps: f64) -> String {
    if fps > 0.0 {
        format!("setpts=N/{fps:.5}/TB")
    } else {
        "setpts=N/FRAME_RATE/TB".into()
    }
}

fn move_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            fs::copy(src, dst)?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qsv_qp_table_and_extrapolation() {
        assert_eq!(qsv_qp_for_quality(18), 11);
        assert_eq!(qsv_qp_for_quality(26), 36);
        assert_eq!(qsv_qp_for_quality(30), 49);
        assert_eq!(qsv_qp_for_quality(34), 61);
        assert_eq!(qsv_qp_for_quality(38), 74);
        assert_eq!(qsv_qp_for_quality(51), 114);
        assert_eq!(qsv_qp_for_quality(0), 1);
        assert_eq!(qsv_qp_for_quality(63), 150);
    }

    #[test]
    fn audio_bitrate_scaling() {
        assert_eq!(audio_bitrate_for("192k", 2), "192k");
        assert_eq!(audio_bitrate_for("192k", 6), "384k");
        assert_eq!(audio_bitrate_for("192K", 4), "288k");
        assert_eq!(audio_bitrate_for("192k", 8), "480k");
        assert_eq!(audio_bitrate_for("0.19M", 6), "380k");
        assert_eq!(audio_bitrate_for("abc", 6), "abc");
        assert_eq!(audio_bitrate_for("1000000", 6), "2000k");
    }

    #[test]
    fn duration_formatting() {
        assert_eq!(fmt_duration(0.0), "—");
        assert_eq!(fmt_duration(61.5), "1:01.5");
        assert_eq!(fmt_duration(3661.5), "1:01:01.5");
    }

    #[test]
    fn fps_parsing() {
        assert_eq!(parse_fps("30000/1001"), 29.97);
        assert_eq!(parse_fps("25/1"), 25.0);
        assert_eq!(parse_fps(""), 0.0);
        assert_eq!(parse_fps("garbage"), 0.0);
    }

    #[test]
    fn even_size_and_setpts() {
        assert_eq!(even_size(1918, 1080), (1918, 1080));
        assert_eq!(even_size(1921, 1081), (1920, 1080));
        assert_eq!(setpts_filter(30.0), "setpts=N/30.00000/TB");
        assert_eq!(setpts_filter(0.0), "setpts=N/FRAME_RATE/TB");
    }

    #[test]
    fn output_name_detection() {
        let m = VideoMerger::new(Config::default());
        assert!(m.is_output_name("V1.mp4"));
        assert!(m.is_output_name("v12.MP4"));
        assert!(!m.is_output_name("V1x.mp4"));
        assert!(!m.is_output_name("V.mp4"));
        assert!(!m.is_output_name("V1.mkv"));
    }

    #[test]
    fn grouping_with_tolerance_and_merged_output_detection() {
        let mut cfg = Config::default();
        cfg.video_merge.tolerance_px = 100;
        let m = VideoMerger::new(cfg);
        let mk = |name: &str, w: u32, h: u32, codec: &str| VideoProbe {
            path: PathBuf::from(name),
            width: w,
            height: h,
            vcodec: codec.into(),
            ok: true,
            ..Default::default()
        };
        let probes = vec![
            mk("a.mp4", 1920, 1080, "h264"),
            mk("b.mp4", 1918, 1080, "hevc"),
            mk("c.mp4", 1280, 720, "h264"),
            mk("V1.mp4", 1920, 1080, "av1"),
        ];
        let groups = m.group_videos(&probes);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].width, 1920);
        assert_eq!(groups[0].videos.len(), 3);
        assert_eq!(groups[1].width, 1280);
        let map: HashMap<PathBuf, VideoProbe> =
            probes.into_iter().map(|p| (p.path.clone(), p)).collect();
        let done = m.detect_merged_outputs(&groups, &map);
        assert!(done.is_empty(), "同组有多于 1 个视频时不算成品");
        // 独苗 AV1 成品
        let probes2 = vec![mk("V1.mp4", 1920, 1080, "av1")];
        let groups2 = m.group_videos(&probes2);
        let map2: HashMap<PathBuf, VideoProbe> =
            probes2.into_iter().map(|p| (p.path.clone(), p)).collect();
        let done2 = m.detect_merged_outputs(&groups2, &map2);
        assert_eq!(done2, vec![PathBuf::from("V1.mp4")]);
    }

    #[test]
    fn encode_args_qsv_and_svt() {
        let mut cfg = Config::default();
        cfg.video_merge.quality = 30;
        cfg.video_merge.keep_channels = true;
        let m = VideoMerger::new(cfg);
        let a = m.encode_args("av1_qsv", 30.0, 6);
        let joined = a.join(" ");
        assert!(joined.contains("-c:v av1_qsv -q:v 49"));
        assert!(joined.contains("-g 60 -keyint_min 60"));
        assert!(joined.contains("-preset veryfast"));
        assert!(joined.contains("-profile:v main"));
        assert!(joined.contains("-b:a 384k"));
        assert!(joined.ends_with("-sn"));

        let b = m.encode_args("libsvtav1", 0.0, 2);
        let jb = b.join(" ");
        assert!(jb.contains("-c:v libsvtav1 -crf 30"));
        assert!(jb.contains("-g 60"));
        assert!(jb.contains("-b:a 192k"));
        assert!(!jb.contains("-preset"));

        let mut cfg2 = Config::default();
        cfg2.video_merge.quality = 30;
        cfg2.video_merge.keep_channels = false;
        let m2 = VideoMerger::new(cfg2);
        let c = m2.encode_args("libaom-av1", 24.0, 6);
        let jc = c.join(" ");
        assert!(jc.contains("-ac 2"));
        assert!(jc.contains("-b:a 192k"));
    }

    #[test]
    fn plan_directory_on_empty_dir_reports_no_videos() {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("vmerge_empty_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let m = VideoMerger::new(Config::default());
        let logs: Mutex<Vec<String>> = Mutex::new(Vec::new());
        let say = |s: &str| logs.lock().unwrap().push(s.to_string());
        let plan = m.plan_directory(&dir, None, &say);
        let snap = plan.snapshot();
        assert!(plan.tasks.is_empty());
        assert!(snap.messages.iter().any(|m| m == "无视频文件"));
    }

    /// 真实 ffprobe 探测（本机有 ffmpeg 时执行）：生成 1s testsrc 并探测。
    #[test]
    fn real_ffprobe_probe_and_duration() {
        let m = VideoMerger::new(Config::default());
        if !m.is_available() {
            eprintln!("skip: ffmpeg/ffprobe 不可用");
            return;
        }
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("vmerge_probe_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let sample = dir.join("src.mp4");
        let cmd: Vec<String> = [
            "-y", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i",
            "testsrc=duration=1:size=160x120:rate=30", "-pix_fmt", "yuv420p",
            "-c:v", "libx264",
        ]
        .iter()
        .map(|s| s.to_string())
        .chain(std::iter::once(sample.to_string_lossy().into_owned()))
        .collect();
        let out = ffmpeg::run_capture(m.ffmpeg_path().unwrap(), &cmd, Duration::from_secs(30));
        if !out.ok() {
            eprintln!("skip: 生成测试视频失败: {}", out.err_text());
            return;
        }
        let p = m.probe(&sample);
        assert!(p.ok, "probe 失败: {}", p.error);
        assert_eq!((p.width, p.height), (160, 120));
        assert!((p.fps - 30.0).abs() < 0.01);
        assert_eq!(p.vcodec, "h264");
        let d = m.probe_duration(&sample);
        assert!((d - 1.0).abs() < 0.3, "duration={d}");
        let vids = VideoMerger::scan_videos(&dir);
        assert_eq!(vids, vec![sample.clone()]);
        let a = m.probe_audio(&sample);
        assert!(!a.has_audio);
    }
}
