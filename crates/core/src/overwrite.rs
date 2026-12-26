//! 覆盖模式 — 对应 Python `gui/overwrite.py` 的 `execute_overwrite`。
//!
//! 行为:
//!   - 按压缩产物路径里的 `<subdir_name>`（默认 `compressed`）分段定位目标路径
//!   - `rename` 原子覆盖（先清只读），失败按 `retry_count` + 退避重试
//!   - 原图与压缩图路径不同时删除原图（同样清只读 + 重试）
//!   - 某个 compressed/ 目录下全部成功才删除该目录，任一失败则保留

use crate::compressor::CompressionResult;
use crate::config::Config;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::thread::sleep;
use std::time::Duration;

/// 覆盖阶段结果汇总。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OverwriteReport {
    pub moved: u32,
    pub deleted: u32,
    pub failed: u32,
    /// 面向 GUI 日志的 `(文本, 级别)`，级别取值 `info | ok | warn | error`
    pub logs: Vec<(String, &'static str)>,
}

/// 清除只读属性（对应 Python `clear_readonly`）。
fn clear_readonly(path: &Path) {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
        }
    }
}

/// 在输出路径中定位子目录分段，拆出 `(compressed_dir, target_path)`。
fn split_at_subdir<'a>(output: &'a Path, subdir: &str) -> Option<(PathBuf, PathBuf)> {
    let comps: Vec<Component<'a>> = output.components().collect();
    let idx = comps.iter().position(|c| match c {
        Component::Normal(n) => *n == "compressed" || n.to_str() == Some(subdir),
        _ => false,
    })?;
    let compressed_dir: PathBuf = comps[..=idx].iter().collect();
    let mut target = PathBuf::new();
    for c in comps[..idx].iter().chain(comps[idx + 1..].iter()) {
        target.push(c.as_os_str());
    }
    Some((compressed_dir, target))
}

/// 退避延时：第 attempt 次失败后等待 `lo + (hi-lo)*attempt/retry` 毫秒。
fn backoff_ms(attempt: u32, retry: u32, lo: u64, hi: u64) -> u64 {
    if retry == 0 {
        return lo;
    }
    let l = lo.min(hi);
    let h = lo.max(hi);
    l + (h - l) * attempt as u64 / retry as u64
}

fn replace_with_retry(src: &Path, dst: &Path, retry: u32, lo: u64, hi: u64) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..=retry {
        // 快乐路径直接 rename（MOVEFILE_REPLACE_EXISTING 本身可覆盖普通目标），
        // 省去每次 fs::metadata(dst) 的 SMB stat 往返；仅失败时再清只读/建父目录。
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e.to_string();
                clear_readonly(dst);
                if let Some(parent) = dst.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                if let Ok(()) = fs::rename(src, dst) {
                    return Ok(());
                }
                if attempt < retry {
                    sleep(Duration::from_millis(backoff_ms(attempt, retry, lo, hi)));
                }
            }
        }
    }
    Err(last_err)
}

fn unlink_with_retry(path: &Path, retry: u32, lo: u64, hi: u64) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..=retry {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = e.to_string();
                clear_readonly(path);
                if let Ok(()) = fs::remove_file(path) {
                    return Ok(());
                }
                if attempt < retry {
                    sleep(Duration::from_millis(backoff_ms(attempt, retry, lo, hi)));
                }
            }
        }
    }
    Err(last_err)
}

