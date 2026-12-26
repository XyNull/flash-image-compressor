//! 主窗口（egui / eframe 0.38）— 完整版：
//! 头部（硬件徽标 + CPU 功耗）/ 工具栏 / 模式行 / 图片队列表格 / 视频合并流图 /
//! 运行日志 / 底部进度统计 / 设置对话框 / 拖放粘贴 / 主题切换 / 确认模态。
//!
//! 流程对齐 Python 主窗口：一键开始 = 压缩待处理图片 → 合并前复查 → 探测 → 合并；
//! 仅压缩图片 = 只跑压缩；合并视频 = 仅跑合并；恢复覆盖 = 执行 compressed/ 残留覆盖。

use crate::events::{AppEvent, LogLevel};
use crate::flow::{self, FlowAction, FlowState};
use crate::queue::{fmt_size, human_size, parse_paths, ImgStatus, QueueItem, TargetItem, VideoItem};
use crate::settings::{self, SettingsAction, SettingsState};
use crate::theme::{self, Palette, ThemeMode, ACCENT_DOT, ERR, OK, RUN, WARN};
use crate::worker;
use eframe::egui::{self, Align, Color32, Layout, RichText, Sense, Stroke};
use egui_extras::{Column, TableBuilder};
use flashcomp_core::{
    CompressJob, CompressionResult, Config, HardwareAccelerator, Logger, MergeReport, VideoMerger,
    VideoProbe,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_LOGS: usize = 3000;
/// 日志面板一次性渲染的最大行数（更早的仍在 `logs` 里，只影响显示）
const VISIBLE_LOGS: usize = 400;
const MAX_EVENTS_PER_FRAME: usize = 400;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    Subdir,
    Overwrite,
}

impl OutputMode {
    fn label(self) -> &'static str {
        match self {
            OutputMode::Subdir => "子目录",
            OutputMode::Overwrite => "覆盖",
        }
    }
}

#[derive(Debug, Clone)]
struct LogEntry {
    ts: String,
    level: LogLevel,
    text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    Overwrite { pending: usize, do_merge: bool },
    ClearAll,
    SwitchOverwrite,
    RestoreOverwrite { count: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowMenu {
    RemoveSelected,
    OpenContaining,
    RetryFailed,
}

/// 中央主区标签页：图片列表 / 视频合并流图。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MainTab {
    Images,
    Videos,
}

impl MainTab {
    fn as_str(self) -> &'static str {
        match self {
            MainTab::Images => "images",
            MainTab::Videos => "videos",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "videos" => MainTab::Videos,
            _ => MainTab::Images,
        }
    }

    fn toggled(self) -> Self {
        match self {
            MainTab::Images => MainTab::Videos,
            MainTab::Videos => MainTab::Images,
        }
    }
}

/// 纯视频扫描完成后的落点标签：当前图片列表为空且队列里有视频时，切到视频标签。
fn tab_after_scan(current: MainTab, has_images: bool, has_videos: bool) -> MainTab {
    if !has_images && has_videos {
        MainTab::Videos
    } else {
        current
    }
}

pub struct App {
    cfg: Config,
    config_path: PathBuf,
    logger: Arc<Logger>,
    theme: ThemeMode,
    tab: MainTab,
    mode: OutputMode,

    items: Vec<QueueItem>,
    selected: BTreeSet<usize>,

    // --- 视频合并 ---
    videos: Vec<VideoItem>,
    targets: Vec<TargetItem>,
    video_links: Vec<(Vec<usize>, usize)>,
    merge_dirs: Vec<PathBuf>,
    merge_excluded: HashSet<PathBuf>,
    leftover: Vec<CompressionResult>,
    leftover_seen: HashSet<PathBuf>,
    flow: FlowState,

    logs: VecDeque<LogEntry>,

    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    ctx: egui::Context,

    scanning: bool,
    probing: bool,
    busy: bool,
    cancel: Arc<AtomicBool>,

    total: usize,
    done: usize,
    elapsed: f32,
    /// 本批次输出目录（打开输出目录用；按出现顺序去重）
    batch_dirs: Vec<PathBuf>,

    merge_after_compress: bool,
    probe_then_merge: bool,

    confirm: Option<Confirm>,
    settings: Option<SettingsState>,
    pending_initial: Option<Vec<PathBuf>>,

    // --- 硬件 ---
    hw_nvenc: bool,
    hw_qsv: bool,
    power_watts: Option<f64>,
    last_power_poll: Instant,
}

