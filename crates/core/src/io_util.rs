//! SMB / 本地通用 I/O 辅助：
//! - 网络路径识别（UNC 前缀 + 映射盘 `GetDriveTypeW == DRIVE_REMOTE`，按盘根缓存）；
//! - Windows 打开文件时启用共享删除/读写（避免与其它进程冲突），并按用途设置
//!   `FILE_FLAG_RANDOM_ACCESS`（只读 32B 文件头，禁止重定向器预读整段）或
//!   `FILE_FLAG_SEQUENTIAL_SCAN`（整文件顺序读取）；
//! - 带大小提示与复用线程缓冲区的整文件读取（避免 std `read_to_end` 额外 stat）；
//! - 已创建目录缓存（避免每张图在 SMB 上重复 `create_dir_all` 逐层 stat）；
//! - 跨设备 `rename` 失败回退 `copy` 的移动；跳过 `compressed/` 的并行目录遍历。

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};

#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;

/// 打开文件用途（决定缓存提示标志）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// 只读文件头若干字节（禁用 SMB 预读，避免为 32 字节拉取几十 KB）。
    Header,
    /// 顺序整读（顺序扫描提示）。
    Sequential,
}

const FILE_SHARE_ALL: u32 = 0x0000_0001 | 0x0000_0002 | 0x0000_0004; // READ | WRITE | DELETE
#[cfg(windows)]
const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
#[cfg(windows)]
const FILE_FLAG_RANDOM_ACCESS: u32 = 0x1000_0000;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetDriveTypeW(lpRootPathName: *const u16) -> u32;
}

/// 判断路径是否位于 SMB / 网络驱动器（结果按盘根或共享前缀简单缓存）。
pub fn is_network_path(path: &Path) -> bool {
    use std::path::{Component, Prefix};

    let comps: Vec<Component<'_>> = path.components().collect();
    if let Some(Component::Prefix(p)) = comps.first() {
        match p.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => return true,
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => {
                #[cfg(windows)]
                {
                    let root = format!("{}:\\", d as char);
                    static CACHE: OnceLock<Mutex<std::collections::HashMap<String, bool>>> =
                        OnceLock::new();
                    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
                    if let Some(v) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&root) {
                        return *v;
                    }
                    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
                    // DRIVE_REMOTE = 4
                    let is_remote = unsafe { GetDriveTypeW(wide.as_ptr()) } == 4;
                    cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(root, is_remote);
                    return is_remote;
                }
                #[cfg(not(windows))]
                return false;
            }
            _ => return false,
        }
    }
    false
}