/// 递归清只读后删除目录（对应 Python `shutil.rmtree(..., onerror=clear_readonly)`）。
fn remove_dir_all_force(dir: &Path) -> std::io::Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(first) => {
            fn clear_tree(dir: &Path) {
                if let Ok(rd) = fs::read_dir(dir) {
                    for entry in rd.flatten() {
                        let p = entry.path();
                        clear_readonly(&p);
                        if p.is_dir() {
                            clear_tree(&p);
                        }
                    }
                }
                clear_readonly(dir);
            }
            clear_tree(dir);
            fs::remove_dir_all(dir).map_err(|_| first)
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    // Windows 路径不区分大小写且分隔符等价：先词法比较，省去两次 canonicalize 的 SMB 文件打开
    let norm = |p: &Path| {
        let s = p.as_os_str().to_string_lossy().replace('/', "\\");
        s.trim_end_matches('\\').to_lowercase()
    };
    if norm(a) == norm(b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

struct OneFileReport {
    moved: bool,
    deleted: bool,
    failed: u32,
    logs: Vec<(String, &'static str)>,
}

struct GroupReport {
    moved: u32,
    deleted: u32,
    failed: u32,
    logs: Vec<(String, &'static str)>,
}

fn process_one_file(
    src: &Path,
    dst: &Path,
    original: &Path,
    retry: u32,
    lo: u64,
    hi: u64,
) -> OneFileReport {
    if let Err(err) = replace_with_retry(src, dst, retry, lo, hi) {
        let src_name = src.file_name().unwrap_or_default().to_string_lossy();
        let dst_name = dst.file_name().unwrap_or_default().to_string_lossy();
        return OneFileReport {
            moved: false,
            deleted: false,
            failed: 1,
            logs: vec![(format!("✗ 覆盖失败: {src_name} → {dst_name}: {err}"), "error")],
        };
    }
    let mut out = OneFileReport {
        moved: true,
        deleted: false,
        failed: 0,
        logs: Vec::new(),
    };
    if original.exists() && !same_path(original, dst) {
        match unlink_with_retry(original, retry, lo, hi) {
            Ok(()) => out.deleted = true,
            Err(err) => {
                out.failed += 1;
                let dst_name = dst.file_name().unwrap_or_default().to_string_lossy();
                let orig_name = original.file_name().unwrap_or_default().to_string_lossy();
                out.logs.push((
                    format!("⚠ 已覆盖 {dst_name}，但删除原图 {orig_name} 失败: {err}"),
                    "warn",
                ));
            }
        }
    }
    out
}

fn process_group(
    comp_dir: &Path,
    triples: &[(PathBuf, PathBuf, PathBuf)],
    retry: u32,
    lo: u64,
    hi: u64,
) -> GroupReport {
    // 组内并行执行网络 rename/unlink，主线程按原顺序汇总，日志与旧版完全一致
    let one = || {
        triples
            .iter()
            .map(|(src, dst, orig)| process_one_file(src, dst, orig, retry, lo, hi))
            .collect::<Vec<_>>()
    };
    let outs = if triples.len() > 1 {
        use rayon::prelude::*;
        triples
            .par_iter()
            .map(|(src, dst, orig)| process_one_file(src, dst, orig, retry, lo, hi))
            .collect::<Vec<_>>()
    } else {
        one()
    };
    let mut all_ok = true;
    let mut moved = 0u32;
    let mut deleted = 0u32;
    let mut failed = 0u32;
    let mut logs = Vec::new();
    for o in outs {
        if !o.moved || o.failed > 0 {
            all_ok = false;
        }
        moved += u32::from(o.moved);
        deleted += u32::from(o.deleted);
        failed += o.failed;
        logs.extend(o.logs);
    }
    if all_ok && moved > 0 {
        match remove_dir_all_force(comp_dir) {
            Ok(()) => {
                let del_info = if deleted > 0 {
                    format!("，删除原图 {deleted} 个")
                } else {
                    String::new()
                };
                logs.push((
                    format!("✓ 已移动 {moved} 个文件{del_info}，已删除 compressed/ 目录"),
                    "ok",
                ));
            }
            Err(e) => {
                logs.push((
                    format!("⚠ 文件已移动，但无法删除目录 {}: {e}", comp_dir.display()),
                    "warn",
                ));
            }
        }
    } else if !all_ok {
        logs.push((
            format!("⚠ 部分失败，保留: {}", comp_dir.display()),
            "warn",
        ));
    }
    GroupReport {
        moved,
        deleted,
        failed,
        logs,
    }
}

/// 执行覆盖：把 `compressed/` 里的产物移回原目录、覆盖原图、清理空壳目录。
pub fn execute_overwrite(results: &[CompressionResult], cfg: &Config) -> OverwriteReport {
    let mut report = OverwriteReport::default();
    report
        .logs
        .push(("正在执行覆盖移动…".to_string(), "warn"));

    let subdir = cfg.output.subdir_name.as_str();
    let mut groups: Vec<(PathBuf, Vec<(PathBuf, PathBuf, PathBuf)>)> = Vec::new();
    for r in results {
        if !r.success || r.skipped {
            continue;
        }
        let Some(out) = r.output_path.as_deref() else {
            continue;
        };
        let Some((comp_dir, target)) = split_at_subdir(out, subdir) else {
            continue;
        };
        match groups.iter_mut().find(|(d, _)| *d == comp_dir) {
            Some((_, v)) => v.push((out.to_path_buf(), target, r.input_path.clone())),
            None => groups.push((comp_dir, vec![(out.to_path_buf(), target, r.input_path.clone())])),
        }
    }

    if groups.is_empty() {
        report.logs.push(("无可覆盖的文件。".to_string(), "info"));
        return report;
    }

    let retry = cfg.overwrite.retry_count;
    let delays = &cfg.overwrite.retry_delay_ms;
    let lo = delays.first().copied().unwrap_or(500);
    let hi = delays.get(1).copied().unwrap_or(lo);

    // 跨组并行（rayon 工作窃取同时覆盖组内并行），结果按组序收集后串行合并，保证日志确定性
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(8)
        .start_handler(|_| crate::win_perf::boost_current_thread())
        .build();
    let group_reports: Vec<GroupReport> = match pool {
        Ok(p) => {
            use rayon::prelude::*;
            p.install(|| {
                groups
                    .par_iter()
                    .map(|(comp_dir, triples)| {
                        process_group(comp_dir, triples, retry, lo, hi)
                    })
                    .collect()
            })
        }
        Err(_) => groups
            .iter()
            .map(|(comp_dir, triples)| process_group(comp_dir, triples, retry, lo, hi))
            .collect(),
    };

    for gr in group_reports {
        report.moved += gr.moved;
        report.deleted += gr.deleted;
        report.failed += gr.failed;
        report.logs.extend(gr.logs);
    }

    report.logs.push((
        format!(
            "覆盖阶段结束: 移动 {}，删除原图 {}，失败 {}",
            report.moved, report.deleted, report.failed
        ),
        if report.failed == 0 { "ok" } else { "warn" },
    ));
    report
}

// ---------------------------------------------------------------------- #
//  残留检测（恢复覆盖）— 对应 Python `gui/overwrite.py` 的 detect_leftover
// ---------------------------------------------------------------------- #

use std::collections::HashSet;

/// 递归查找目录树中所有"含文件的 compressed/ 目录"。
pub fn find_compressed_dirs(root: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(rd) = fs::read_dir(&current) else {
            continue;
        };
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if !ft.is_dir() {
                continue;
            }
            let p = entry.path();
            if entry.file_name() == "compressed" {
                let has_file = fs::read_dir(&p)
                    .map(|rd| rd.flatten().any(|e| e.path().is_file()))
                    .unwrap_or(false);
                if has_file {
                    result.push(p);
                }
            } else {
                stack.push(p);
            }
        }
    }
    result
}

/// 推断压缩产物对应的原图路径（同 stem 不同后缀优先，否则同 stem 任一，最后同名）。
pub fn find_original(comp_dir: &Path, comp_file: &Path) -> PathBuf {
    let parent = comp_dir.parent().unwrap_or_else(|| Path::new(""));
    let stem = comp_file.file_stem();
    let ext = comp_file
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(parent) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_file() && p.file_stem() == stem {
                candidates.push(p);
            }
        }
    }
    for c in &candidates {
        let cext = c
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if cext != ext {
            return c.clone();
        }
    }
    if let Some(first) = candidates.first() {
        return first.clone();
    }
    parent.join(comp_file.file_name().unwrap_or_default())
}