impl App {
    #![allow(clippy::too_many_arguments)]
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        cfg: Config,
        config_path: PathBuf,
        initial: Vec<PathBuf>,
        cfg_err: Option<String>,
    ) -> Self {
        setup_fonts(&cc.egui_ctx);

        let app_dir = config_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let state_path = app_dir.join("gui_state.json");
        let gui_state = std::fs::read_to_string(&state_path)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
        let theme = gui_state
            .as_ref()
            .and_then(|v| v.get("theme"))
            .and_then(|t| t.as_str())
            .map(ThemeMode::from_str)
            .unwrap_or(ThemeMode::Dark);
        let initial_tab = gui_state
            .as_ref()
            .and_then(|v| v.get("tab"))
            .and_then(|t| t.as_str())
            .map(MainTab::from_str)
            .unwrap_or(MainTab::Images);
        theme::apply(&cc.egui_ctx, theme);

        let log_dir = {
            let p = PathBuf::from(&cfg.logging.log_dir);
            if p.is_absolute() {
                p
            } else {
                app_dir.join(p)
            }
        };
        let logger = Arc::new(Logger::new(log_dir));
        let mode = if cfg.output.default_mode == "overwrite" {
            OutputMode::Overwrite
        } else {
            OutputMode::Subdir
        };
        let mut app = Self::with_parts(
            cc.egui_ctx.clone(),
            cfg,
            config_path,
            logger,
            theme,
            mode,
            initial,
            cfg_err,
        );
        app.tab = initial_tab;
        let perf = flashcomp_core::win_perf::boost_process();
        app.logger.info(&perf);
        app.push_log(LogLevel::Info, perf);
        app
    }

    fn with_parts(
        ctx: egui::Context,
        cfg: Config,
        config_path: PathBuf,
        logger: Arc<Logger>,
        theme: ThemeMode,
        mode: OutputMode,
        initial: Vec<PathBuf>,
        cfg_err: Option<String>,
    ) -> Self {
        let (tx, rx) = channel();
        let hw = HardwareAccelerator::detect();
        let hw_nvenc = hw.is_nvidia();
        let hw_qsv = flashcomp_core::hwaccel::check_intel_qsv();
        let power_watts = flashcomp_core::hwinfo_power::read_cpu_package_watts();
        let mut app = Self {
            cfg,
            config_path,
            logger,
            theme,
            tab: MainTab::Images,
            mode,
            items: Vec::new(),
            selected: BTreeSet::new(),
            videos: Vec::new(),
            targets: Vec::new(),
            video_links: Vec::new(),
            merge_dirs: Vec::new(),
            merge_excluded: HashSet::new(),
            leftover: Vec::new(),
            leftover_seen: HashSet::new(),
            flow: FlowState::default(),
            logs: VecDeque::new(),
            tx,
            rx,
            ctx,
            scanning: false,
            probing: false,
            busy: false,
            cancel: Arc::new(AtomicBool::new(false)),
            total: 0,
            done: 0,
            elapsed: 0.0,
            batch_dirs: Vec::new(),
            merge_after_compress: true,
            probe_then_merge: false,
            confirm: None,
            settings: None,
            pending_initial: if initial.is_empty() {
                None
            } else {
                Some(initial)
            },
            hw_nvenc,
            hw_qsv,
            power_watts,
            last_power_poll: Instant::now(),
        };
        let cfg_display = app.config_path.display().to_string();
        if let Some(e) = cfg_err {
            app.push_log(
                LogLevel::Error,
                format!("配置加载失败，已使用默认配置: {e}"),
            );
        } else {
            app.push_log(LogLevel::Info, format!("配置已加载: {cfg_display}"));
        }
        let workers = worker::worker_count(&app.cfg);
        app.push_log(
            LogLevel::Info,
            format!(
                "并行线程: {workers} · 输出模式: {} · 硬件: {}",
                app.mode.label(),
                hw.name
            ),
        );
        app
    }

    // ------------------------------------------------------------------ #
    //  日志 / 动作
    // ------------------------------------------------------------------ #

    fn push_log(&mut self, level: LogLevel, text: impl Into<String>) {
        let ts = chrono::Local::now().format("%H:%M:%S").to_string();
        if self.logs.len() >= MAX_LOGS {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry {
            ts,
            level,
            text: text.into(),
        });
    }

    fn save_gui_state(&self) {
        let Some(dir) = self.config_path.parent() else {
            return;
        };
        let state = serde_json::json!({
            "theme": self.theme.as_str(),
            "tab": self.tab.as_str(),
        });
        let _ = std::fs::write(dir.join("gui_state.json"), state.to_string());
    }

    fn toggle_theme(&mut self) {
        self.theme = self.theme.toggled();
        theme::apply(&self.ctx, self.theme);
        self.save_gui_state();
    }

    fn set_tab(&mut self, tab: MainTab) {
        if self.tab != tab {
            self.tab = tab;
            self.save_gui_state();
        }
    }

    fn open_with_default_app(&mut self, path: &Path) {
        if let Err(e) = flashcomp_core::open_with_shell(path) {
            self.push_log(LogLevel::Warn, format!("无法打开 {}: {e}", path.display()));
        }
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，请等待当前批次完成。");
            return;
        }
        if self.scanning {
            self.push_log(LogLevel::Warn, "正在扫描中，请稍候…");
            return;
        }
        let valid: Vec<PathBuf> = paths.into_iter().filter(|p| p.exists()).collect();
        if valid.is_empty() {
            self.push_log(LogLevel::Warn, "路径不存在，已忽略。");
            return;
        }
        let existing: HashSet<PathBuf> = self.items.iter().map(|i| i.path.clone()).collect();
        self.scanning = true;
        self.push_log(
            LogLevel::Info,
            format!("正在扫描 {} 个路径…", valid.len()),
        );
        worker::spawn_scan(
            valid,
            existing,
            self.cfg.io.scan_workers,
            self.leftover_seen.clone(),
            self.tx.clone(),
            self.ctx.clone(),
        );
    }

    fn pick_files(&mut self) {
        if self.busy || self.scanning {
            return;
        }
        let picked = rfd::FileDialog::new()
            .add_filter(
                "图片",
                &[
                    "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "avif", "heic",
                ],
            )
            .add_filter(
                "视频",
                &[
                    "mp4", "mkv", "mov", "avi", "wmv", "flv", "webm", "m4v", "ts", "m2ts", "mpg",
                    "mpeg", "3gp", "rmvb", "vob", "mts",
                ],
            )
            .pick_files();
        if let Some(files) = picked {
            self.add_paths(files);
        }
    }

    fn pick_folder(&mut self) {
        if self.busy || self.scanning {
            return;
        }
        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
            self.add_paths(vec![dir]);
        }
    }

    fn pending_indices(&self) -> Vec<usize> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, it)| matches!(it.status, ImgStatus::Pending | ImgStatus::Failed))
            .map(|(i, _)| i)
            .collect()
    }

    fn start_common(&mut self, do_merge: bool) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，请等待完成。");
            return;
        }
        if self.scanning {
            self.push_log(LogLevel::Warn, "正在扫描文件，请稍候…");
            return;
        }
        if self.probing {
            self.push_log(LogLevel::Warn, "正在探测视频，请稍候…");
            return;
        }
        let pending = self.pending_indices();
        if pending.is_empty() && (!do_merge || self.merge_dirs.is_empty()) {
            self.push_log(
                LogLevel::Warn,
                "列表为空 — 请先拖入包含图片或视频的目录。",
            );
            return;
        }
        if self.mode == OutputMode::Overwrite && !pending.is_empty() {
            self.confirm = Some(Confirm::Overwrite {
                pending: pending.len(),
                do_merge,
            });
            return;
        }
        self.begin_batch(pending, do_merge);
    }

    fn begin_batch(&mut self, pending: Vec<usize>, do_merge: bool) {
        self.merge_after_compress = do_merge;
        if !pending.is_empty() {
            self.begin_compress(pending);
        } else if do_merge {
            self.start_merge();
        }
    }

    fn begin_compress(&mut self, idxs: Vec<usize>) {
        if idxs.is_empty() {
            return;
        }
        self.cancel.store(false, Ordering::Relaxed);
        self.busy = true;
        self.total = idxs.len();
        self.done = 0;
        self.elapsed = 0.0;
        self.batch_dirs.clear();

        let mut jobs = Vec::with_capacity(idxs.len());
        for &i in &idxs {
            let it = &mut self.items[i];
            it.status = ImgStatus::Compressing;
            it.output_size = 0;
            it.output_path = None;
            it.error.clear();
            it.skip_reason.clear();
            it.scale_count = 0;
            jobs.push(CompressJob {
                path: it.path.clone(),
                root: it.root.clone(),
                known_fmt: it.fmt,
                known_size: if it.size > 0 { Some(it.size) } else { None },
            });
        }
        let overwrite_mode = self.mode == OutputMode::Overwrite;
        worker::spawn_compress(
            self.cfg.clone(),
            overwrite_mode,
            jobs,
            self.cancel.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            self.logger.clone(),
        );
    }

    fn stop_compress(&mut self) {
        if !self.busy {
            return;
        }
        self.cancel.store(true, Ordering::Relaxed);
        self.push_log(
            LogLevel::Warn,
            "正在停止… (已开始的任务会完成)",
        );
    }

    /// 视频合并入口：先复查（磁盘 vs 列表）再探测再合并。
    fn start_merge(&mut self) {
        self.busy = true;
        self.cancel.store(false, Ordering::Relaxed);
        self.push_log(LogLevel::Info, "视频合并中…");
        let dirs = self.merge_dirs.clone();
        let known: HashSet<PathBuf> = self.videos.iter().map(|v| v.path.clone()).collect();
        let exclude = self.merge_excluded.clone();
        worker::spawn_refresh(dirs, known, exclude, self.tx.clone(), self.ctx.clone());
    }

    fn launch_merge(&mut self) {
        if self.cancel.load(Ordering::Relaxed) {
            self.busy = false;
            self.push_log(LogLevel::Warn, "已停止 — 未执行视频合并");
            return;
        }
        worker::spawn_merge(
            self.cfg.clone(),
            self.merge_dirs.clone(),
            self.merge_excluded.clone(),
            self.cancel.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            self.logger.clone(),
        );
    }

    fn start_probe(&mut self, paths: Vec<PathBuf>) {
        if paths.is_empty() {
            return;
        }
        self.probing = true;
        worker::spawn_probe(
            paths,
            self.cfg.clone(),
            self.cancel.clone(),
            self.tx.clone(),
            self.ctx.clone(),
        );
    }

    fn merge_only(&mut self) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，请等待完成。");
            return;
        }
        if self.merge_dirs.is_empty() {
            self.push_log(
                LogLevel::Warn,
                "没有可合并的目录 — 请先拖入包含视频的文件夹。",
            );
            return;
        }
        self.merge_after_compress = true;
        self.set_tab(MainTab::Videos);
        self.start_merge();
    }

    fn request_redo(&mut self) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，请等待当前批次完成。");
            return;
        }
        if self.leftover.is_empty() {
            return;
        }
        self.confirm = Some(Confirm::RestoreOverwrite {
            count: self.leftover.len(),
        });
    }

    fn begin_redo(&mut self) {
        if self.leftover.is_empty() {
            return;
        }
        self.busy = true;
        self.cancel.store(false, Ordering::Relaxed);
        worker::spawn_redo(
            self.leftover.clone(),
            self.cfg.clone(),
            self.tx.clone(),
            self.ctx.clone(),
            self.logger.clone(),
        );
    }

    fn remove_selected(&mut self) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，无法移除。");
            return;
        }
        if self.selected.is_empty() {
            return;
        }
        let sel = std::mem::take(&mut self.selected);
        let before = self.items.len();
        let mut idx = 0usize;
        self.items.retain(|_| {
            let keep = !sel.contains(&idx);
            idx += 1;
            keep
        });
        let removed = before - self.items.len();
        if removed > 0 {
            self.push_log(LogLevel::Info, format!("已移除 {removed} 项"));
        }
    }

    fn do_clear_all(&mut self) {
        let n_img = self.items.len();
        let n_vid = self.videos.len();
        if n_img == 0 && n_vid == 0 {
            self.push_log(LogLevel::Info, "列表已经是空的。");
            return;
        }
        self.items.clear();
        self.videos.clear();
        self.targets.clear();
        self.video_links.clear();
        self.merge_dirs.clear();
        self.merge_excluded.clear();
        self.leftover.clear();
        self.leftover_seen.clear();
        self.flow = FlowState::default();
        self.selected.clear();
        self.batch_dirs.clear();
        self.total = 0;
        self.done = 0;
        self.elapsed = 0.0;
        self.push_log(
            LogLevel::Ok,
            format!("已清空列表（图片 {n_img}、视频 {n_vid}），文件未删除。"),
        );
    }

    fn retry_failed(&mut self) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，请等待完成。");
            return;
        }
        let failed: Vec<usize> = self
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.status == ImgStatus::Failed)
            .map(|(i, _)| i)
            .collect();
        if failed.is_empty() {
            return;
        }
        for &i in &failed {
            self.items[i].status = ImgStatus::Pending;
            self.items[i].error.clear();
        }
        self.push_log(LogLevel::Info, format!("重试 {} 个失败项…", failed.len()));
        self.start_common(true);
    }

    fn request_mode(&mut self, m: OutputMode) {
        if self.mode == m {
            return;
        }
        if m == OutputMode::Overwrite {
            self.confirm = Some(Confirm::SwitchOverwrite);
            return;
        }
        self.set_mode(m);
    }

    fn set_mode(&mut self, m: OutputMode) {
        self.mode = m;
        self.push_log(
            if m == OutputMode::Overwrite {
                LogLevel::Warn
            } else {
                LogLevel::Info
            },
            format!("输出模式: {}（对下一批次生效）", m.label()),
        );
    }

    fn open_output_dir(&mut self) {
        match self.batch_dirs.last().cloned() {
            Some(dir) => self.open_with_default_app(&dir),
            None => self.push_log(LogLevel::Warn, "本批次还没有输出目录。"),
        }
    }

    fn open_settings(&mut self) {
        self.settings = Some(SettingsState::new(&self.cfg));
    }

    fn apply_settings(&mut self, draft: Config) {
        let updates = settings::collect_updates(&draft);
        match flashcomp_core::update_config_file(&self.config_path, &updates) {
            Ok(written) => {
                let missing = updates.len().saturating_sub(written.len());
                if missing > 0 {
                    self.push_log(
                        LogLevel::Warn,
                        format!("部分配置未写入（{missing} 项未在文件中找到对应键）"),
                    );
                }
                match flashcomp_core::load_config(&self.config_path) {
                    Ok(cfg) => {
                        self.cfg = cfg;
                        self.mode = if self.cfg.output.default_mode == "overwrite" {
                            OutputMode::Overwrite
                        } else {
                            OutputMode::Subdir
                        };
                        self.ctx.send_viewport_cmd(egui::ViewportCommand::Title(
                            self.cfg.ui.title.clone(),
                        ));
                        self.push_log(LogLevel::Ok, "配置已保存 — 下批次生效");
                        self.logger.info("配置已保存");
                    }
                    Err(e) => self.push_log(LogLevel::Error, format!("重新加载配置失败: {e}")),
                }
            }
            Err(e) => self.push_log(LogLevel::Error, format!("配置保存失败: {e}")),
        }
    }

    /// 从合并列表移除源视频（标记排除、不删文件）。
    fn remove_video(&mut self, idx: usize) {
        if self.busy {
            self.push_log(LogLevel::Warn, "正在处理中，无法移除。");
            return;
        }
        if let Some(v) = self.videos.get(idx) {
            let path = v.path.clone();
            let name = path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            self.merge_excluded.insert(path);
            self.videos.remove(idx);
            self.regroup();
            self.push_log(
                LogLevel::Warn,
                format!(
                    "已从合并列表移除 {name}（不会删除文件；重新扫描也不会加回，重启程序可清空排除）"
                ),
            );
        }
    }

    /// 按目录对已探测视频分组 → 生成 V1/V2 目标预览（与合并器同一判据）。
    fn regroup(&mut self) {
        let merger = VideoMerger::new(self.cfg.clone());
        let vm = self.cfg.video_merge.clone();

        let mut by_dir: BTreeMap<PathBuf, Vec<usize>> = BTreeMap::new();
        for (i, v) in self.videos.iter_mut().enumerate() {
            if !v.probe_ok {
                continue;
            }
            if !v.path.exists() {
                // 源文件已被删除: 不参与分组
                if !v.target.is_empty() {
                    v.target.clear();
                }
                continue;
            }
            by_dir
                .entry(v.path.parent().map(Path::to_path_buf).unwrap_or_default())
                .or_default()
                .push(i);
        }

        let mut targets: Vec<TargetItem> = Vec::new();
        let mut links: Vec<(Vec<usize>, usize)> = Vec::new();
        let mut done_count = 0usize;
        let mut updates: Vec<(usize, String, String)> = Vec::new();

        for (d, idxs) in &by_dir {
            let probes: Vec<VideoProbe> = idxs
                .iter()
                .map(|&i| {
                    let v = &self.videos[i];
                    VideoProbe {
                        path: v.path.clone(),
                        width: v.width,
                        height: v.height,
                        vcodec: v.vcodec.clone(),
                        ok: true,
                        ..Default::default()
                    }
                })
                .collect();
            let mut groups = merger.group_videos(&probes);
            let probe_map: HashMap<PathBuf, VideoProbe> = probes
                .iter()
                .map(|p| (p.path.clone(), p.clone()))
                .collect();
            let done_paths = merger.detect_merged_outputs(&groups, &probe_map);
            if !done_paths.is_empty() {
                let done_set: HashSet<&PathBuf> = done_paths.iter().collect();
                for &i in idxs.iter() {
                    if done_set.contains(&self.videos[i].path) {
                        updates.push((i, String::new(), "已合并产物".into()));
                    }
                }
                done_count += done_paths.len();
                for g in groups.iter_mut() {
                    g.videos.retain(|p| !done_set.contains(p));
                }
                groups.retain(|g| !g.videos.is_empty());
            }
            let over_groups = groups.len() > vm.max_output_files as usize;
            let mut out_index = 0usize;
            for g in &groups {
                let over_count = g.videos.len() > vm.max_videos_per_group as usize;
                if !over_count {
                    out_index += 1;
                }
                let name = format!("{}{}.{}", vm.output_prefix, out_index, vm.output_extension);
                let mut total = 0u64;
                let mut src_rows: Vec<usize> = Vec::new();
                for p in &g.videos {
                    if let Some(&vi) = idxs.iter().find(|&&i| self.videos[i].path == *p) {
                        total += self.videos[vi].size;
                        let (tgt_label, st) = if over_groups {
                            ("—".to_string(), "组数超限")
                        } else if over_count {
                            (name.clone(), "单组超限")
                        } else {
                            (name.clone(), "待合并")
                        };
                        updates.push((vi, tgt_label, st.to_string()));
                        src_rows.push(vi);
                    }
                }
                let tgt_row = targets.len();
                let st = if over_groups {
                    "组数超限"
                } else if over_count {
                    "单组超限"
                } else {
                    "待合并"
                };
                targets.push(TargetItem::new(
                    d.clone(),
                    name,
                    g.videos.len(),
                    total,
                    st.to_string(),
                ));
                links.push((src_rows, tgt_row));
            }
        }

        // 保留旧状态（已合并/时长异常）
        let old: HashMap<(PathBuf, String), TargetItem> = self
            .targets
            .iter()
            .map(|t| ((t.directory.clone(), t.name.clone()), t.clone()))
            .collect();
        for t in targets.iter_mut() {
            if let Some(prev) = old.get(&(t.directory.clone(), t.name.clone())) {
                if prev.status == "已合并" || prev.status == "时长异常" {
                    t.status = prev.status.clone();
                    t.output_size = prev.output_size;
                    t.output_path = prev.output_path.clone();
                    t.duration_expected = prev.duration_expected;
                    t.duration_actual = prev.duration_actual;
                }
            }
        }
        for (i, target, st) in updates {
            self.videos[i].target = target;
            self.videos[i].status = st;
        }
        self.targets = targets;
        self.video_links = links;
        if done_count > 0 {
            self.push_log(
                LogLevel::Info,
                format!("跳过 {done_count} 个前期合并产物（已是 AV1 成品，且本目录同分辨率无可合并对象）"),
            );
        }
    }

    // ------------------------------------------------------------------ #
    //  事件处理
    // ------------------------------------------------------------------ #

    fn drain_events(&mut self) {
        let mut handled = 0usize;
        loop {
            if handled >= MAX_EVENTS_PER_FRAME {
                self.ctx.request_repaint();
                break;
            }
            match self.rx.try_recv() {
                Ok(ev) => {
                    handled += 1;
                    self.on_event(ev);
                }
                Err(_) => break,
            }
        }
    }

    fn on_event(&mut self, ev: AppEvent) {
        match ev {
            AppEvent::ScanFinished {
                items,
                videos,
                merge_dirs,
                leftover,
                skipped,
                missing,
            } => self.on_scan_finished(items, videos, merge_dirs, leftover, skipped, missing),
            AppEvent::CompressItem { root, result } => {
                let overwrite = self.mode == OutputMode::Overwrite;
                self.done += 1;
                if let Some(it) = self.items.iter_mut().find(|i| i.path == result.input_path) {
                    it.apply_result(&result);
                    if it.status == ImgStatus::Done {
                        let out_dir: Option<PathBuf> = if overwrite {
                            it.path.parent().map(Path::to_path_buf)
                        } else {
                            result
                                .output_path
                                .as_deref()
                                .and_then(|p| p.parent().map(Path::to_path_buf))
                                .or_else(|| it.path.parent().map(Path::to_path_buf))
                        };
                        if let Some(d) = out_dir {
                            if !self.batch_dirs.contains(&d) {
                                self.batch_dirs.push(d);
                            }
                        }
                    }
                }
                let _ = root;
                if !result.success && !result.skipped {
                    let name = result
                        .input_path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let err = result.error.clone().unwrap_or_default();
                    self.push_log(LogLevel::Error, format!("失败 {name}: {err}"));
                    self.logger.error(&format!("失败 {name}: {err}"));
                }
            }
            AppEvent::CompressFinished {
                processed,
                cancelled,
                elapsed,
            } => {
                self.busy = false;
                self.elapsed = elapsed;
                if cancelled {
                    self.logger.info(&format!(
                        "批次已停止 — 已处理 {processed}/{} 张, 用时 {:.1}s",
                        self.total, elapsed
                    ));
                    return;
                }
                self.push_log(
                    LogLevel::Ok,
                    format!("✓ 全部完成！共处理 {processed} 张图片，用时 {elapsed:.1} s"),
                );
                self.logger.info(&format!(
                    "批次完成 — 共处理 {processed} 张图片, 用时 {:.1}s",
                    elapsed
                ));
                if self.merge_after_compress && !self.merge_dirs.is_empty() {
                    self.start_merge();
                } else if !self.merge_after_compress {
                    self.push_log(LogLevel::Ok, "图片压缩完成（本次未合并视频）。");
                    self.push_log(LogLevel::Ok, "✓ 全部任务完成");
                } else {
                    self.push_log(LogLevel::Ok, "✓ 全部任务完成");
                }
            }
            AppEvent::ProbeDone { probe } => {
                if let Some(v) = self.videos.iter_mut().find(|v| v.path == probe.path) {
                    v.probe_ok = probe.ok;
                    v.vcodec = probe.vcodec.clone();
                    v.width = probe.width;
                    v.height = probe.height;
                    v.probe_error = probe.error.clone();
                    v.status = if probe.ok { "已探测" } else { "失败" }.into();
                }
            }
            AppEvent::ProbeFinished => {
                self.probing = false;
                self.regroup();
                if self.probe_then_merge {
                    self.probe_then_merge = false;
                    self.launch_merge();
                }
            }
            AppEvent::RefreshDone { found, missing } => {
                if !missing.is_empty() {
                    let gone: HashSet<&PathBuf> = missing.iter().collect();
                    self.videos.retain(|v| !gone.contains(&v.path));
                    let names: Vec<String> = missing
                        .iter()
                        .take(3)
                        .map(|p| {
                            p.file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        })
                        .collect();
                    let more = if missing.len() > 3 {
                        format!(" 等 {} 个", missing.len())
                    } else {
                        String::new()
                    };
                    self.push_log(
                        LogLevel::Warn,
                        format!(
                            "合并前复查: {} 个视频已不在磁盘上（{}{}）— 已从列表与流图移除",
                            missing.len(),
                            names.join("、"),
                            more
                        ),
                    );
                    self.regroup();
                }
                if found.is_empty() {
                    self.launch_merge();
                    return;
                }
                let names: Vec<String> = found
                    .iter()
                    .take(3)
                    .map(|v| {
                        v.path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    })
                    .collect();
                let more = if found.len() > 3 {
                    format!(" 等 {} 个", found.len())
                } else {
                    String::new()
                };
                self.push_log(
                    LogLevel::Ok,
                    format!(
                        "合并前复查: 新增 {} 个视频（{}{}）— 多为压缩阶段动图转成的 MP4, 已加入合并列表",
                        found.len(),
                        names.join("、"),
                        more
                    ),
                );
                let paths: Vec<PathBuf> = found.iter().map(|v| v.path.clone()).collect();
                self.videos.extend(found);
                self.probe_then_merge = true;
                self.start_probe(paths);
            }
            AppEvent::MergeDirStarted { dir } => {
                for t in self.targets.iter_mut() {
                    if t.directory == dir && t.status == "待合并" {
                        t.status = "合并中".into();
                    }
                }
                for v in self.videos.iter_mut() {
                    if v.path.parent() == Some(dir.as_path())
                        && !v.target.is_empty()
                        && v.status == "待合并"
                    {
                        v.status = "合并中".into();
                    }
                }
            }
            AppEvent::MergeTaskStarted {
                directory,
                name,
                phase,
            } => {
                let _ = &phase;
                // 自动跟随：当前无展开、或展开的目标不在"合并中"时切换
                let keep = self
                    .flow
                    .expanded_key
                    .as_ref()
                    .and_then(|(d, n)| {
                        self.targets
                            .iter()
                            .find(|t| t.directory == *d && t.name == *n)
                    })
                    .map(|t| t.status == "合并中")
                    .unwrap_or(false);
                if !keep
                    && self
                        .targets
                        .iter()
                        .any(|t| t.directory == directory && t.name == name)
                {
                    let key = Some((directory, name));
                    if self.flow.expanded_key != key {
                        self.flow.expanded_key = key;
                    }
                }
            }
            AppEvent::MergeDirDone { report } => self.on_merge_dir_done(report),
            AppEvent::MergeFinished => {
                self.busy = false;
                self.push_log(LogLevel::Ok, "✓ 全部任务完成");
            }
            AppEvent::RedoFinished {
                moved,
                deleted,
                failed,
            } => {
                self.busy = false;
                self.leftover.clear();
                self.leftover_seen.clear();
                self.push_log(
                    if failed > 0 {
                        LogLevel::Warn
                    } else {
                        LogLevel::Ok
                    },
                    format!("恢复覆盖结束: 移动 {moved}，删除原图 {deleted}，失败 {failed}"),
                );
            }
            AppEvent::Log { level, text } => self.push_log(level, text),
        }
    }

    fn on_scan_finished(
        &mut self,
        items: Vec<crate::events::ScannedItem>,
        videos: Vec<VideoItem>,
        merge_dirs: Vec<PathBuf>,
        leftover: Vec<CompressionResult>,
        skipped: usize,
        missing: usize,
    ) {
        self.scanning = false;
        if missing > 0 {
            self.push_log(
                LogLevel::Warn,
                format!("{missing} 个路径不存在，已忽略。"),
            );
        }
        // 图片
        let mut existing: HashSet<PathBuf> = self.items.iter().map(|i| i.path.clone()).collect();
        let mut new_items = Vec::new();
        for it in items {
            if existing.insert(it.path.clone()) {
                new_items.push(QueueItem::pending(it.path, it.root, it.fmt, it.size));
            }
        }
        let added = new_items.len();
        self.items.extend(new_items);
        // 视频
        let existing_v: HashSet<PathBuf> = self.videos.iter().map(|v| v.path.clone()).collect();
        let mut new_videos: Vec<VideoItem> = Vec::new();
        for v in videos {
            if !existing_v.contains(&v.path)
                && !self.merge_excluded.contains(&v.path)
                && !new_videos.iter().any(|x| x.path == v.path)
            {
                new_videos.push(v);
            }
        }
        let new_video_count = new_videos.len();
        // 合并目录
        for d in merge_dirs {
            if !self.merge_dirs.contains(&d) {
                self.merge_dirs.push(d);
            }
        }
        // 残留
        if !leftover.is_empty() {
            let n = leftover.len();
            for r in &leftover {
                if let Some(p) = &r.output_path {
                    self.leftover_seen.insert(p.clone());
                }
            }
            self.leftover.extend(leftover);
            self.push_log(
                LogLevel::Warn,
                format!("发现 {n} 个未完成的覆盖(compressed/ 残留) — 点击\"恢复覆盖\"一键恢复"),
            );
        }
        // 日志：图片
        if added > 0 {
            let mut msg = format!("已添加 {added} 张图片 — 当前列表共 {} 张", self.items.len());
            if skipped > 0 {
                msg.push_str(&format!("（跳过 {skipped} 个非图片文件）"));
            }
            self.push_log(LogLevel::Ok, msg);
        } else if skipped > 0 {
            self.push_log(
                LogLevel::Warn,
                format!("未添加新图片（跳过 {skipped} 个非图片文件）"),
            );
        } else {
            self.push_log(LogLevel::Info, "未发现新图片（可能已在列表中）");
        }
        self.logger.info(&format!(
            "扫描完成 — 新增 {added} 张, 列表 {} 张, 跳过 {skipped}",
            self.items.len()
        ));
        // 视频：有新增 → 探测（探测完自动 regroup）；否则若有图片新增则 regroup
        if new_video_count > 0 {
            let paths: Vec<PathBuf> = new_videos.iter().map(|v| v.path.clone()).collect();
            self.videos.extend(new_videos);
            self.push_log(
                LogLevel::Ok,
                format!("发现 {new_video_count} 个视频（待探测分组）"),
            );
            self.start_probe(paths);
        } else if added > 0 {
            self.regroup();
        }
        let next_tab = tab_after_scan(self.tab, !self.items.is_empty(), !self.videos.is_empty());
        if next_tab != self.tab {
            self.set_tab(next_tab);
        }
    }

    fn on_merge_dir_done(&mut self, report: MergeReport) {
        let outputs: HashMap<PathBuf, u64> = report
            .outputs
            .iter()
            .filter_map(|p| std::fs::metadata(p).ok().map(|m| (p.clone(), m.len())))
            .collect();
        let issues: HashMap<PathBuf, (f64, f64)> = report
            .duration_issues
            .iter()
            .map(|(p, e, a)| (p.clone(), (*e, *a)))
            .collect();
        let info: HashMap<PathBuf, (f64, f64)> = report
            .duration_info
            .iter()
            .map(|(p, e, a)| (p.clone(), (*e, *a)))
            .collect();
        let mut warnings: Vec<String> = Vec::new();
        for t in self.targets.iter_mut() {
            if t.directory != report.directory {
                continue;
            }
            let out_path = t.directory.join(&t.name);
            if let Some(&size) = outputs.get(&out_path) {
                t.status = if issues.contains_key(&out_path) {
                    "时长异常".into()
                } else {
                    "已合并".into()
                };
                t.output_size = size;
                t.output_path = Some(out_path.clone());
                if let Some(&(e, a)) = issues.get(&out_path) {
                    t.duration_expected = e;
                    t.duration_actual = a;
                    let dirname = t
                        .directory
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    warnings.push(format!(
                        "⚠ {} ({}) 时长异常: 实际 {:.1}s / 期望 {:.1}s — 请检查该文件",
                        t.name, dirname, a, e
                    ));
                } else if let Some(&(e, a)) = info.get(&out_path) {
                    t.duration_expected = e;
                    t.duration_actual = a;
                }
                if let Some(parent) = out_path.parent() {
                    if !self.batch_dirs.contains(&parent.to_path_buf()) {
                        self.batch_dirs.push(parent.to_path_buf());
                    }
                }
            } else if t.status == "合并中" {
                t.status = "跳过".into();
            }
        }
        for v in self.videos.iter_mut() {
            if v.path.parent() == Some(report.directory.as_path()) && v.status == "合并中" {
                let ok = !v.target.is_empty()
                    && v.path
                        .parent()
                        .map(|d| outputs.contains_key(&d.join(&v.target)))
                        .unwrap_or(false);
                v.status = if ok { "已合并" } else { "跳过" }.into();
            }
        }
        for w in warnings {
            self.push_log(LogLevel::Warn, w);
        }
    }

    // ------------------------------------------------------------------ #
    //  输入（拖放 / 粘贴 / 快捷键）
    // ------------------------------------------------------------------ #

    fn handle_input(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .map(|f| f.path().to_path_buf())
                .collect()
        });
        if !dropped.is_empty() {
            self.add_paths(dropped);
        }

        let pasted: Vec<String> = ctx.input(|i| {
            i.raw
                .events
                .iter()
                .filter_map(|e| match e {
                    egui::Event::Paste(t) => Some(t.clone()),
                    _ => None,
                })
                .collect()
        });
        for text in pasted {
            let paths = parse_paths(&text);
            if !paths.is_empty() {
                self.add_paths(paths);
            }
        }

        let open = ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::O));
        if open {
            self.pick_files();
        }

        if self.settings.is_none() {
            let (ctrl_tab, num1, num2) = ctx.input(|i| {
                let cmd = i.modifiers.command;
                (
                    cmd && i.key_pressed(egui::Key::Tab),
                    cmd && i.key_pressed(egui::Key::Num1),
                    cmd && i.key_pressed(egui::Key::Num2),
                )
            });
            if ctrl_tab {
                self.set_tab(self.tab.toggled());
            } else if num1 {
                self.set_tab(MainTab::Images);
            } else if num2 {
                self.set_tab(MainTab::Videos);
            }
        }
    }

    // ------------------------------------------------------------------ #
    //  UI：头部 / 工具栏 / 模式行 / 表格 / 视频流图 / 日志 / 底部
    // ------------------------------------------------------------------ #

    fn ui_header(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        ui.horizontal(|ui| {
            ui.label(RichText::new("●").color(ACCENT_DOT).size(11.0));
            ui.label(
                RichText::new(&self.cfg.ui.title)
                    .size(14.0)
                    .strong()
                    .color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // 从右向左依次添加：QSV ✓ / NVENC ✓ / CPU 功耗 / 状态
                ui.label(
                    RichText::new(if self.hw_qsv { "✓" } else { "✗" })
                        .color(if self.hw_qsv { OK } else { p.muted })
                        .size(12.0),
                );
                ui.label(RichText::new("QSV").color(p.muted).size(11.0));
                ui.label(
                    RichText::new(if self.hw_nvenc { "✓" } else { "✗" })
                        .color(if self.hw_nvenc { OK } else { p.muted })
                        .size(12.0),
                );
                ui.label(RichText::new("NVENC").color(p.muted).size(11.0));
                ui.add_space(8.0);
                if let Some(w) = self.power_watts {
                    ui.label(
                        RichText::new(format!("CPU {w:.1} W"))
                            .color(p.muted)
                            .size(12.0),
                    )
                    .on_hover_text(
                        "CPU 封装功耗 (读取 HWiNFO 共享内存, 每秒刷新)\n需要运行 HWiNFO64 并在 Settings → Safety 中勾选 Shared Memory Support",
                    );
                    ui.add_space(8.0);
                }
                if self.busy {
                    ui.spinner();
                    let txt = if self.total > 0 && self.done < self.total {
                        format!("处理中 {}/{}", self.done, self.total)
                    } else if self.probing {
                        "探测视频中…".to_string()
                    } else {
                        "处理中…".to_string()
                    };
                    ui.label(RichText::new(txt).color(p.muted).size(12.0));
                } else if self.scanning {
                    ui.spinner();
                    ui.label(RichText::new("扫描中…").color(p.muted).size(12.0));
                } else {
                    ui.label(RichText::new("Rust 版").color(p.muted).size(11.0));
                }
            });
        });
    }

    fn ui_toolbar(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        let busy = self.busy;
        let idle = !busy && !self.scanning && !self.probing;
        let has_pending = self
            .items
            .iter()
            .any(|i| matches!(i.status, ImgStatus::Pending | ImgStatus::Failed));
        let can_start_all = idle && (has_pending || !self.merge_dirs.is_empty());
        let cancelling = self.cancel.load(Ordering::Relaxed);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.spacing_mut().button_padding = egui::vec2(10.0, 5.0);

            // 主按钮：一键开始
            let start_btn = egui::Button::new(
                RichText::new("▶ 一键开始").color(Color32::WHITE).strong(),
            )
            .fill(if can_start_all { p.accent } else { p.border2 })
            .stroke(Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(6));
            let r = ui.add_enabled(can_start_all, start_btn);
            let r = if !can_start_all && idle {
                r.on_disabled_hover_text("列表为空 — 先拖入图片或视频文件夹")
            } else {
                r.on_hover_text("压缩待处理图片，随后合并同目录视频")
            };
            if r.clicked() {
                self.start_common(true);
            }

            if ui
                .add_enabled(
                    idle && has_pending,
                    egui::Button::new("仅压缩图片"),
                )
                .clicked()
            {
                self.start_common(false);
            }

            // 停止
            let stop_label = if cancelling { "停止中…" } else { "■ 停止" };
            let stop_enabled = busy && !cancelling;
            let stop_btn =
                egui::Button::new(RichText::new(stop_label).color(if stop_enabled { ERR } else { p.muted }))
                    .stroke(Stroke::new(
                        1.0,
                        if stop_enabled {
                            Color32::from_rgb(0x7a, 0x3a, 0x3a)
                        } else {
                            p.border
                        },
                    ))
                    .corner_radius(egui::CornerRadius::same(6));
            if ui.add_enabled(stop_enabled, stop_btn).clicked() {
                self.stop_compress();
            }

            ui.separator();

            if ui
                .add_enabled(idle, egui::Button::new("添加文件"))
                .on_hover_text("选择图片/视频加入队列（Ctrl+O）")
                .clicked()
            {
                self.pick_files();
            }
            if ui
                .add_enabled(idle, egui::Button::new("添加文件夹"))
                .clicked()
            {
                self.pick_folder();
            }
            let can_remove_selected =
                idle && !self.selected.is_empty() && self.tab == MainTab::Images;
            if ui
                .add_enabled(can_remove_selected, egui::Button::new("移除选中"))
                .on_disabled_hover_text(if self.tab == MainTab::Videos {
                    "移除源视频请在「视频合并」标签里右键源节点；图片行选择请切到「图片列表」标签"
                } else {
                    "先在图片表格中选择一行或多行（Ctrl+点击多选）"
                })
                .clicked()
            {
                self.remove_selected();
            }
            if ui
                .add_enabled(
                    idle && (!self.items.is_empty() || !self.videos.is_empty()),
                    egui::Button::new("清空列表"),
                )
                .clicked()
            {
                self.confirm = Some(Confirm::ClearAll);
            }

            ui.separator();

            if ui
                .add_enabled(
                    idle && !self.merge_dirs.is_empty(),
                    egui::Button::new("合并视频"),
                )
                .on_disabled_hover_text("没有可合并的目录 — 先拖入包含视频的文件夹")
                .on_hover_text("仅执行视频合并转码")
                .clicked()
            {
                self.merge_only();
            }
            if ui
                .add_enabled(idle && !self.leftover.is_empty(), egui::Button::new("恢复覆盖"))
                .on_disabled_hover_text(if self.leftover.is_empty() {
                    "未发现 compressed/ 残留"
                } else {
                    "正在处理中"
                })
                .on_hover_text("把 compressed/ 残留移回原目录覆盖原图")
                .clicked()
            {
                self.request_redo();
            }

            ui.separator();

            if ui
                .add_enabled(!self.batch_dirs.is_empty(), egui::Button::new("打开输出目录"))
                .on_disabled_hover_text("本批次还没有输出目录")
                .clicked()
            {
                self.open_output_dir();
            }
            if ui
                .add_enabled(!busy, egui::Button::new("⚙ 设置"))
                .clicked()
            {
                self.open_settings();
            }

            let theme_text = if self.theme == ThemeMode::Dark {
                "浅色"
            } else {
                "深色"
            };
            if ui.button(theme_text).clicked() {
                self.toggle_theme();
            }
        });
    }

    fn ui_mode_row(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(RichText::new("输出模式").color(p.muted).size(12.0));
            for m in [OutputMode::Subdir, OutputMode::Overwrite] {
                if ui.selectable_label(self.mode == m, m.label()).clicked() {
                    self.request_mode(m);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("拖入文件或文件夹到窗口任意位置即可加入队列")
                        .color(p.muted)
                        .size(12.0),
                );
            });
        });
    }

    fn ui_footer(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        let frac = if self.total > 0 {
            (self.done as f32 / self.total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        ui.horizontal(|ui| {
            let w = (ui.available_width() - 90.0).max(80.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 6.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.0, p.input_bg);
            if self.busy && self.total == 0 {
                // 视频合并等无逐项进度的阶段：半透明填充条提示忙碌
                painter.rect_filled(rect, 3.0, p.sel);
            } else if frac > 0.0 {
                let fw = (rect.width() * frac).max(6.0);
                let fill_rect =
                    egui::Rect::from_min_size(rect.min, egui::vec2(fw, rect.height()));
                painter.rect_filled(fill_rect, 3.0, ACCENT_DOT);
            }
            let txt = if self.total > 0 {
                format!("{}/{}", self.done, self.total)
            } else if self.busy {
                "合并中…".to_string()
            } else {
                String::new()
            };
            ui.label(RichText::new(txt).color(p.muted).size(12.0));
        });
        ui.label(
            RichText::new(self.stats_text())
                .color(p.muted)
                .size(12.0),
        );
    }

    fn stats_text(&self) -> String {
        let done = self
            .items
            .iter()
            .filter(|i| i.status == ImgStatus::Done)
            .count();
        let skipped = self
            .items
            .iter()
            .filter(|i| i.status == ImgStatus::Skipped)
            .count();
        let failed = self
            .items
            .iter()
            .filter(|i| i.status == ImgStatus::Failed)
            .count();
        let saved: u64 = self
            .items
            .iter()
            .filter(|i| i.status == ImgStatus::Done && i.output_size > 0)
            .map(|i| i.size.saturating_sub(i.output_size))
            .sum();
        let workers = worker::worker_count(&self.cfg);
        let mut parts = vec![format!("图片 {}", self.items.len())];
        if done > 0 {
            parts.push(format!("成功 {done}"));
        }
        if skipped > 0 {
            parts.push(format!("跳过 {skipped}"));
        }
        if failed > 0 {
            parts.push(format!("失败 {failed}"));
        }
        if saved > 0 {
            parts.push(format!("节省 {}", human_size(saved)));
        }
        if !self.videos.is_empty() {
            let merged_groups = self
                .targets
                .iter()
                .filter(|t| t.status == "已合并")
                .count();
            parts.push(format!(
                "| 视频 {} · 目标 {} · 已合并 {}",
                self.videos.len(),
                self.targets.len(),
                merged_groups
            ));
        }
        parts.push(format!("| 模式: {} · {workers} 线程", self.mode.label()));
        if self.elapsed > 0.0 {
            parts.push(format!("· 用时 {:.1} s", self.elapsed));
        }
        parts.join("  ")
    }

    fn ui_log(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        ui.label(RichText::new("运行日志").color(p.muted).size(12.0));
        let logs = &self.logs;
        let start = logs.len().saturating_sub(VISIBLE_LOGS);
        let visible: Vec<&LogEntry> = logs.iter().skip(start).collect();
        egui::ScrollArea::vertical()
            .stick_to_bottom(true)
            .auto_shrink([false, false])
            .show_rows(ui, 18.0, visible.len(), |ui, range| {
                for i in range {
                    let e = visible[i];
                    let color = e.level.color(p);
                    let text = format!("[{}] {}", e.ts, e.text);
                    let label = egui::Label::new(RichText::new(&text).color(color).size(12.0))
                        .truncate();
                    ui.add(label).on_hover_text(&text);
                }
            });
    }

    fn ui_central(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        self.ui_tab_strip(ui);

        match self.tab {
            MainTab::Images => {
                if self.items.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.0);
                        ui.label(
                            RichText::new("图片列表为空 — 拖入图片或文件夹到窗口任意位置")
                                .size(17.0)
                                .color(p.text),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("也可以点击工具栏「添加文件」「添加文件夹」，或 Ctrl+V 粘贴路径")
                                .size(12.0)
                                .color(p.muted),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new("支持 PNG · JPG · WebP · BMP · GIF · TIFF（HEIC/AVIF 待接入解码器）")
                                .size(12.0)
                                .color(p.muted),
                        );
                        if !self.videos.is_empty() {
                            ui.add_space(14.0);
                            if ui
                                .button(format!("队列里有 {} 个视频 — 前往视频合并标签", self.videos.len()))
                                .clicked()
                            {
                                self.set_tab(MainTab::Videos);
                            }
                        }
                    });
                    return;
                }
                self.ui_table(ui);
            }
            MainTab::Videos => {
                if self.videos.is_empty() && self.targets.is_empty() {
                    ui.vertical_centered(|ui| {
                        ui.add_space(56.0);
                        ui.label(
                            RichText::new("视频合并列表为空 — 拖入包含视频的文件夹")
                                .size(17.0)
                                .color(p.text),
                        );
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("加入视频后，此处显示合并分组流图与转码进度")
                                .size(12.0)
                                .color(p.muted),
                        );
                        if !self.items.is_empty() {
                            ui.add_space(14.0);
                            if ui
                                .button(format!("已有 {} 张图片 — 返回图片列表标签", self.items.len()))
                                .clicked()
                            {
                                self.set_tab(MainTab::Images);
                            }
                        }
                    });
                    return;
                }
                self.ui_video_area(ui);
            }
        }
    }

    /// 浏览器风格标签栏：圆角顶角卡片 + 当前页蓝色顶条，活动标签底部与内容区融为一体。
    fn ui_tab_strip(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        let strip_h = 38.0;
        let (strip_rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), strip_h), Sense::hover());
        let painter = ui.painter();
        // 标签栏底色与底部分隔线
        painter.rect_filled(strip_rect, 0.0, p.panel2);
        painter.rect_filled(
            egui::Rect::from_min_size(
                egui::pos2(strip_rect.left(), strip_rect.bottom() - 1.0),
                egui::vec2(strip_rect.width(), 1.0),
            ),
            0.0,
            p.border,
        );

        let img_dot = if self.items.iter().any(|i| i.status == ImgStatus::Compressing) {
            Some(RUN)
        } else if self.items.iter().any(|i| i.status == ImgStatus::Failed) {
            Some(ERR)
        } else {
            None
        };
        let vid_dot = if self.targets.iter().any(|t| t.status == "合并中") {
            Some(RUN)
        } else if self
            .targets
            .iter()
            .any(|t| matches!(t.status.as_str(), "失败" | "时长异常"))
        {
            Some(ERR)
        } else {
            None
        };

        let tabs = [
            (MainTab::Images, format!("图片列表 ({})", self.items.len()), img_dot),
            (MainTab::Videos, format!("视频合并 ({})", self.videos.len()), vid_dot),
        ];
        let font = egui::FontId::proportional(12.5);
        let corner = egui::CornerRadius {
            nw: 8,
            ne: 8,
            sw: 0,
            se: 0,
        };
        let mut x = strip_rect.left() + 10.0;

        for (idx, (tab, label, dot)) in tabs.into_iter().enumerate() {
            let galley = painter.layout_no_wrap(label.clone(), font.clone(), p.text);
            let dot_w = if dot.is_some() { 14.0 } else { 0.0 };
            let w = (galley.size().x + 28.0 + dot_w).clamp(136.0, 260.0);
            let tab_h = strip_h - 5.0;
            let r = egui::Rect::from_min_size(
                egui::pos2(x, strip_rect.bottom() - tab_h),
                egui::vec2(w, tab_h),
            );
            let resp = ui.interact(r, ui.scope_id().with(("main_tab", idx)), Sense::click());
            let active = self.tab == tab;

            let fill = if active {
                p.panel
            } else if resp.hovered() {
                p.btn
            } else {
                p.input_bg
            };
            let stroke = if active {
                Stroke::new(1.0, p.border2)
            } else {
                Stroke::new(1.0, p.border)
            };
            painter.rect(r, corner, fill, stroke, egui::StrokeKind::Inside);
            if active {
                // 顶部高亮细条 + 底部盖住分隔线（与内容区视觉连通）
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(r.left() + 1.0, r.top() + 1.0),
                        egui::pos2(r.right() - 1.0, r.top() + 3.0),
                    ),
                    0.0,
                    ACCENT_DOT,
                );
                painter.rect_filled(
                    egui::Rect::from_min_max(
                        egui::pos2(r.left() + 1.0, r.bottom() - 2.0),
                        egui::pos2(r.right() - 1.0, strip_rect.bottom()),
                    ),
                    0.0,
                    p.panel,
                );
            }

            let mut tx = r.left() + 14.0;
            if let Some(c) = dot {
                painter.circle_filled(egui::pos2(tx + 3.5, r.center().y), 3.5, c);
                tx += 14.0;
            }
            painter.text(
                egui::pos2(tx, r.center().y + 1.0),
                egui::Align2::LEFT_CENTER,
                &label,
                font.clone(),
                if active { p.text } else { p.muted },
            );

            let resp = if active {
                resp
            } else {
                resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            };
            if resp.clicked() {
                self.set_tab(tab);
            }
            x += w + 4.0;
        }

        // 右侧快捷键 / 当前页交互提示（空间充足时显示）
        let right_avail = strip_rect.right() - 14.0 - x;
        if right_avail > 240.0 {
            let hint = match self.tab {
                MainTab::Images => "Ctrl+点击多选 · 双击定位文件 · Ctrl+Tab 切换标签",
                MainTab::Videos => "单击目标节点展开来源 · 右键源节点移除 · Ctrl+Tab 切换标签",
            };
            painter.text(
                egui::pos2(strip_rect.right() - 14.0, strip_rect.center().y + 2.0),
                egui::Align2::RIGHT_CENTER,
                hint,
                egui::FontId::proportional(11.5),
                p.muted,
            );
        }
    }

    fn ui_video_area(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        ui.horizontal(|ui| {
            ui.add_space(10.0);
            ui.label(
                RichText::new("合并流图（单击目标视频展开/收起来源链路 · 悬停查看详情 · 右键源节点移除）")
                    .color(p.muted)
                    .size(12.0),
            );
        });
        ui.separator();
        let App {
            flow,
            videos,
            targets,
            video_links,
            theme,
            ..
        } = self;
        let dark = *theme == ThemeMode::Dark;
        // 流图画布高度随目标数增长（14 个目标 ≈ 830px），包在 ScrollArea 内自适应标签页高度。
        let action = egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| flow::ui_flow(ui, p, dark, flow, videos, targets, video_links))
            .inner;
        if let Some(act) = action {
            match act {
                FlowAction::RemoveSource(i) => self.remove_video(i),
                FlowAction::OpenFolder(d) => self.open_with_default_app(&d),
            }
        }
    }

    fn ui_table(&mut self, ui: &mut egui::Ui) {
        let p = Palette::for_mode(self.theme);
        let items = &self.items;
        let selected = &self.selected;
        let ctrl_down = ui.input(|i| i.modifiers.command);
        let mut clicked: Option<(usize, bool)> = None;
        let mut double_clicked: Option<usize> = None;
        let mut menu_action: Option<(usize, RowMenu)> = None;

        let table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(40.0))
            .column(Column::remainder().at_least(140.0).clip(true))
            .column(Column::initial(60.0))
            .column(Column::initial(84.0))
            .column(Column::initial(84.0))
            .column(Column::initial(72.0))
            .column(Column::initial(100.0))
            .min_scrolled_height(0.0)
            .auto_shrink([false, false]);

        table
            .header(24.0, |mut header| {
                for title in ["#", "文件名", "格式", "原始", "压缩后", "节省", "状态"] {
                    header.col(|ui| {
                        ui.label(RichText::new(title).color(p.muted).size(12.0));
                    });
                }
            })
            .body(|body| {
                body.rows(24.0, items.len(), |mut row| {
                    let idx = row.index();
                    let it = &items[idx];
                    row.set_selected(selected.contains(&idx));

                    row.col(|ui| {
                        ui.label(
                            RichText::new((idx + 1).to_string())
                                .color(p.muted)
                                .size(12.0),
                        );
                    });
                    row.col(|ui| {
                        let name = it
                            .path
                            .file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let resp = ui.add(
                            egui::Label::new(RichText::new(name).size(12.0)).truncate(),
                        );
                        resp.on_hover_text(it.tooltip());
                    });
                    row.col(|ui| {
                        let fmt = it
                            .fmt
                            .map(|f| f.as_str().to_uppercase())
                            .unwrap_or_else(|| "?".into());
                        ui.label(RichText::new(fmt).size(12.0));
                    });
                    row.col(|ui| {
                        ui.label(RichText::new(fmt_size(it.size)).size(12.0));
                    });
                    row.col(|ui| {
                        ui.label(
                            RichText::new(fmt_size(it.output_size))
                                .color(p.muted)
                                .size(12.0),
                        );
                    });
                    row.col(|ui| {
                        if it.output_size > 0 && it.size > 0 {
                            let txt = flashcomp_core::fmt_saving_pct(it.output_size, it.size);
                            let color = if flashcomp_core::is_larger(it.output_size, it.size) {
                                WARN
                            } else {
                                OK
                            };
                            ui.label(RichText::new(txt).color(color).size(12.0));
                        } else {
                            ui.label(RichText::new("—").color(p.muted).size(12.0));
                        }
                    });
                    row.col(|ui| {
                        let color = match it.status {
                            ImgStatus::Pending => p.muted,
                            ImgStatus::Compressing => RUN,
                            ImgStatus::Done => OK,
                            ImgStatus::Skipped => WARN,
                            ImgStatus::Failed => ERR,
                        };
                        ui.label(RichText::new(it.status_text()).color(color).size(12.0));
                    });

                    let resp = row.response();
                    if resp.clicked() {
                        clicked = Some((idx, ctrl_down));
                    }
                    if resp.double_clicked() {
                        double_clicked = Some(idx);
                    }
                    resp.context_menu(|ui| {
                        if ui.button("移除选中").clicked() {
                            menu_action = Some((idx, RowMenu::RemoveSelected));
                            ui.close();
                        }
                        if ui.button("打开所在目录").clicked() {
                            menu_action = Some((idx, RowMenu::OpenContaining));
                            ui.close();
                        }
                        let has_failed = items.iter().any(|x| x.status == ImgStatus::Failed);
                        if ui
                            .add_enabled(has_failed, egui::Button::new("重试全部失败项"))
                            .clicked()
                        {
                            menu_action = Some((idx, RowMenu::RetryFailed));
                            ui.close();
                        }
                    });
                });
            });

        if let Some((idx, ctrl)) = clicked {
            if ctrl {
                if !self.selected.remove(&idx) {
                    self.selected.insert(idx);
                }
            } else {
                self.selected.clear();
                self.selected.insert(idx);
            }
        }
        if let Some(idx) = double_clicked {
            if let Some(path) = self.items.get(idx).map(|i| i.path.clone()) {
                self.open_with_default_app(&path);
            }
        }
        if let Some((idx, act)) = menu_action {
            if !self.selected.contains(&idx) {
                self.selected.clear();
                self.selected.insert(idx);
            }
            match act {
                RowMenu::RemoveSelected => self.remove_selected(),
                RowMenu::OpenContaining => {
                    if let Some(dir) = self
                        .items
                        .get(idx)
                        .and_then(|i| i.path.parent().map(Path::to_path_buf))
                    {
                        self.open_with_default_app(&dir);
                    }
                }
                RowMenu::RetryFailed => self.retry_failed(),
            }
        }
    }

    fn ui_drop_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if !hovering {
            return;
        }
        let rect = ctx.content_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("flashcomp_drop_overlay"),
        ));
        painter.rect_filled(
            rect,
            egui::CornerRadius::ZERO,
            Color32::from_rgba_unmultiplied(0x18, 0x5F, 0xA5, 70),
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "松开鼠标加入队列",
            egui::FontId::proportional(22.0),
            Color32::WHITE,
        );
    }

    fn ui_confirm(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.confirm else {
            return;
        };
        let mut choice: Option<bool> = None;
        let items_len = self.items.len();
        let modal = egui::Modal::new(egui::Id::unique("flashcomp_confirm_modal")).show(ctx, |ui| {
            ui.set_width(380.0);
            let (title, body) = match confirm {
                Confirm::Overwrite { pending, .. } => (
                    "确认覆盖模式",
                    format!("覆盖模式将用压缩结果覆盖原图（不可恢复）。\n共 {pending} 张图片。\n\n确定继续？"),
                ),
                Confirm::ClearAll => (
                    "清空列表",
                    format!(
                        "将移除 {items_len} 张图片与 {} 个视频的队列记录。\n不会删除任何文件。确定清空？",
                        self.videos.len()
                    ),
                ),
                Confirm::SwitchOverwrite => (
                    "切换到覆盖模式",
                    "覆盖模式将在压缩完成后用结果覆盖原图。\n确定切换？".to_string(),
                ),
                Confirm::RestoreOverwrite { count } => (
                    "确认恢复覆盖",
                    format!("将把 {count} 个 compressed/ 残留移回原目录覆盖原图。\n确定继续？"),
                ),
            };
            ui.heading(title);
            ui.add_space(6.0);
            ui.label(body);
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("确定").clicked() {
                    choice = Some(true);
                }
                if ui.button("取消").clicked() {
                    choice = Some(false);
                }
            });
        });
        if modal.should_close() && choice.is_none() {
            choice = Some(false);
        }
        if let Some(ok) = choice {
            self.confirm = None;
            if ok {
                match confirm {
                    Confirm::Overwrite { do_merge, .. } => {
                        let pending = self.pending_indices();
                        self.begin_batch(pending, do_merge);
                    }
                    Confirm::ClearAll => self.do_clear_all(),
                    Confirm::SwitchOverwrite => self.set_mode(OutputMode::Overwrite),
                    Confirm::RestoreOverwrite { .. } => self.begin_redo(),
                }
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = self.ctx.clone();
        self.drain_events();
        if let Some(paths) = self.pending_initial.take() {
            self.add_paths(paths);
        }
        self.handle_input(&ctx);

        // CPU 功耗每秒刷新（HWiNFO 共享内存不可用时为 None，头部自动隐藏）
        if self.last_power_poll.elapsed() >= Duration::from_secs(1) {
            self.last_power_poll = Instant::now();
            self.power_watts = flashcomp_core::hwinfo_power::read_cpu_package_watts();
        }

        let p = Palette::for_mode(self.theme);
        let panel_frame = |fill: Color32, mx: i8, my: i8| {
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(mx, my))
        };

        egui::Panel::top("header")
            .frame(panel_frame(p.panel, 12, 6))
            .show(ui, |ui| self.ui_header(ui));
        egui::Panel::top("toolbar")
            .frame(panel_frame(p.panel, 12, 6))
            .show(ui, |ui| self.ui_toolbar(ui));
        egui::Panel::top("mode_row")
            .frame(panel_frame(p.panel, 12, 6))
            .show(ui, |ui| self.ui_mode_row(ui));

        egui::Panel::bottom("footer")
            .frame(panel_frame(p.panel, 12, 8))
            .show(ui, |ui| self.ui_footer(ui));
        egui::Panel::bottom("log_panel")
            .resizable(true)
            .default_size(150.0)
            .min_size(56.0)
            .max_size(460.0)
            .frame(panel_frame(p.panel2, 12, 6))
            .show(ui, |ui| self.ui_log(ui));

        egui::CentralPanel::default()
            .frame(panel_frame(p.panel, 0, 0))
            .show(ui, |ui| self.ui_central(ui));

        // 设置对话框
        if self.settings.is_some() {
            let action = match self.settings.as_mut() {
                Some(st) => st.ui(&ctx, p),
                None => SettingsAction::None,
            };
            match action {
                SettingsAction::None => {}
                SettingsAction::Saved => {
                    if let Some(st) = self.settings.take() {
                        self.apply_settings(st.draft);
                    }
                }
                SettingsAction::Closed => {
                    self.settings = None;
                }
            }
        }

        self.ui_drop_overlay(&ctx);
        self.ui_confirm(&ctx);

        // 重绘节拍：忙碌 80ms / 空闲 900ms（保持功耗读数刷新）
        let wait = if self.busy { 80 } else { 900 };
        ctx.request_repaint_after(Duration::from_millis(wait));
    }
}