/// 用系统默认关联打开文件或目录（等价于 Python `os.startfile`）。
///
/// 走 `ShellExecuteW` 而非直接启动 `explorer.exe`，以遵循第三方文件管理器
/// （例如 Arke 接管 `Folder\shell\open`）的默认关联，避免 explorer 启动失败
/// （0xc0000142）或绕过用户选择的文件管理器。
#[cfg(windows)]
pub fn open_with_shell(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn ShellExecuteW(
            hwnd: *mut std::ffi::c_void,
            lpOperation: *const u16,
            lpFile: *const u16,
            lpParameters: *const u16,
            lpDirectory: *const u16,
            nShowCmd: i32,
        ) -> isize;
    }

    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    const SW_SHOWNORMAL: i32 = 1;
    let ret = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            std::ptr::null(),
            wide.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    if ret > 32 {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "系统默认程序打开失败（ShellExecuteW 代码 {ret}）：{}",
            path.display()
        )))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub fn open_with_shell(path: &Path) -> io::Result<()> {
    std::process::Command::new("xdg-open").arg(path).spawn()?;
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn open_with_shell(path: &Path) -> io::Result<()> {
    std::process::Command::new("open").arg(path).spawn()?;
    Ok(())
}

/// 以针对用途优化的标志打开只读文件。
pub fn open_read(path: &Path, mode: ReadMode) -> io::Result<fs::File> {
    let mut opt = fs::OpenOptions::new();
    opt.read(true);
    #[cfg(windows)]
    {
        opt.share_mode(FILE_SHARE_ALL);
        let flags = match mode {
            ReadMode::Header => FILE_FLAG_RANDOM_ACCESS,
            ReadMode::Sequential => FILE_FLAG_SEQUENTIAL_SCAN,
        };
        opt.custom_flags(flags);
    }
    #[cfg(not(windows))]
    let _ = mode;
    opt.open(path)
}

thread_local! {
    static READ_BUF: std::cell::RefCell<Vec<u8>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// 整文件读入内存：按 `size_hint` 预分配，以 256KB 块顺序读取（复用线程缓冲，零额外 stat）。
pub fn read_all(path: &Path, size_hint: u64) -> io::Result<Vec<u8>> {
    let mut f = open_read(path, ReadMode::Sequential)?;
    let cap = size_hint.min(256 * 1024 * 1024) as usize;
    let mut out = Vec::with_capacity(cap.max(4096));
    READ_BUF.with(|cell| -> io::Result<()> {
        let mut buf = cell.borrow_mut();
        if buf.len() != 256 * 1024 {
            buf.resize(256 * 1024, 0);
        }
        loop {
            let n = f.read(&mut buf[..])?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok(())
    })?;
    Ok(out)
}

/// 确保目录已创建（命中缓存则零系统调用）。
pub fn ensure_dir_cached(cache: &Mutex<HashSet<PathBuf>>, dir: &Path) -> io::Result<()> {
    if cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(dir)
    {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(dir.to_path_buf());
    Ok(())
}

/// 写文件（复用目录缓存；写失败时清除缓存、重建目录并重试一次）。
pub fn write_file_cached_dir(
    cache: &Mutex<HashSet<PathBuf>>,
    path: &Path,
    data: &[u8],
) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return fs::write(path, data);
    };
    if parent.as_os_str().is_empty() {
        return fs::write(path, data);
    }
    ensure_dir_cached(cache, parent)?;
    match fs::write(path, data) {
        Ok(()) => Ok(()),
        Err(first_err) => {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(parent);
            let _ = fs::create_dir_all(parent);
            match fs::write(path, data) {
                Ok(()) => {
                    cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(parent.to_path_buf());
                    Ok(())
                }
                Err(_) => Err(first_err),
            }
        }
    }
}

/// 移动文件：优先 rename，跨卷/失败时回退 copy + remove（copy 覆盖已存在目标）。
pub fn move_file(src: &Path, dst: &Path) -> io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(_) => {
            if let Some(parent) = dst.parent() {
                let _ = fs::create_dir_all(parent);
            }
            fs::copy(src, dst)?;
            let _ = fs::remove_file(src);
            Ok(())
        }
    }
}

/// 生成本地临时目录下唯一的暂存文件路径（父目录已尽力创建；文件本身由调用方写出）。
pub fn unique_local_temp(prefix: &str, ext: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join("flash_comp_stage");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{prefix}_{pid}_{nanos}_{n}.{ext}"))
}

/// `walk_directories` 的结果。
#[derive(Debug, Default)]
pub struct WalkResult {
    /// 非 `compressed/` 目录内的常规文件 `(路径, 大小)`，按路径排序（确定性）。
    pub files: Vec<(PathBuf, u64)>,
    /// 遍历中遇到的名为 `compressed` 的目录（未深入，交由残留检测直接枚举其文件）。
    pub compressed_dirs: Vec<PathBuf>,
}

struct WalkState {
    queue: VecDeque<PathBuf>,
    /// 已入队过的目录（防止拖入重叠目录时重复枚举同一子树）。
    seen_dirs: HashSet<PathBuf>,
    /// 队列中 + 正在处理中的目录数。
    outstanding: usize,
    files: Vec<(PathBuf, u64)>,
    comp_dirs: Vec<PathBuf>,
}

fn walk_one_dir(state: &Mutex<WalkState>, cv: &Condvar, dir: &Path) {
    let mut children: Vec<PathBuf> = Vec::new();
    let mut files: Vec<(PathBuf, u64)> = Vec::new();
    let mut comps: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for entry in rd.flatten() {
            let name = entry.file_name();
            if name == "compressed" {
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_dir() {
                    comps.push(entry.path());
                }
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                children.push(entry.path());
            } else if ft.is_file() {
                let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                files.push((entry.path(), size));
            }
        }
    }

    let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
    let mut added = 0usize;
    for c in children {
        if g.seen_dirs.insert(c.clone()) {
            g.queue.push_back(c);
            added += 1;
        }
    }
    g.outstanding += added;
    // 当前目录处理完成，从 outstanding 中扣掉 1。
    g.outstanding = g.outstanding.saturating_sub(1);
    g.files.extend(files);
    g.comp_dirs.extend(comps);
    drop(g);
    cv.notify_all();
}