/// 从预收集的父目录文件表推断原图路径（口径同 `find_original`，但不再每次 read_dir）。
fn match_original_from_index(
    by_stem: &std::collections::HashMap<std::ffi::OsString, Vec<PathBuf>>,
    parent: &Path,
    comp_file: &Path,
) -> PathBuf {
    let empty = Vec::new();
    let stem = comp_file.file_stem().unwrap_or_default();
    let candidates = by_stem.get(stem).unwrap_or(&empty);
    let ext = comp_file
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    for c in candidates {
        let cext = c
            .extension()
            .map(|e| format!(".{}", e.to_string_lossy().to_lowercase()))
            .unwrap_or_default();
        if cext != ext {
            return c.clone();
        }
    }
    if let Some(first) = candidates.first() {
        return first.clone();
    }
    parent.join(comp_file.file_name().unwrap_or_default())
}

/// 直接枚举已知 `compressed/` 目录列表检测残留（SMB 友好：每个 comp_dir 与其父目录各只列一次目录）。
///
/// 组间并行、结果按目录与文件名排序合并，`seen` 在主线程顺序更新去重。
pub fn detect_leftover_in_dirs(
    comp_dirs: Vec<PathBuf>,
    seen: &mut HashSet<PathBuf>,
) -> Vec<CompressionResult> {
    let mut dirs = comp_dirs;
    dirs.sort();
    dirs.dedup();

    let scan_one = |comp_dir: &Path| -> Vec<(PathBuf, PathBuf, u64)> {
        let mut files: Vec<(PathBuf, u64)> = fs::read_dir(comp_dir)
            .map(|rd| {
                rd.flatten()
                    .filter_map(|e| {
                        let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
                        if !is_file {
                            return None;
                        }
                        let size = e.metadata().map(|m| m.len()).unwrap_or(0);
                        Some((e.path(), size))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if files.is_empty() {
            return Vec::new();
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let parent = comp_dir.parent().unwrap_or_else(|| Path::new(""));
        let mut by_stem: std::collections::HashMap<std::ffi::OsString, Vec<PathBuf>> =
            std::collections::HashMap::new();
        if let Ok(rd) = fs::read_dir(parent) {
            for e in rd.flatten() {
                let is_file = e.file_type().map(|t| t.is_file()).unwrap_or(false);
                if is_file {
                    if let Some(stem) = e.path().file_stem().map(|s| s.to_os_string()) {
                        by_stem.entry(stem).or_default().push(e.path());
                    }
                }
            }
        }
        files
            .into_iter()
            .map(|(f, size)| {
                let orig = match_original_from_index(&by_stem, parent, &f);
                (orig, f, size)
            })
            .collect()
    };

    let grouped: Vec<Vec<(PathBuf, PathBuf, u64)>> = if dirs.len() > 1 {
        use rayon::prelude::*;
        dirs.par_iter().map(|d| scan_one(d)).collect()
    } else {
        dirs.iter().map(|d| scan_one(d)).collect()
    };

    let mut found = Vec::new();
    for g in grouped {
        for (orig, f, size) in g {
            if !seen.insert(f.clone()) {
                continue;
            }
            found.push(CompressionResult {
                input_path: orig,
                output_path: Some(f),
                success: true,
                original_size: size,
                output_size: size,
                fmt: Some(crate::detector::Format::Jpeg),
                ..Default::default()
            });
        }
    }
    found
}

/// 检测拖入目录中的 compressed/ 残留（崩溃/中断遗留的未覆盖压缩产物）。
///
/// `seen` 为已报告过的产物路径（会被原地更新去重）。
pub fn detect_leftover(paths: &[PathBuf], seen: &mut HashSet<PathBuf>) -> Vec<CompressionResult> {
    let mut comp_dirs = Vec::new();
    for path in paths {
        if path.is_file() {
            continue;
        }
        comp_dirs.extend(find_compressed_dirs(path));
    }
    detect_leftover_in_dirs(comp_dirs, seen)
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
            .join(format!("ow_{}_{}_{}", name, std::process::id(), n));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ok_result(input: PathBuf, output: PathBuf) -> CompressionResult {
        CompressionResult {
            input_path: input,
            output_path: Some(output),
            success: true,
            ..Default::default()
        }
    }

    #[test]
    fn moves_output_and_deletes_old_format_original() {
        let dir = tmp_dir("basic");
        let orig = dir.join("a.png");
        let comp_dir = dir.join("compressed");
        let out = comp_dir.join("a.jpg");
        fs::create_dir_all(&comp_dir).unwrap();
        fs::write(&orig, b"orig-png").unwrap();
        fs::write(&out, b"new-jpg").unwrap();

        let report = execute_overwrite(&[ok_result(orig.clone(), out.clone())], &Config::default());
        assert_eq!((report.moved, report.deleted, report.failed), (1, 1, 0), "logs={:?}", report.logs);
        assert!(!orig.exists(), "旧后缀原图应删除");
        assert!(dir.join("a.jpg").exists(), "产物应移动到父目录");
        assert_eq!(fs::read(dir.join("a.jpg")).unwrap(), b"new-jpg");
        assert!(!comp_dir.exists(), "空的 compressed/ 应被删除");
    }

    #[test]
    fn overwrites_same_name_and_readonly_files() {
        let dir = tmp_dir("readonly");
        let orig = dir.join("a.jpg");
        let comp_dir = dir.join("compressed");
        let out = comp_dir.join("a.jpg");
        fs::create_dir_all(&comp_dir).unwrap();
        fs::write(&orig, b"old").unwrap();
        fs::write(&out, b"new").unwrap();
        // 原图设为只读，覆盖应成功
        let mut perms = fs::metadata(&orig).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&orig, perms).unwrap();

        let report = execute_overwrite(&[ok_result(orig.clone(), out.clone())], &Config::default());
        assert_eq!((report.moved, report.failed), (1, 0));
        assert_eq!(fs::read(&orig).unwrap(), b"new");
        // 同路径不算"删除原图"
        assert_eq!(report.deleted, 0);
        assert!(!comp_dir.exists());
    }

    #[test]
    fn removes_compressed_dir_with_leftover_files_after_all_ok() {
        // 与 Python `shutil.rmtree(compressed_dir)` 一致：本组全部成功后整目录删除。
        let dir = tmp_dir("leftover");
        let orig = dir.join("b.png");
        let comp_dir = dir.join("compressed");
        let out = comp_dir.join("b.jpg");
        fs::create_dir_all(&comp_dir).unwrap();
        fs::write(&orig, b"x").unwrap();
        fs::write(&out, b"y").unwrap();
        fs::write(comp_dir.join("other.jpg"), b"z").unwrap();

        let report = execute_overwrite(&[ok_result(orig, out)], &Config::default());
        assert_eq!(report.moved, 1);
        assert!(dir.join("b.jpg").exists());
        assert!(!comp_dir.exists(), "全部成功后 compressed/ 整目录删除");
    }

    #[test]
    fn folder_root_preserves_subdirs() {
        let dir = tmp_dir("nested");
        let sub = dir.join("sub");
        let comp = sub.join("compressed");
        fs::create_dir_all(&comp).unwrap();
        let orig = sub.join("c.png");
        let out = comp.join("c.jpg");
        fs::write(&orig, b"o").unwrap();
        fs::write(&out, b"n").unwrap();

        let report = execute_overwrite(&[ok_result(orig.clone(), out)], &Config::default());
        assert_eq!(report.moved, 1);
        assert!(sub.join("c.jpg").exists(), "应回到子目录原位");
        assert!(!orig.exists());
        assert!(!comp.exists());
    }

    #[test]
    fn split_at_subdir_matches_compressed_component() {
        let (d, t) = split_at_subdir(Path::new("D:/pics/compressed/sub/a.jpg"), "compressed").unwrap();
        assert_eq!(d, PathBuf::from("D:/pics/compressed"));
        assert_eq!(t, PathBuf::from("D:/pics/sub/a.jpg"));
        assert!(split_at_subdir(Path::new("D:/pics/a.jpg"), "compressed").is_none());
    }

    #[test]
    fn parallel_overwrite_multiple_groups_and_files() {
        let dir = tmp_dir("par_multi");
        let mut inputs = Vec::new();
        for g in 0..3 {
            let sub = if g == 0 { dir.clone() } else { dir.join(format!("g{g}")) };
            let comp = sub.join("compressed");
            fs::create_dir_all(&comp).unwrap();
            for i in 0..8 {
                let orig = sub.join(format!("p{g}_{i}.png"));
                let out = comp.join(format!("p{g}_{i}.jpg"));
                fs::write(&orig, b"old-png").unwrap();
                fs::write(&out, b"new-jpg").unwrap();
                inputs.push((orig, out));
            }
        }
        let results: Vec<CompressionResult> = inputs
            .iter()
            .map(|(o, out)| ok_result(o.clone(), out.clone()))
            .collect();
        let rep = execute_overwrite(&results, &Config::default());
        assert_eq!((rep.moved, rep.deleted, rep.failed), (24, 24, 0), "logs={:?}", rep.logs);
        for (orig, out) in &inputs {
            assert!(!orig.exists(), "原 png 已删除");
            assert_eq!(fs::read(out.parent().unwrap().parent().unwrap().join(out.file_name().unwrap())).unwrap(), b"new-jpg");
            assert!(!out.parent().unwrap().exists(), "compressed 目录已清理");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