/// 中文字体：运行时加载系统微软雅黑（TTC face index 0），缺失时依次回退。
fn setup_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for cand in [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(cand) {
            let mut fd = egui::FontData::from_owned(bytes);
            fd.index = 0;
            fonts.font_data.insert("cjk".to_owned(), Arc::new(fd));
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "cjk".to_owned());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("cjk".to_owned());
            break;
        }
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn tmp_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("app_{}_{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_png(path: &Path) {
        let img = image::RgbImage::from_fn(480, 360, |x, y| {
            image::Rgb([
                (x * 255 / 480) as u8,
                (y * 255 / 360) as u8,
                ((x ^ y) & 0xff) as u8,
            ])
        });
        let mut buf = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut buf);
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut cursor, image::ImageFormat::Png)
            .unwrap();
        std::fs::write(path, &buf).unwrap();
    }

    fn test_app(dir: &Path, mode: OutputMode) -> App {
        let cfg_dir = dir.join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        App::with_parts(
            egui::Context::default(),
            Config::default(),
            cfg_dir.join("config.toml"),
            Arc::new(Logger::new(dir.join("logs"))),
            ThemeMode::Dark,
            mode,
            Vec::new(),
            None,
        )
    }

    fn pump_until(app: &mut App, mut cond: impl FnMut(&App) -> bool) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            app.drain_events();
            if cond(app) {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待超时; logs={:?}",
                app.logs.iter().map(|l| &l.text).collect::<Vec<_>>()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn scan_and_compress_flow_updates_queue_and_writes_output() {
        let dir = tmp_dir("flow");
        make_png(&dir.join("pic.png"));
        std::fs::write(dir.join("note.txt"), "not image").unwrap();

        let mut app = test_app(&dir, OutputMode::Subdir);
        app.add_paths(vec![dir.clone()]);
        assert!(app.scanning, "add_paths 应进入扫描态");
        pump_until(&mut app, |a| !a.scanning && !a.items.is_empty());

        assert_eq!(app.items.len(), 1);
        assert_eq!(app.items[0].status, ImgStatus::Pending);
        assert_eq!(app.items[0].fmt, Some(flashcomp_core::Format::Png));
        assert_eq!(app.merge_dirs, vec![dir.clone()], "拖入目录记为合并目录");
        assert!(app
            .logs
            .iter()
            .any(|l| l.text.contains("已添加 1 张图片") && l.text.contains("跳过 1 个非图片文件")));

        // 仅压缩图片（子目录模式：直接开始，不需要确认）
        app.start_common(false);
        assert!(app.busy);
        assert_eq!((app.total, app.done), (1, 0));
        pump_until(&mut app, |a| !a.busy && a.done == 1);

        let out = dir.join("compressed").join("pic.jpg");
        assert!(out.exists(), "应输出 compressed/pic.jpg");
        assert_eq!(app.items[0].status, ImgStatus::Done);
        assert_eq!(app.items[0].output_path.as_deref(), Some(out.as_path()));
        assert!(app.items[0].output_size > 0);
        assert_eq!(app.batch_dirs, vec![dir.join("compressed")]);
        assert!(app.logs.iter().any(|l| l.text.contains("全部完成")));
        assert!(app
            .logs
            .iter()
            .any(|l| l.text.contains("图片压缩完成（本次未合并视频）")));
        assert!(app.stats_text().contains("成功 1"));
        assert!(app.items[0].tooltip().contains("pic.png"));
    }

    #[test]
    fn start_all_compresses_images_then_merges_videos() {
        use flashcomp_core::ffmpeg::{run_capture, which};
        let Some(ffmpeg) = which("ffmpeg") else {
            eprintln!("skip: ffmpeg 不可用");
            return;
        };
        if !which("ffprobe").is_some() {
            eprintln!("skip: ffprobe 不可用");
            return;
        }
        let dir = tmp_dir("full_flow");
        make_png(&dir.join("pic.png"));
        for name in ["a.mp4", "b.mp4"] {
            let args: Vec<String> = vec![
                "-y".into(), "-hide_banner".into(), "-loglevel".into(), "error".into(),
                "-f".into(), "lavfi".into(), "-i".into(),
                "testsrc=duration=1:size=320x240:rate=30".into(),
                "-pix_fmt".into(), "yuv420p".into(), "-c:v".into(), "libx264".into(),
                dir.join(name).to_string_lossy().into_owned(),
            ];
            let r = run_capture(&ffmpeg, &args, Duration::from_secs(60));
            assert!(r.ok(), "生成测试视频失败: {}", r.err_text());
        }

        let mut app = test_app(&dir, OutputMode::Subdir);
        app.add_paths(vec![dir.clone()]);
        // 扫描 → 视频探测 → regroup
        pump_until(&mut app, |a| {
            !a.scanning && !a.probing && !a.busy && a.videos.len() == 2
                && a.videos.iter().all(|v| v.probe_ok)
                && !a.targets.is_empty()
        });
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.targets.len(), 1);
        assert_eq!(app.targets[0].status, "待合并");

        // 一键开始：先压缩图片 → 再自动进入合并
        app.start_common(true);
        pump_until(&mut app, |a| {
            !a.busy && !a.probing && a.targets.iter().any(|t| t.status == "已合并")
        });

        // 图片压缩产物
        assert!(dir.join("compressed").join("pic.jpg").exists());
        assert_eq!(app.items[0].status, ImgStatus::Done);
        // 合并产物
        let out = dir.join("V1.mp4");
        assert!(out.exists(), "应产出 V1.mp4; logs={:?}", app.logs.iter().map(|l| &l.text).collect::<Vec<_>>());
        assert_eq!(app.targets[0].output_size, std::fs::metadata(&out).unwrap().len());
        assert!(app.videos.iter().all(|v| v.status == "已合并"));
        assert!(app.stats_text().contains("已合并 1"));
        assert!(app.logs.iter().any(|l| l.text.contains("视频合并结束")));
        assert!(app.logs.iter().any(|l| l.text.contains("全部任务完成")));
    }

    #[test]
    fn overwrite_mode_requires_confirm_before_start() {
        let dir = tmp_dir("confirm");
        make_png(&dir.join("a.png"));
        let mut app = test_app(&dir, OutputMode::Overwrite);
        app.items.push(QueueItem::pending(
            dir.join("a.png"),
            None,
            flashcomp_core::Format::Png,
            1,
        ));
        app.start_common(false);
        assert!(!app.busy, "覆盖模式不能未经确认就开跑");
        assert_eq!(
            app.confirm,
            Some(Confirm::Overwrite {
                pending: 1,
                do_merge: false
            })
        );
    }

    #[test]
    fn regroup_builds_targets_links_and_detects_merged_outputs() {
        let dir = tmp_dir("regroup");
        // 真实存在即可（regroup 只检查 exists，不读内容）
        for n in ["a.mp4", "b.mp4", "c.mkv", "V1.mp4"] {
            std::fs::write(dir.join(n), b"x").unwrap();
        }
        let mut app = test_app(&dir, OutputMode::Subdir);
        app.videos.push(VideoItem {
            path: dir.join("a.mp4"),
            size: 100,
            vcodec: "h264".into(),
            width: 1920,
            height: 1080,
            probe_ok: true,
            probe_error: String::new(),
            target: String::new(),
            status: "已探测".into(),
        });
        app.videos.push(VideoItem {
            path: dir.join("b.mp4"),
            size: 200,
            vcodec: "h264".into(),
            width: 1920,
            height: 1080,
            probe_ok: true,
            probe_error: String::new(),
            target: String::new(),
            status: "已探测".into(),
        });
        app.videos.push(VideoItem {
            path: dir.join("c.mkv"),
            size: 300,
            vcodec: "hevc".into(),
            width: 1280,
            height: 720,
            probe_ok: true,
            probe_error: String::new(),
            target: String::new(),
            status: "已探测".into(),
        });
        // 前期合并产物：AV1 + 输出命名 + 独苗 → 已合并产物，不生成目标
        app.videos.push(VideoItem {
            path: dir.join("V1.mp4"),
            size: 400,
            vcodec: "av1".into(),
            width: 3840,
            height: 2160,
            probe_ok: true,
            probe_error: String::new(),
            target: String::new(),
            status: "已探测".into(),
        });
        app.regroup();
        assert_eq!(app.videos[3].status, "已合并产物");
        assert!(app.videos[3].target.is_empty());
        // V1.mp4 是 4K 独苗成品被剔除；1920x1080 组为 a,b；1280x720 组为 c（面积降序 → 1920 组在前 = 输出 V1）
        assert_eq!(app.targets.len(), 2);
        assert_eq!(app.targets[0].name, "V1.mp4");
        assert_eq!(app.targets[0].video_count, 2);
        assert_eq!(app.targets[0].orig_total, 300);
        assert_eq!(app.targets[0].status, "待合并");
        assert_eq!(app.targets[1].name, "V2.mp4");
        assert_eq!(app.targets[1].video_count, 1);
        assert_eq!(app.videos[0].target, "V1.mp4");
        assert_eq!(app.videos[1].target, "V1.mp4");
        assert_eq!(app.videos[2].target, "V2.mp4");
        assert_eq!(app.videos[2].status, "待合并");
        // links: 第一条链接指向目标 0，源行 = [0,1]
        assert_eq!(app.video_links.len(), 2);
        assert_eq!(app.video_links[0].1, 0);
        assert_eq!(app.video_links[0].0, vec![0, 1]);
        assert!(app.stats_text().contains("视频 4 · 目标 2"));
        assert!(app.logs.iter().any(|l| l.text.contains("跳过 1 个前期合并产物")));
    }

    #[test]
    fn remove_selected_and_clear_all_update_queue() {        let dir = tmp_dir("queue_ops");
        let mut app = test_app(&dir, OutputMode::Subdir);
        for name in ["a.png", "b.png", "c.png"] {
            app.items.push(QueueItem::pending(
                dir.join(name),
                None,
                flashcomp_core::Format::Png,
                1,
            ));
        }
        app.selected.insert(0);
        app.selected.insert(2);
        app.remove_selected();
        assert_eq!(app.items.len(), 1);
        assert_eq!(app.items[0].path, dir.join("b.png"));
        assert!(app.selected.is_empty());

        app.confirm = Some(Confirm::ClearAll);
        app.do_clear_all();
        assert!(app.items.is_empty());
        assert!(app
            .logs
            .iter()
            .any(|l| l.text.contains("已清空列表（图片 1、视频 0），文件未删除")));
    }

    #[test]
    fn mode_switch_to_overwrite_requires_confirm() {
        let dir = tmp_dir("mode");
        let mut app = test_app(&dir, OutputMode::Subdir);
        app.request_mode(OutputMode::Overwrite);
        assert_eq!(app.mode, OutputMode::Subdir);
        assert_eq!(app.confirm, Some(Confirm::SwitchOverwrite));
        app.confirm = None;
        app.set_mode(OutputMode::Overwrite);
        assert_eq!(app.mode, OutputMode::Overwrite);
        assert!(app.logs.iter().any(|l| l.text.contains("输出模式: 覆盖")));
    }

    #[test]
    fn main_tab_switch_persists_and_survives_theme_toggle() {
        let dir = tmp_dir("tabs");
        let mut app = test_app(&dir, OutputMode::Subdir);
        assert_eq!(app.tab, MainTab::Images);
        assert_eq!(MainTab::from_str("videos"), MainTab::Videos);
        assert_eq!(MainTab::from_str("images"), MainTab::Images);
        assert_eq!(MainTab::from_str("unknown"), MainTab::Images);

        app.set_tab(MainTab::Videos);
        let state_path = dir.join("cfg").join("gui_state.json");
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(v["tab"], "videos");
        assert_eq!(v["theme"], "dark");

        app.toggle_theme();
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(v["tab"], "videos", "切换主题不能把已选标签重置");
        assert_eq!(v["theme"], "light");

        app.set_tab(MainTab::Images);
        let v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&state_path).unwrap()).unwrap();
        assert_eq!(v["tab"], "images");
        assert_eq!(v["theme"], "light");
    }

    #[test]
    fn tab_after_scan_and_click_switch_tabs() {
        assert_eq!(tab_after_scan(MainTab::Images, false, true), MainTab::Videos);
        assert_eq!(tab_after_scan(MainTab::Images, true, true), MainTab::Images);
        assert_eq!(tab_after_scan(MainTab::Videos, true, false), MainTab::Videos);

        let dir = tmp_dir("tab_click");
        let mut app = test_app(&dir, OutputMode::Subdir);

        // 渲染一帧拿到实际标签宽度，再模拟鼠标点击第二个标签
        let run_frame = |app: &mut App, events: Vec<egui::Event>| {
            let mut raw = egui::RawInput::default();
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1000.0, 700.0),
            ));
            raw.events = events;
            let ctx = app.ctx.clone();
            let mut out = ctx.run_ui(raw, |ui| app.ui_central(ui));
            out.textures_delta.clear();
        };
        run_frame(&mut app, Vec::new());
        let galley = {
            let painter = egui::Painter::new(
                app.ctx.clone(),
                egui::LayerId::new(egui::Order::Middle, egui::Id::unique("tab_test")),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1000.0, 700.0)),
            );
            painter.layout_no_wrap(
                "图片列表 (0)".to_string(),
                egui::FontId::proportional(12.5),
                Color32::WHITE,
            )
        };
        let w1 = (galley.size().x + 28.0f32).clamp(136.0, 260.0);
        // tab2 从 x = 10 + w1 + 4 开始
        let cx = 10.0 + w1 + 4.0 + 30.0;
        let pos = egui::pos2(cx, 33.0);
        run_frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
        run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        run_frame(
            &mut app,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::default(),
                },
            ],
        );
        assert_eq!(app.tab, MainTab::Videos, "点击「视频合并」标签应切换到视频页");
    }
}
