//! 后台工作线程：扫描 / 压缩（含动图转码与覆盖阶段）/ 视频探测 / 合并前复查 /
//! 视频合并流水线 / 恢复覆盖。
//!
//! 线程只发 `AppEvent` 并 `request_repaint()`，不触碰 UI 状态。

use crate::events::{AppEvent, LogLevel};
use crate::queue::VideoItem;
use crate::scan;
use eframe::egui;
use flashcomp_core::{
    execute_overwrite, CompressJob, CompressionResult, Config, ImageCompressor, Logger,
    MergePlan, VideoMerger, VideoProbe,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::time::Instant;

fn send(tx: &Sender<AppEvent>, ctx: &egui::Context, ev: AppEvent) {
    let _ = tx.send(ev);
    ctx.request_repaint();
}

fn send_log(tx: &Sender<AppEvent>, ctx: &egui::Context, level: LogLevel, text: impl Into<String>) {
    send(tx, ctx, AppEvent::Log { level, text: text.into() });
}

/// 启动扫描线程（图片 / 视频 / 合并目录 / 覆盖残留）。
pub fn spawn_scan(
    paths: Vec<PathBuf>,
    existing: HashSet<PathBuf>,
    scan_workers: usize,
    mut leftover_seen: HashSet<PathBuf>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let out = scan::scan_paths(&paths, &existing, scan_workers, &mut leftover_seen);
        send(
            &tx,
            &ctx,
            AppEvent::ScanFinished {
                items: out.items,
                videos: out.videos,
                merge_dirs: out.merge_dirs,
                leftover: out.leftover,
                skipped: out.skipped,
                missing: out.missing,
            },
        );
    });
}

/// 并行度口径（与 Python `cfg.parallel.max_workers or os.cpu_count() or 4` 一致）。
pub fn worker_count(cfg: &Config) -> usize {
    if cfg.parallel.max_workers > 0 {
        cfg.parallel.max_workers
    } else {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    }
}

fn compress_one(
    job: &CompressJob,
    compressor: &ImageCompressor,
    cancel: &AtomicBool,
    tx: &Sender<AppEvent>,
    ctx: &egui::Context,
) -> Option<CompressionResult> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let result = compressor.compress(
        &job.path,
        job.root.as_deref(),
        job.known_fmt,
        job.known_size,
    );
    send(
        tx,
        ctx,
        AppEvent::CompressItem {
            root: job.root.clone(),
            result: result.clone(),
        },
    );
    Some(result)
}

/// 启动压缩线程：rayon 并行 → 汇总日志 → 覆盖模式执行覆盖。
pub fn spawn_compress(
    cfg: Config,
    overwrite_mode: bool,
    jobs: Vec<CompressJob>,
    cancel: Arc<AtomicBool>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    logger: Arc<Logger>,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let total = jobs.len();
        let started = Instant::now();
        let mode_str = if overwrite_mode { "覆盖模式" } else { "子目录模式" };
        send_log(&tx, &ctx, LogLevel::Ok, format!("开始压缩 {total} 张图片（{mode_str}）…"));
        logger.info(&format!("GUI 批次开始 — {total} 张图片, 模式={mode_str}"));
        let prio = flashcomp_core::win_perf::restore_priority();
        if !prio.is_empty() {
            logger.warn(&prio);
        }

        let compressor = ImageCompressor::new(cfg.clone());
        let workers = worker_count(&cfg).max(1);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .start_handler(|_| flashcomp_core::win_perf::boost_current_thread())
            .build();
        let results: Vec<CompressionResult> = match pool {
            Ok(pool) => pool.install(|| {
                use rayon::prelude::*;
                jobs.par_iter()
                    .filter_map(|job| compress_one(job, &compressor, &cancel, &tx, &ctx))
                    .collect()
            }),
            Err(_) => jobs
                .iter()
                .filter_map(|job| compress_one(job, &compressor, &cancel, &tx, &ctx))
                .collect(),
        };

        let cancelled = cancel.load(Ordering::Relaxed);
        let processed = results.len();
        let ok = results.iter().filter(|r| r.success && !r.skipped).count();
        let skipped = results.iter().filter(|r| r.skipped).count();
        let failed = results.iter().filter(|r| !r.success).count();

        if cancelled {
            let remain = total.saturating_sub(processed);
            if remain > 0 {
                send_log(
                    &tx,
                    &ctx,
                    LogLevel::Warn,
                    format!("已停止 — 剩余 {remain} 张未处理"),
                );
            }
        }

        let summary = format!("压缩阶段完成: 成功 {ok}，跳过 {skipped}，失败 {failed}");
        send_log(&tx, &ctx, LogLevel::Info, summary.clone());
        logger.info(&format!("GUI 压缩进度 {processed}/{total} — {summary}"));

        // 强制格式转换（转 JPEG 后变大仍按设置保留）：单张不刷屏，汇总一次
        let forced: Vec<&CompressionResult> = results.iter().filter(|r| r.forced_format).collect();
        if !forced.is_empty() {
            let names: Vec<String> = forced
                .iter()
                .take(3)
                .map(|r| {
                    r.input_path
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                })
                .collect();
            let more = if forced.len() > 3 {
                format!(" 等 {} 张", forced.len())
            } else {
                String::new()
            };
            let msg = format!(
                "强制格式转换 {} 张（转 JPEG 后体积变大，按设置保留）: {}{}",
                forced.len(),
                names.join("、"),
                more
            );
            send_log(&tx, &ctx, LogLevel::Warn, msg);
            logger.info(&format!("强制格式转换 {} 张", forced.len()));
        }

        // 覆盖模式：被"停止"截断的半批不执行，防部分覆盖（对齐 Python）
        let partial = cancelled && results.len() < total;
        if overwrite_mode && !results.is_empty() && !partial {
            let report = execute_overwrite(&results, &cfg);
            for (text, level) in &report.logs {
                let lvl = match *level {
                    "ok" => LogLevel::Ok,
                    "warn" => LogLevel::Warn,
                    "error" => LogLevel::Error,
                    _ => LogLevel::Info,
                };
                send_log(&tx, &ctx, lvl, text.clone());
                if lvl == LogLevel::Error {
                    logger.error(text);
                } else {
                    logger.info(text);
                }
            }
        }

        send(
            &tx,
            &ctx,
            AppEvent::CompressFinished {
                processed,
                cancelled,
                elapsed: started.elapsed().as_secs_f32(),
            },
        );
    });
}

