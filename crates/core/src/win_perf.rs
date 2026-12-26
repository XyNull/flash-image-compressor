//! Windows 后台性能辅助 — 对应 Python `win_perf.py`。
//!
//! 只关闭功耗节流（SetProcessInformation ProcessPowerThrottling）与退出线程
//! EcoQoS（SetThreadInformation ThreadEfficiencyMode=FALSE）；**不改调度优先级**
//! （改成 ABOVE_NORMAL 会让高优先级 worker 饿死 UI 线程）。
//! 批次开始时若已被系统降级到低于 NORMAL，则恢复为 NORMAL。

#![cfg(windows)]

use core::ffi::c_void;

const NORMAL_PRIORITY_CLASS: u32 = 0x0000_0020;
const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;

const PROCESS_POWER_THROTTLING: u32 = 4;
const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;
const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x2;
const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;

const PROCESS_SET_INFORMATION: u32 = 0x0200;
const THREAD_POWER_THROTTLING: u32 = 3;
const THREAD_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;

#[repr(C)]
struct ProcessPowerThrottlingState {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

/// `SetThreadInformation(ThreadPowerThrottling)` 的状态结构（12 字节）。
#[repr(C)]
struct ThreadPowerThrottlingState {
    version: u32,
    control_mask: u32,
    state_mask: u32,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentThread() -> *mut c_void;
    fn GetPriorityClass(handle: *mut c_void) -> u32;
    fn SetPriorityClass(handle: *mut c_void, class: u32) -> i32;
    fn SetProcessInformation(
        process: *mut c_void,
        info_class: u32,
        info: *mut c_void,
        len: u32,
    ) -> i32;
    fn SetThreadInformation(
        thread: *mut c_void,
        info_class: u32,
        info: *mut c_void,
        len: u32,
    ) -> i32;
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
}

/// 进程级优化：关闭执行速度/计时器分辨率节流（不改优先级）。
pub fn boost_process() -> String {
    unsafe {
        let cur = GetCurrentProcess();
        let mut state = ProcessPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        let ok = SetProcessInformation(
            cur,
            PROCESS_POWER_THROTTLING,
            &mut state as *mut _ as *mut c_void,
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        );
        if ok != 0 {
            "Windows 性能优化: 功耗节流=关闭".to_string()
        } else {
            "Windows 性能优化: API 未生效".to_string()
        }
    }
}

/// 线程级优化：退出 EcoQoS（不提高优先级）。线程池/后台线程启动时调用。
///
/// ⚠ 必须用 `ThreadPowerThrottling = 3` + 12 字节状态结构；旧版误用
/// `info_class = 1`（ThreadAbsoluteCpuPriority）+ 4 字节 int，API 返回
/// ERROR_INVALID_PARAMETER(87) 静默失效，最小化后线程仍被降到 E 核/低频。
pub fn boost_current_thread() {
    let _ = boost_current_thread_checked();
}

/// 同 [`boost_current_thread`]，返回 API 是否成功（测试用）。
pub fn boost_current_thread_checked() -> bool {
    unsafe {
        let thread = GetCurrentThread();
        let mut state = ThreadPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
            state_mask: 0, // 0 = 关闭执行速度节流 / 退出 EcoQoS
        };
        SetThreadInformation(
            thread,
            THREAD_POWER_THROTTLING,
            &mut state as *mut _ as *mut c_void,
            std::mem::size_of::<ThreadPowerThrottlingState>() as u32,
        ) != 0
    }
}

/// 对指定进程关闭功耗节流（EcoQoS / 执行速度节流）。
///
/// 关键：Windows 的功耗节流状态**不会**被子进程继承（实测：app 启动时已
/// `boost_process()`，但最小化后它 spawn 的 ffmpeg 子进程仍被降到 ~20W 档）。
/// 因此每个 ffmpeg/ffprobe 子进程 spawn 后都要立刻单独关闭。
pub fn unthrottle_process(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, 0, pid);
        if h.is_null() {
            return false;
        }
        let mut state = ProcessPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            state_mask: 0,
        };
        let ok = SetProcessInformation(
            h,
            PROCESS_POWER_THROTTLING,
            &mut state as *mut _ as *mut c_void,
            std::mem::size_of::<ProcessPowerThrottlingState>() as u32,
        );
        CloseHandle(h);
        ok != 0
    }
}

/// 批次开始时调用：若进程被降到 IDLE/BELOW_NORMAL 则恢复 NORMAL。无需恢复返回 ""。
pub fn restore_priority() -> String {
    unsafe {
        let cur = GetCurrentProcess();
        let cls = GetPriorityClass(cur);
        if cls == IDLE_PRIORITY_CLASS || cls == BELOW_NORMAL_PRIORITY_CLASS {
            if SetPriorityClass(cur, NORMAL_PRIORITY_CLASS) != 0 {
                return "优先级已从低恢复为 NORMAL".to_string();
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    #[test]
    fn throttling_apis_actually_succeed() {
        // 回归：旧实现 class=1 + int 返回 ERROR_INVALID_PARAMETER，静默失效
        assert!(super::boost_current_thread_checked(), "SetThreadInformation(ThreadPowerThrottling) 失败");
        assert!(super::unthrottle_process(std::process::id()), "SetProcessInformation(ProcessPowerThrottling) 失败");
        assert!(super::boost_process().contains("关闭"), "boost_process 未生效");
    }
}
