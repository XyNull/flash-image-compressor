//! 外部子进程工具：定位 ffmpeg/ffprobe、隐藏控制台窗口（CREATE_NO_WINDOW）、带超时的捕获执行。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// CREATE_NO_WINDOW（隐藏子进程控制台窗口，对应 Python winproc.NO_WINDOW）
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// 设置子进程隐藏控制台（Windows 专用；其他平台无操作）。
pub fn hide_console(cmd: &mut Command) {
    #[cfg(windows)]
    {
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

/// 对应 `shutil.which`：在 PATH 中查找可执行文件（Windows 自动补 .exe）。
pub fn which(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let cand = dir.join(name);
        if cand.is_file() {
            return Some(cand);
        }
        #[cfg(windows)]
        {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
        }
    }
    None
}

/// 子进程执行结果。
#[derive(Debug, Clone, Default)]
pub struct RunOut {
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub spawn_err: Option<String>,
}

impl RunOut {
    pub fn ok(&self) -> bool {
        self.code == Some(0) && !self.timed_out && self.spawn_err.is_none()
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }

    /// 统一错误描述：超时 / 启动失败 / stderr(或 stdout)
    pub fn err_text(&self) -> String {
        if self.timed_out {
            return "超时".into();
        }
        if let Some(e) = &self.spawn_err {
            return e.clone();
        }
        let e = self.stderr_text();
        if e.is_empty() {
            self.stdout_text().trim().to_string()
        } else {
            e
        }
    }
}

/// 执行子进程并捕获 stdout/stderr；超过 `timeout` 则杀进程并标记 `timed_out`。
///
/// 读管道用独立线程并发读取，避免子进程输出写满管道阻塞。
pub fn run_capture(program: &Path, args: &[String], timeout: Duration) -> RunOut {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return RunOut {
                spawn_err: Some(e.to_string()),
                ..Default::default()
            }
        }
    };
    // 公开的 ffmpeg/ffprobe 子进程无法继承父进程的功耗节流设置：窗口最小化后
    // 会被系统降到 E 核/低频（CPU 封装功耗 ~90W → ~25W）。spawn 后立刻单独关闭。
    #[cfg(windows)]
    {
        crate::win_perf::unthrottle_process(child.id());
    }
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut v);
        }
        v
    });
    let err_handle = thread::spawn(move || {
        let mut v = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut v);
        }
        v
    });

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {
                if start.elapsed() > timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                thread::sleep(Duration::from_millis(8));
            }
            Err(_) => break None,
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    RunOut {
        code: status.and_then(|s| s.code()),
        stdout,
        stderr,
        timed_out,
        spawn_err: None,
    }
}

/// 以完整命令（cmd[0] 为程序路径，其余为参数）执行并捕获输出。
pub fn run_cmd_capture(cmd: &[String], timeout: Duration) -> RunOut {
    let Some((prog, args)) = cmd.split_first() else {
        return RunOut {
            spawn_err: Some("empty command".into()),
            ..Default::default()
        };
    };
    run_capture(Path::new(prog), args, timeout)
}

/// 简化版计数信号量（N 个许可，Drop 归还）；用于限制并发 FFmpeg 进程数。
pub struct Semaphore {
    state: Mutex<usize>,
    cv: Condvar,
}

impl Semaphore {
    pub const fn new(n: usize) -> Self {
        Self {
            state: Mutex::new(n),
            cv: Condvar::new(),
        }
    }

    pub fn acquire(&self) -> Permit<'_> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *g == 0 {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        *g -= 1;
        Permit(self)
    }
}

pub struct Permit<'a>(&'a Semaphore);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut g = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        *g += 1;
        self.0.cv.notify_one();
    }
}

/// Python 风格的 round（四舍六入五成双），用于与 Python 版数值逐位一致。
pub fn py_round(x: f64) -> i64 {
    let f = x.floor();
    let d = x - f;
    let fi = f as i64;
    if d > 0.5 {
        fi + 1
    } else if d < 0.5 {
        fi
    } else if fi % 2 == 0 {
        fi
    } else {
        fi + 1
    }
}