// ---------------------------------------------------------------------- #
//  视频：探测 / 合并前复查 / 合并流水线 / 恢复覆盖
// ---------------------------------------------------------------------- #

/// 并行 ffprobe 探测视频列表，完成一个回传一个 `ProbeDone`，最后 `ProbeFinished`。
///
/// SMB 下每个 ffprobe 都要多次网络打开/寻址 moov，串行探测 50 个视频要十几秒；
/// 改为 scan_workers 个并发探测，且结果写入全局探测缓存（后续合并规划直接命中）。
pub fn spawn_probe(
    videos: Vec<PathBuf>,
    cfg: Config,
    cancel: Arc<AtomicBool>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let workers = cfg.io.scan_workers.clamp(1, 16);
        let merger = VideoMerger::new(cfg);
        if merger.is_available() && !videos.is_empty() {
            use rayon::prelude::*;
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(workers)
                .start_handler(|_| flashcomp_core::win_perf::boost_current_thread())
                .build();
            let run = |pool: &rayon::ThreadPool| {
                pool.install(|| {
                    videos.par_iter().for_each(|p| {
                        if cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        let probe = merger.probe(p);
                        send(&tx, &ctx, AppEvent::ProbeDone { probe });
                    });
                });
            };
            match pool {
                Ok(pool) => run(&pool),
                Err(_) => videos.iter().for_each(|p| {
                    if !cancel.load(Ordering::Relaxed) {
                        let probe = merger.probe(p);
                        send(&tx, &ctx, AppEvent::ProbeDone { probe });
                    }
                }),
            }
        }
        send(&tx, &ctx, AppEvent::ProbeFinished);
    });
}

/// 合并前复查：扫合并目录顶层视频，找出"磁盘有但列表没有"（found）与
/// "列表有但磁盘没了"（missing，排除用户移除过的）。
pub fn spawn_refresh(
    dirs: Vec<PathBuf>,
    known: HashSet<PathBuf>,
    exclude: HashSet<PathBuf>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let mut seen = known.clone();
        let mut found: Vec<VideoItem> = Vec::new();
        let mut missing: Vec<PathBuf> = Vec::new();
        for d in &dirs {
            let disk_vec = VideoMerger::scan_videos(d);
            let disk: HashSet<PathBuf> = disk_vec.iter().cloned().collect();
            for p in &known {
                if p.parent() == Some(d.as_path()) && !disk.contains(p) && !exclude.contains(p) {
                    missing.push(p.clone());
                }
            }
            let mut sorted = disk_vec;
            sorted.sort();
            for p in sorted {
                if seen.contains(&p) || exclude.contains(&p) {
                    continue;
                }
                seen.insert(p.clone());
                let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                found.push(VideoItem::new(p, size));
            }
        }
        send(&tx, &ctx, AppEvent::RefreshDone { found, missing });
    });
}

