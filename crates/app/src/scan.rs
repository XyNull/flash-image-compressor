//! 扫描拖入路径：递归枚举文件 → 魔数识别 → 图片入队 / 视频入列 / 合并目录 / 覆盖残留
//! （对应 Python `gui/workers.py` 的 `ScanThread`）。

use crate::events::ScannedItem;
use crate::queue::VideoItem;
use flashcomp_core::io_util;
use flashcomp_core::{
    detect_format, detect_leftover_in_dirs, CompressionResult, Format, VIDEO_EXTS,
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

fn is_video_ext(p: &Path) -> bool {
    let Some(ext) = p.extension() else { return false };
    let lower = ext.to_string_lossy().to_lowercase();
    VIDEO_EXTS.iter().any(|v| {
        let v_no_dot = &v.as_bytes()[1..];
        v_no_dot.eq_ignore_ascii_case(lower.as_bytes())
    })
}

/// 收集候选文件 `(path, size)`（并行目录遍历，跳过 `compressed/` 子目录）。
#[allow(dead_code)]
pub fn collect_candidates(paths: &[PathBuf]) -> Vec<(PathBuf, u64)> {
    let mut dir_roots = Vec::new();
    let mut out = Vec::new();
    for p in paths {
        let Ok(meta) = fs::metadata(p) else {
            continue;
        };
        if meta.is_file() {
            out.push((p.clone(), meta.len()));
        } else if meta.is_dir() {
            dir_roots.push(p.clone());
        }
    }
    out.extend(io_util::walk_directories(&dir_roots, 8).files);
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// 扫描结果汇总（对齐 Python `ScanThread.done` 的信号参数）。
#[derive(Debug, Default)]
pub struct ScanOutcome {
    pub items: Vec<ScannedItem>,
    pub videos: Vec<VideoItem>,
    pub merge_dirs: Vec<PathBuf>,
    pub leftover: Vec<CompressionResult>,
    pub skipped: usize,
    pub missing: usize,
}

/// 扫描入口（SMB 优化版）。
///
/// - 每个拖入路径只做一次 `fs::metadata`，复用结果推断目录/文件/缺失与大小；
/// - 目录树并行枚举（`walk_directories`），一趟同时拿到候选文件与 `compressed/` 目录，
///   避免残留检测第二次全树递归；
/// - 已在列表（`existing`）与本次重复的路径在打开文件前剔除；
/// - 已知视频扩展名（`VIDEO_EXTS`）直接按视频规则分类，不逐个打开读 32B 魔数（NAS 视频目录大省）；
/// - 其余候选并行魔数识别入图片队列。
pub fn scan_paths(
    paths: &[PathBuf],
    existing: &HashSet<PathBuf>,
    scan_workers: usize,
    leftover_seen: &mut HashSet<PathBuf>,
) -> ScanOutcome {
    let workers = scan_workers.max(1);

    // 单次 stat 收集所有输入路径元信息
    let mut metas: Vec<(PathBuf, Option<fs::Metadata>)> = Vec::with_capacity(paths.len());
    let mut missing = 0usize;
    for p in paths {
        match fs::metadata(p) {
            Ok(m) => metas.push((p.clone(), Some(m))),
            Err(_) => {
                missing += 1;
                metas.push((p.clone(), None));
            }
        }
    }

    let mut merge_dirs: Vec<PathBuf> = Vec::new();
    let mut input_dirs: Vec<PathBuf> = Vec::new();
    let mut candidates: Vec<(PathBuf, u64)> = Vec::new();
    for (p, meta_opt) in &metas {
        let Some(meta) = meta_opt else { continue };
        if meta.is_dir() {
            if !merge_dirs.contains(p) {
                merge_dirs.push(p.clone());
            }
            input_dirs.push(p.clone());
        } else if meta.is_file() {
            candidates.push((p.clone(), meta.len()));
            if is_video_ext(p) {
                if let Some(parent) = p.parent() {
                    if !merge_dirs.iter().any(|d| d == parent) {
                        merge_dirs.push(parent.to_path_buf());
                    }
                }
            }
        }
    }

    // 并行展开目录树（跳过 compressed/，同时返回 compressed 目录列表）
    let walk = io_util::walk_directories(&input_dirs, workers);
    candidates.extend(walk.files);

    let merge_dir_set: HashSet<PathBuf> = merge_dirs.iter().cloned().collect();
    let mut videos = Vec::new();
    let mut to_detect: Vec<(PathBuf, u64)> = Vec::new();
    let mut skipped = 0usize;
    let mut seen: HashSet<PathBuf> = HashSet::new();

    for (p, size) in candidates {
        if !seen.insert(p.clone()) {
            continue;
        }
        if is_video_ext(&p) {
            // 视频不读魔数（与魔数必不命中图片的 MP4/MTS 等一致），直接按扩展名规则分类
            let in_merge_dir = p
                .parent()
                .map(|par| merge_dir_set.contains(par))
                .unwrap_or(false);
            if in_merge_dir {
                videos.push(VideoItem::new(p, size));
            } else {
                skipped += 1;
            }
            continue;
        }
        if existing.contains(&p) {
            continue;
        }
        to_detect.push((p, size));
    }

    // 魔数识别（读文件头 32B，已禁用 SMB 预读）：文件多时并行
    let detected: Vec<(PathBuf, u64, Option<Format>)> = if to_detect.len() <= 4 {
        to_detect
            .into_iter()
            .map(|(p, s)| {
                let fmt = detect_format(&p);
                (p, s, fmt)
            })
            .collect()
    } else {
        use rayon::prelude::*;
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .start_handler(|_| flashcomp_core::win_perf::boost_current_thread())
            .build();
        match pool {
            Ok(pool) => pool.install(|| {
                to_detect
                    .par_iter()
                    .map(|(p, s)| {
                        let fmt = detect_format(p);
                        (p.clone(), *s, fmt)
                    })
                    .collect()
            }),
            Err(_) => to_detect
                .into_iter()
                .map(|(p, s)| {
                    let fmt = detect_format(&p);
                    (p, s, fmt)
                })
                .collect(),
        }
    };

    let mut items = Vec::new();
    for (p, size, fmt) in detected {
        if let Some(fmt) = fmt.filter(|f| f.is_supported()) {
            let root = input_dirs
                .iter()
                .find(|d| p.starts_with(d))
                .map(|d| d.to_path_buf());
            items.push(ScannedItem {
                path: p,
                root,
                fmt,
                size,
            });
        } else {
            skipped += 1;
        }
    }

    // 复用已收集的 compressed 目录做残留检测（O(1) 每文件匹配，不再二次全树扫描）
    let leftover = detect_leftover_in_dirs(walk.compressed_dirs, leftover_seen);
    ScanOutcome {
        items,
        videos,
        merge_dirs,
        leftover,
        skipped,
        missing,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    static SEQ: AtomicU32 = AtomicU32::new(0);

    fn tmp_dir(name: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("scan_{}_{}_{}", name, std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];

    #[test]
    fn scans_dir_skips_non_images_and_compressed_subdir() {
        let dir = tmp_dir("basic");
        let sub = dir.join("sub");
        let comp = dir.join("compressed");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&comp).unwrap();
        fs::write(dir.join("a.png"), PNG_1X1).unwrap();
        fs::write(sub.join("b.png"), PNG_1X1).unwrap();
        fs::write(comp.join("old.jpg"), PNG_1X1).unwrap();
        fs::write(dir.join("note.txt"), b"hello").unwrap();
        // 顶层视频（假数据，仅按扩展名分类；不探测内容）
        fs::write(dir.join("clip.mp4"), b"not-real-video").unwrap();
        // 子目录视频不参与合并（只收顶层）
        fs::write(sub.join("deep.mp4"), b"x").unwrap();

        let mut seen = HashSet::new();
        let out = scan_paths(&[dir.clone()], &HashSet::new(), 2, &mut seen);
        assert_eq!(out.missing, 0);
        assert_eq!(out.items.len(), 2, "compressed/ 内旧产物不重复入队");
        for it in &out.items {
            assert_eq!(it.fmt, Format::Png);
            assert_eq!(it.root.as_deref(), Some(dir.as_path()));
        }
        assert_eq!(out.videos.len(), 1, "只收拖入目录顶层视频");
        assert_eq!(out.videos[0].path, dir.join("clip.mp4"));
        assert_eq!(out.videos[0].status, "待探测");
        assert_eq!(out.merge_dirs, vec![dir.clone()]);
        // note.txt 与 sub/deep.mp4：deep.mp4 不在 merge_dir 顶层 → 计入跳过
        assert_eq!(out.skipped, 2, "note.txt + 子目录里的视频");

        // 再次扫描：existing 去重后不重复返回
        let existing: HashSet<PathBuf> = out.items.iter().map(|i| i.path.clone()).collect();
        let out2 = scan_paths(&[dir.clone()], &existing, 2, &mut seen);
        assert!(out2.items.is_empty());

        // 不存在的路径计数
        let out3 = scan_paths(&[dir.join("nope")], &existing, 2, &mut seen);
        assert_eq!(out3.missing, 1);
    }

    #[test]
    fn detects_leftover_under_compressed_subdir() {
        let dir = tmp_dir("leftover");
        let comp = dir.join("compressed");
        fs::create_dir_all(&comp).unwrap();
        fs::write(dir.join("orig.png"), PNG_1X1).unwrap();
        fs::write(comp.join("orig.jpg"), b"leftover-bytes").unwrap();
        let mut seen = HashSet::new();
        let out = scan_paths(&[dir.clone()], &HashSet::new(), 2, &mut seen);
        assert_eq!(out.leftover.len(), 1);
        assert_eq!(
            out.leftover[0].output_path.as_deref(),
            Some(comp.join("orig.jpg").as_path())
        );
        assert_eq!(out.leftover[0].input_path, dir.join("orig.png"));
        assert!(seen.contains(&comp.join("orig.jpg")));
        // 已见集合去重
        let out2 = scan_paths(&[dir.clone()], &HashSet::new(), 2, &mut seen);
        assert!(out2.leftover.is_empty());
    }

    #[test]
    fn parallel_scan_nested_overlapping_and_existing() {
        let root = tmp_dir("par_overlap");
        for d in 0..12 {
            let sub = root.join(format!("d{d:02}/sub"));
            fs::create_dir_all(&sub).unwrap();
            for j in 0..4 {
                fs::write(sub.join(format!("im_{d}_{j}.png")), PNG_1X1).unwrap();
            }
        }
        fs::write(root.join("top.mp4"), b"fake-mp4").unwrap();
        fs::write(root.join("note.txt"), b"note").unwrap();
        let mut seen_left = HashSet::new();
        // 同时拖入 root 和 root/d03/sub（重叠子树）不应产生重复项
        let out = scan_paths(
            &[root.clone(), root.join("d03/sub")],
            &HashSet::new(),
            16,
            &mut seen_left,
        );
        assert_eq!(out.items.len(), 12 * 4, "重叠根目录不重复入队");
        assert_eq!(out.videos.len(), 1, "顶层 mp4 直接按扩展名入视频列");
        assert_eq!(out.missing, 0);

        let existing: HashSet<PathBuf> = out.items.iter().take(20).map(|i| i.path.clone()).collect();
        let out2 = scan_paths(&[root.clone()], &existing, 16, &mut seen_left);
        assert_eq!(out2.items.len(), 12 * 4 - 20, "existing 项在打开前被过滤");
        let _ = fs::remove_dir_all(&root);
    }

    /// 局域网 SMB 实测基准（默认跳过，不影响常规测试）：
    /// 用法：`FLASHCOMP_SMB_BENCH_DIR='V:\' cargo test -p flash-image-compressor smb_remote_bench -- --ignored --nocapture`
    /// 在 `<DIR>` 下自建两套完全相同的隔离测试集（仅删除这两个自建目录），A/B 交叉对比旧流程与新流程。
    #[test]
    #[ignore]
    fn smb_remote_bench() {
        use image::ImageEncoder;
        use flashcomp_core::{CompressJob, Config, ImageCompressor};
        use std::time::Instant;

        let Some(base) = std::env::var_os("FLASHCOMP_SMB_BENCH_DIR").map(PathBuf::from) else {
            eprintln!("skip: 未设置 FLASHCOMP_SMB_BENCH_DIR");
            return;
        };
        let pid = std::process::id();
        let root_a = base.join(format!("__flash_smb_bench_set_a_{pid}"));
        let root_b = base.join(format!("__flash_smb_bench_set_b_{pid}"));
        assert!(!root_a.exists() && !root_b.exists(), "基准目录已存在，拒绝覆盖/删除");
        fs::create_dir_all(&root_a).unwrap();
        fs::create_dir_all(&root_b).unwrap();

        // 生成确定性可压缩 RGB 图：默认一半 ~2.7MB、一半 ~6.3MB；
        // 设 FLASHCOMP_SMB_BENCH_SMALL_ONLY=1 时全部 ~1MB（小于默认 2MB 预读阈值，验证单次内存读取路径）
        let small_only = std::env::var_os("FLASHCOMP_SMB_BENCH_SMALL_ONLY").is_some();
        let make_png = |w: u32, h: u32, seed: u32| -> Vec<u8> {
            let mut img = image::RgbImage::new(w, h);
            for (x, y, p) in img.enumerate_pixels_mut() {
                let n = ((x.wrapping_mul(31) ^ y.wrapping_mul(17) ^ seed.wrapping_mul(131)) & 0x3f) as u8;
                p.0 = [
                    ((x as f32 * 0.15).sin() * 90.0 + 120.0) as u8 + n / 2,
                    ((y as f32 * 0.11).cos() * 90.0 + 120.0) as u8 + n / 2,
                    n.wrapping_add((x ^ y) as u8 & 0x1f),
                ];
            }
            let mut buf = std::io::Cursor::new(Vec::new());
            image::codecs::png::PngEncoder::new(&mut buf)
                .write_image(img.as_raw(), w, h, image::ExtendedColorType::Rgb8)
                .unwrap();
            buf.into_inner()
        };
        let png_small = if small_only { make_png(680, 520, 1) } else { make_png(1100, 850, 1) };
        let png_large = if small_only { make_png(700, 530, 2) } else { make_png(1700, 1300, 2) };
        eprintln!(
            "生成的测试图: small={:.2}MB, large={:.2}MB",
            png_small.len() as f64 / 1048576.0,
            png_large.len() as f64 / 1048576.0
        );

        for root in [&root_a, &root_b] {
            for d in 0..12 {
                let sub = root.join(format!("album_{d:02}/inner"));
                fs::create_dir_all(&sub).unwrap();
                for j in 0..10 {
                    let bytes = if (d + j) % 3 == 0 { &png_large } else { &png_small };
                    fs::write(sub.join(format!("pic_{d:02}_{j:02}.png")), bytes).unwrap();
                }
            }
            for v in 0..16 {
                fs::write(root.join(format!("clip_{v:02}.mp4")), b"\x00\x00\x00\x18ftypisom-fake-video").unwrap();
            }
            fs::write(root.join("readme.txt"), b"hello not an image").unwrap();
        }

        // ---------- 旧扫描复刻（与改动前 scan.rs 逐行同构） ----------
        fn old_scan_dir(root: &Path, out: &mut Vec<(PathBuf, u64)>) {
            let mut stack = vec![root.to_path_buf()];
            while let Some(cur) = stack.pop() {
                let Ok(rd) = fs::read_dir(&cur) else { continue };
                for entry in rd.flatten() {
                    if entry.file_name() == "compressed" { continue; }
                    let Ok(ft) = entry.file_type() else { continue };
                    if ft.is_dir() {
                        stack.push(entry.path());
                    } else if ft.is_file() {
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        out.push((entry.path(), size));
                    }
                }
            }
        }
        fn old_scan(
            paths: &[PathBuf],
            existing: &HashSet<PathBuf>,
            scan_workers: usize,
            leftover_seen: &mut HashSet<PathBuf>,
        ) -> ScanOutcome {
            let missing = paths.iter().filter(|p| !p.exists()).count();
            let mut candidates = Vec::new();
            for p in paths {
                if let Ok(meta) = fs::metadata(p) {
                    if meta.is_file() { candidates.push((p.clone(), meta.len())); }
                    else if meta.is_dir() { old_scan_dir(p, &mut candidates); }
                }
            }
            let detected: Vec<(PathBuf, u64, Option<Format>)> = {
                use rayon::prelude::*;
                candidates.par_iter().map(|(p, s)| (p.clone(), *s, detect_format(p))).collect()
            };
            let _ = scan_workers;
            let mut merge_dirs: Vec<PathBuf> = Vec::new();
            for p in paths {
                if p.is_dir() && !merge_dirs.contains(p) { merge_dirs.push(p.clone()); }
            }
            let input_dirs: Vec<&Path> = paths.iter().filter(|p| p.is_dir()).map(|p| p.as_path()).collect();
            let mut items = Vec::new();
            let mut videos = Vec::new();
            let mut skipped = 0usize;
            let mut seen: HashSet<PathBuf> = HashSet::new();
            let mut seen_video: HashSet<PathBuf> = HashSet::new();
            for (p, size, fmt) in detected {
                if let Some(fmt) = fmt.filter(|f| f.is_supported()) {
                    if existing.contains(&p) || !seen.insert(p.clone()) { continue; }
                    let root = input_dirs.iter().find(|d| p.starts_with(d)).map(|d| d.to_path_buf());
                    items.push(ScannedItem { path: p, root, fmt, size });
                    continue;
                }
                let lower = p.extension().map(|e| format!(".{}", e.to_string_lossy().to_lowercase())).unwrap_or_default();
                let in_merge_dir = p.parent().map(|par| merge_dirs.iter().any(|d| d == par)).unwrap_or(false);
                if VIDEO_EXTS.contains(&lower.as_str()) && in_merge_dir {
                    if seen_video.insert(p.clone()) { videos.push(VideoItem::new(p, size)); }
                } else { skipped += 1; }
            }
            let leftover = flashcomp_core::detect_leftover(paths, leftover_seen);
            ScanOutcome { items, videos, merge_dirs, leftover, skipped, missing }
        }

        let cfg = Config::default();

        // ---------- 旧压缩 I/O 流程复刻（仅 I/O 策略不同，JPEG 编码参数与公式完全一致） ----------
        fn to_rgb_ref(img: image::DynamicImage) -> image::RgbImage { img.to_rgb8() }
        fn encode_jpeg_ref(img: &image::RgbImage, q: u8, progressive: bool, optimize: bool) -> Vec<u8> {
            let mut buf = Vec::with_capacity(64 * 1024);
            let mut enc = jpeg_encoder::Encoder::new(&mut buf, q);
            enc.set_progressive(progressive);
            enc.set_optimized_huffman_tables(optimize);
            enc.encode(img.as_raw(), img.width() as u16, img.height() as u16, jpeg_encoder::ColorType::Rgb).unwrap();
            buf
        }
        fn old_compress_one(cmp_cfg: &Config, job: &CompressJob) -> flashcomp_core::CompressionResult {
            use image::ImageReader;
            let input = &job.path;
            let root = job.root.as_deref();
            let fmt = job.known_fmt.unwrap_or(Format::Png);
            let original_size = job.known_size.unwrap_or(0);
            // 旧版：先单独开文件做动图判定
            let animated = flashcomp_core::animated::is_animated(fmt, input);
            if animated {
                return flashcomp_core::CompressionResult { skipped: true, success: true, ..Default::default() };
            }
            let threshold = (cmp_cfg.io.small_file_threshold_mb * 1024.0 * 1024.0) as u64;
            let file_data = if original_size > 0 && original_size <= threshold {
                fs::read(input).ok()
            } else { None };
            let ifmt = fmt.image_format().unwrap();
            let img = match file_data.as_deref() {
                Some(b) => ImageReader::with_format(std::io::Cursor::new(b), ifmt).decode().unwrap(),
                None => {
                    let f = fs::File::open(input).unwrap();
                    ImageReader::with_format(std::io::BufReader::new(f), ifmt).decode().unwrap()
                }
            };
            let mut img = to_rgb_ref(img);
            let target_bytes = (cmp_cfg.compression.target_size_mb * 1024.0 * 1024.0) as u64;
            let mut scale_count = 0u32;
            let final_bytes = loop {
                let fb = encode_jpeg_ref(&img, cmp_cfg.compression.quality.min(100), cmp_cfg.compression.progressive, cmp_cfg.compression.optimize);
                let fsz = fb.len() as u64;
                if fsz <= target_bytes { break fb; }
                scale_count += 1;
                if scale_count > cmp_cfg.compression.max_scale_iterations { break fb; }
                let ratio = fsz as f64 / target_bytes.max(1) as f64;
                let scale = ((ratio.sqrt()) * 0.97).max(1.05);
                let nw = ((img.width() as f64 / scale) as u32).max(1);
                let nh = ((img.height() as f64 / scale) as u32).max(1);
                img = image::imageops::resize(&img, nw, nh, image::imageops::FilterType::Lanczos3);
            };
            let final_size = final_bytes.len() as u64;
            let stem = input.file_stem().unwrap().to_string_lossy();
            let out_path = if let Some(r) = root {
                let rel = input.strip_prefix(r).unwrap();
                let mut o = r.join("compressed");
                if let Some(par) = rel.parent() { if !par.as_os_str().is_empty() { o = o.join(par); } }
                o.join(format!("{stem}.jpg"))
            } else {
                input.parent().unwrap().join("compressed").join(format!("{stem}.jpg"))
            };
            if final_size >= original_size && original_size > 0 && fmt != Format::Jpeg {
                return flashcomp_core::CompressionResult {
                    input_path: input.clone(), success: true, skipped: true,
                    skip_reason: Some("larger".into()), original_size, output_size: final_size, ..Default::default()
                };
            }
            fs::create_dir_all(out_path.parent().unwrap()).unwrap();
            fs::write(&out_path, &final_bytes).unwrap();
            flashcomp_core::CompressionResult {
                input_path: input.clone(), output_path: Some(out_path), success: true,
                original_size, output_size: final_size, scale_count, fmt: Some(fmt), ..Default::default()
            }
        }

        // ---------- 旧覆盖流程（串行、每步 stat/canonicalize） ----------
        fn old_overwrite(results: &[flashcomp_core::CompressionResult]) {
            for r in results {
                if !r.success || r.skipped { continue; }
                let out = r.output_path.as_ref().unwrap();
                let target = r.input_path.parent().unwrap().join(out.file_name().unwrap());
                let mut moved_ok = false;
                for _ in 0..3 {
                    if let Ok(m) = fs::metadata(&target) {
                        if m.permissions().readonly() {
                            let mut p = m.permissions(); p.set_readonly(false); let _ = fs::set_permissions(&target, p);
                        }
                    }
                    if fs::rename(out, &target).is_ok() { moved_ok = true; break; }
                }
                if moved_ok && r.input_path.exists() {
                    let _ = fs::canonicalize(&r.input_path);
                    let _ = fs::canonicalize(&target);
                    let _ = fs::remove_file(&r.input_path);
                }
            }
        }

        let run_scan_old = |root: &PathBuf| {
            let mut ls = HashSet::new();
            let t = Instant::now();
            let o = old_scan(&[root.clone()], &HashSet::new(), 16, &mut ls);
            (t.elapsed().as_secs_f64(), o)
        };
        let run_scan_new = |root: &PathBuf| {
            let mut ls = HashSet::new();
            let t = Instant::now();
            let o = scan_paths(&[root.clone()], &HashSet::new(), 16, &mut ls);
            (t.elapsed().as_secs_f64(), o)
        };
        let make_jobs = |items: &[crate::events::ScannedItem]| -> Vec<CompressJob> {
            items.iter().map(|it| CompressJob {
                path: it.path.clone(), root: it.root.clone(),
                known_fmt: Some(it.fmt), known_size: Some(it.size),
            }).collect()
        };

        // 第 1 轮：A 跑旧、B 跑新（冷/半冷缓存）
        let (ts_a1, oa1) = run_scan_old(&root_a);
        let (ts_b1, ob1) = run_scan_new(&root_b);
        assert_eq!(oa1.items.len(), ob1.items.len());
        assert_eq!(oa1.leftover.len(), ob1.leftover.len());

        let jobs_a1 = make_jobs(&oa1.items);
        let jobs_b1 = make_jobs(&ob1.items);
        let compressor = ImageCompressor::new(cfg.clone());
        let pool = rayon::ThreadPoolBuilder::new().num_threads(20).build().unwrap();
        let (tc_a1, res_a1) = {
            use rayon::prelude::*;
            let t = Instant::now();
            let r = pool.install(|| jobs_a1.par_iter().map(|j| old_compress_one(&cfg, j)).collect::<Vec<_>>());
            (t.elapsed().as_secs_f64(), r)
        };
        let (tc_b1, res_b1) = {
            let t = Instant::now();
            let r = pool.install(|| flashcomp_core::compress_batch(&compressor, &jobs_b1));
            let el = t.elapsed().as_secs_f64();
            assert!(r.iter().all(|x| x.success || x.skipped), "新压缩出现失败: {:?}", r.iter().filter(|x| !x.success).map(|x| &x.error).collect::<Vec<_>>());
            (el, r)
        };

        // 交叉第 2 轮扫描（扫描不改文件：A 换跑新、B 换跑旧）
        let (ts_a2_new, _) = run_scan_new(&root_a);
        let (ts_b2_old, _) = run_scan_old(&root_b);

        let to_a1 = {
            let t = Instant::now();
            old_overwrite(&res_a1);
            t.elapsed().as_secs_f64()
        };
        let to_b1 = {
            let t = Instant::now();
            let r = flashcomp_core::execute_overwrite(&res_b1, &cfg);
            assert_eq!(r.failed, 0, "新覆盖失败: {:?}", r.logs);
            t.elapsed().as_secs_f64()
        };

        println!("SMB_BENCH_RESULT dir={} files={} videos=16", base.display(), ob1.items.len());
        println!("SMB_BENCH scan_round1 (冷/首跑): old={ts_a1:.3}s new={ts_b1:.3}s (old items={} new items={})", oa1.items.len(), ob1.items.len());
        println!("SMB_BENCH scan_round2 (交叉复跑): A_new={ts_a2_new:.3}s B_old={ts_b2_old:.3}s");
        println!("SMB_BENCH compress_old_io={tc_a1:.3}s compress_new_io={tc_b1:.3}s (ok_a={} ok_b={})", res_a1.iter().filter(|r| r.success && !r.skipped).count(), res_b1.iter().filter(|r| r.success && !r.skipped).count());
        println!("SMB_BENCH overwrite_old_seq={to_a1:.3}s overwrite_new_par={to_b1:.3}s");
        let _ = fs::remove_dir_all(&root_a);
        let _ = fs::remove_dir_all(&root_b);
        assert!(!root_a.exists() && !root_b.exists(), "基准目录清理失败");
    }

    /// 局域网 SMB 动图转 MP4 本地暂存验证（设 `FLASHCOMP_SMB_BENCH_DIR` 后 `--ignored` 运行）。
    #[test]
    #[ignore]
    fn smb_animated_mp4_staging_check() {
        use image::codecs::gif::{GifEncoder, Repeat};
        use flashcomp_core::{Config, ImageCompressor};

        let Some(base) = std::env::var_os("FLASHCOMP_SMB_BENCH_DIR").map(PathBuf::from) else {
            return;
        };
        let dir = base.join(format!("__flash_smb_anim_check_{}", std::process::id()));
        assert!(!dir.exists());
        fs::create_dir_all(&dir).unwrap();

        // 构造 16 帧 320x320 动图 GIF（满足 NVENC HEVC 最小帧尺寸限制，且原 GIF 体积大于转码 MP4）
        let mut gif_buf = Vec::new();
        {
            let mut enc = GifEncoder::new(&mut gif_buf);
            enc.set_repeat(Repeat::Infinite).unwrap();
            for f in 0..16u32 {
                let rgba = image::RgbaImage::from_fn(320, 320, |x, y| {
                    let n = ((x.wrapping_mul(73) ^ y.wrapping_mul(37) ^ f.wrapping_mul(97)) & 0xff) as u8;
                    image::Rgba([(x ^ y) as u8, n, ((x + y) / 2) as u8, 255])
                });
                enc.encode_frame(image::Frame::new(rgba)).unwrap();
            }
        }
        let gif_path = dir.join("anim_sample.gif");
        fs::write(&gif_path, &gif_buf).unwrap();

        let cfg = Config::default();
        let cmp = ImageCompressor::new(cfg);
        let r = cmp.compress(&gif_path, None, Some(Format::Gif), Some(gif_buf.len() as u64));
        let out_ok = r.output_path.as_ref().map(|o| o.starts_with(&dir) && o.exists()).unwrap_or(false);
        let out_size = r.output_size;
        let _ = fs::remove_dir_all(&dir);
        assert!(r.success && r.is_video, "动图转码应成功: {:?}", r.error);
        assert!(out_ok && out_size > 0, "MP4 成品应已写回 NAS 且非空 (size={out_size})");
    }
}