fn walk_worker(state: &Mutex<WalkState>, cv: &Condvar) {
    loop {
        let dir = {
            let mut g = state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(d) = g.queue.pop_front() {
                    break Some(d);
                }
                if g.outstanding == 0 {
                    break None;
                }
                // 超时兜底，防止任何意外计数失衡导致扫描线程永久挂起。
                let (ng, _) = cv
                    .wait_timeout(g, std::time::Duration::from_millis(500))
                    .unwrap_or_else(|e| e.into_inner());
                g = ng;
            }
        };
        match dir {
            Some(d) => walk_one_dir(state, cv, &d),
            None => break,
        }
    }
}

/// 并行枚举多个根目录（不进入任何 `compressed/` 子目录，但收集其路径）。
///
/// SMB 下每个目录的 `FindFirstFile` 都是一次网络往返，并行展开目录树
/// 相比单线程 DFS 在多子目录场景提速显著；同一棵子树不会被重叠根重复遍历。
pub fn walk_directories(roots: &[PathBuf], scan_workers: usize) -> WalkResult {
    let mut initial_queue = VecDeque::new();
    let mut seen_dirs = HashSet::new();
    for r in roots {
        if seen_dirs.insert(r.clone()) {
            initial_queue.push_back(r.clone());
        }
    }
    let outstanding = initial_queue.len();
    if outstanding == 0 {
        return WalkResult::default();
    }

    let state = Mutex::new(WalkState {
        queue: initial_queue,
        seen_dirs,
        outstanding,
        files: Vec::new(),
        comp_dirs: Vec::new(),
    });
    let cv = Condvar::new();
    let workers = scan_workers.clamp(1, 64);

    if workers <= 1 || roots.len() <= 1 {
        // 根少或单线程：仍可用并行线程处理子目录；仅当 workers==1 时原地跑。
        if workers == 1 {
            walk_worker(&state, &cv);
        } else {
            std::thread::scope(|s| {
                for _ in 0..workers {
                    s.spawn(|| walk_worker(&state, &cv));
                }
            });
        }
    } else {
        std::thread::scope(|s| {
            for _ in 0..workers {
                s.spawn(|| walk_worker(&state, &cv));
            }
        });
    }

    let mut st = state.into_inner().unwrap_or_else(|e| e.into_inner());
    st.files.sort_by(|a, b| a.0.cmp(&b.0));
    st.comp_dirs.sort();
    st.comp_dirs.dedup();
    WalkResult {
        files: st.files,
        compressed_dirs: st.comp_dirs,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_root(name: &str) -> PathBuf {
        let p = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../target/test-tmp")
            .join(format!("iou_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn network_path_detection() {
        assert!(is_network_path(Path::new(r"\\192.168.2.96\download\a.png")));
        assert!(is_network_path(Path::new(r"\\?\UNC\192.168.2.96\download\a.png")));
        assert!(!is_network_path(Path::new(r"C:\Users\test\a.png")));
        assert!(!is_network_path(Path::new("relative/a.png")));
    }

    #[test]
    fn parallel_walk_skips_compressed_and_dedupes_overlapping_roots() {
        let root = tmp_root("walk");
        let sub1 = root.join("a/b/c");
        let comp = root.join("a/compressed");
        fs::create_dir_all(&sub1).unwrap();
        fs::create_dir_all(&comp).unwrap();
        fs::write(root.join("a/1.png"), b"12345").unwrap();
        fs::write(sub1.join("2.png"), b"12").unwrap();
        fs::write(comp.join("1.jpg"), b"xx").unwrap();

        let res = walk_directories(&[root.clone(), root.join("a")], 8);
        assert_eq!(res.files.len(), 2, "重叠根不应重复枚举子树，且不进入 compressed");
        assert_eq!(res.compressed_dirs, vec![root.join("a/compressed")]);
        assert_eq!(res.files[0].1 + res.files[1].1, 7);
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(windows)]
    #[test]
    fn open_with_shell_rejects_missing_path_without_panic() {
        let missing = PathBuf::from(r"C:\__flashcomp_nonexistent_9f3a1c__");
        assert!(open_with_shell(&missing).is_err());
    }

    #[test]
    fn write_cached_and_read_all_roundtrip() {
        let root = tmp_root("write");
        let cache = Mutex::new(HashSet::new());
        let p1 = root.join("sub/a.bin");
        let p2 = root.join("sub/b.bin");
        write_file_cached_dir(&cache, &p1, b"hello").unwrap();
        write_file_cached_dir(&cache, &p2, b"world!").unwrap();
        assert_eq!(read_all(&p1, 5).unwrap(), b"hello");
        assert_eq!(read_all(&p2, 6).unwrap(), b"world!");
        assert!(cache.lock().unwrap().contains(&root.join("sub")));
        let _ = fs::remove_dir_all(&root);
    }
}