/// 视频合并线程：逐目录规划（plan_directory）→ 全局两级并发流水线 → 逐目录收尾报告。
pub fn spawn_merge(
    cfg: Config,
    dirs: Vec<PathBuf>,
    exclude: HashSet<PathBuf>,
    cancel: Arc<AtomicBool>,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    logger: Arc<Logger>,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let vm_cfg = cfg.video_merge.clone();
        let cw = vm_cfg.concat_workers.max(1);
        let tw = vm_cfg.transcode_workers.max(1);
        send_log(
            &tx,
            &ctx,
            LogLevel::Ok,
            format!(
                "开始视频合并转码 — {} 个目录（合并并发 {cw} / 转码并发 {tw}）…",
                dirs.len()
            ),
        );
        logger.info(&format!(
            "GUI 视频合并开始 — 目录 {} 个 (concat={cw}, transcode={tw})",
            dirs.len()
        ));

        let merger = VideoMerger::new(cfg.clone());
        if !merger.is_available() {
            send_log(&tx, &ctx, LogLevel::Error, "✗ FFmpeg/ffprobe 不可用，无法合并视频。");
            send(&tx, &ctx, AppEvent::MergeFinished);
            return;
        }
        send_log(
            &tx,
            &ctx,
            LogLevel::Info,
            format!(
                "编码器 {} | 质量 {} | 关键帧 {}s | 音频 {} {}(2ch 基准, 按声道放大)",
                merger.encoder_display(),
                vm_cfg.quality,
                trim_f64(vm_cfg.keyframe_interval),
                vm_cfg.audio_codec,
                vm_cfg.audio_bitrate
            ),
        );

        let say = |s: &str| {
            send_log(&tx, &ctx, LogLevel::Info, s.to_string());
            logger.info(s);
        };

        // 阶段 A: 逐目录规划（串行）
        let mut plans: Vec<MergePlan> = Vec::new();
        for d in &dirs {
            if cancel.load(Ordering::Relaxed) {
                send_log(&tx, &ctx, LogLevel::Warn, "已停止 — 剩余目录未规划");
                break;
            }
            send(&tx, &ctx, AppEvent::MergeDirStarted { dir: d.clone() });
            let excl = if exclude.is_empty() { None } else { Some(&exclude) };
            let plan = merger.plan_directory(d, excl, &say);
            plans.push(plan);
        }

        // 阶段 B: 全局两级并发流水线
        let on_start = |directory: &Path, name: &str, phase: &str| {
            send(
                &tx,
                &ctx,
                AppEvent::MergeTaskStarted {
                    directory: directory.to_path_buf(),
                    name: name.to_string(),
                    phase: phase.to_string(),
                },
            );
        };
        merger.run_pipeline(&plans, &say, Some(&cancel), Some(&on_start));

        // 阶段 C: 汇总 + 逐目录报告
        let mut total_merged = 0usize;
        let mut total_skipped = 0usize;
        let mut total_mixed = 0usize;
        let mut total_done = 0usize;
        let mut total_outputs = 0usize;
        for plan in &plans {
            let mut rep = plan.snapshot();
            let summary = merger.finalize_report(&mut rep, &plan.tasks);
            if !summary.is_empty() {
                say(&summary);
            }
            total_merged += rep.merged;
            total_skipped += rep.skipped;
            total_mixed += rep.mixed_groups;
            total_done += rep.already_merged;
            total_outputs += rep.outputs.len();
            send(&tx, &ctx, AppEvent::MergeDirDone { report: rep });
        }

        let mut tail = format!("视频合并结束: 成功 {total_merged} 组, 跳过 {total_skipped} 组");
        if total_mixed > 0 {
            tail.push_str(&format!("（其中 {total_mixed} 组编码不一致已统一转码）"));
        }
        if total_done > 0 {
            tail.push_str(&format!("，{total_done} 个已合并产物未重复处理"));
        }
        if total_outputs > 0 {
            tail.push_str(&format!("，输出 {total_outputs} 个文件"));
        }
        send_log(
            &tx,
            &ctx,
            if total_merged > 0 { LogLevel::Ok } else { LogLevel::Warn },
            tail.clone(),
        );
        logger.info(&tail);
        send(&tx, &ctx, AppEvent::MergeFinished);
    });
}

/// 恢复覆盖线程：把 leftover 里的 compressed/ 残留移回覆盖原图。
pub fn spawn_redo(
    results: Vec<CompressionResult>,
    cfg: Config,
    tx: Sender<AppEvent>,
    ctx: egui::Context,
    logger: Arc<Logger>,
) {
    std::thread::spawn(move || {
        flashcomp_core::win_perf::boost_current_thread();
        let report = execute_overwrite(&results, &cfg);
        for (text, level) in &report.logs {
            let lvl = match *level {
                "ok" => LogLevel::Ok,
                "warn" => LogLevel::Warn,
                "error" => LogLevel::Error,
                _ => LogLevel::Info,
            };
            send_log(&tx, &ctx, lvl, text.clone());
            if lvl == LogLevel::Error {
                logger.error(text);
            } else {
                logger.info(text);
            }
        }
        send(
            &tx,
            &ctx,
            AppEvent::RedoFinished {
                moved: report.moved,
                deleted: report.deleted,
                failed: report.failed,
            },
        );
    });
}

fn trim_f64(v: f64) -> String {
    if (v - v.round()).abs() < 1e-9 {
        format!("{}", v.round() as i64)
    } else {
        let s = format!("{v:.4}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

// 供测试/其它模块复用的占位：确保 VideoProbe 在事件签名中被引用
#[allow(dead_code)]
fn _probe_type_hint(_p: VideoProbe) {}
