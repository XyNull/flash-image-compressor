//! 从 HWiNFO 共享内存读取 CPU 封装功耗 — 对应 Python `hwinfo_power.py`。
//!
//! 前提：HWiNFO64 正在运行且在 Settings → Safety 勾选了 Shared Memory Support。
//! 共享内存 `Global\HWiNFO_SENS_SM2`；v1/v2 元素前段布局相同（sensor 264B /
//! entry 316B），步长取 header 中声明的 size。读不到/已退出/版本不符返回 None。

#![cfg(windows)]

use core::ffi::c_void;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const FILE_MAP_READ: u32 = 0x0004;
const SYNCHRONIZE: u32 = 0x0010_0000;
const WAIT_OBJECT_0: u32 = 0;

const SM_NAME: &str = "Global\\HWiNFO_SENS_SM2";
const SM_MUTEX: &str = "Global\\HWiNFO_SM2_MUTEX";

const HEADER_SIZE: usize = 44;
const SENSOR_FIXED: usize = 264;
const ENTRY_FIXED: usize = 316;
const MAGIC_OK: u32 = 0x5369_5748; // 'HWiS' little-endian
const MAGIC_DEAD: u32 = 0x4441_4544; // 'DAED' little-endian
const TYPE_POWER: u32 = 5;

/// 共享内存读取上限（防异常 header 导致越界读）
const MAX_SM: usize = 64 * 1024 * 1024;
const MAX_SENSORS: usize = 8192;
const MAX_ENTRIES: usize = 65536;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn OpenFileMappingW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(
        handle: *mut c_void,
        access: u32,
        off_hi: u32,
        off_lo: u32,
        bytes: usize,
    ) -> *mut c_void;
    fn UnmapViewOfFile(addr: *const c_void) -> i32;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
    fn ReleaseMutex(handle: *mut c_void) -> i32;
}

struct SmState {
    handle: isize,
    view: *const u8,
    retry_after: Option<Instant>,
}

// 句柄与视图只在持有 STATE 锁时访问
unsafe impl Send for SmState {}

fn state() -> &'static Mutex<SmState> {
    static STATE: OnceLock<Mutex<SmState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(SmState {
            handle: 0,
            view: std::ptr::null(),
            retry_after: None,
        })
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

impl SmState {
    fn close(&mut self) {
        if !self.view.is_null() {
            unsafe {
                UnmapViewOfFile(self.view as *const c_void);
            }
            self.view = std::ptr::null();
        }
        if self.handle != 0 {
            unsafe {
                CloseHandle(self.handle as *mut c_void);
            }
            self.handle = 0;
        }
    }

    fn ensure_open(&mut self) -> bool {
        if !self.view.is_null() {
            return true;
        }
        let now = Instant::now();
        if let Some(t) = self.retry_after {
            if now < t {
                return false;
            }
        }
        let name = wide(SM_NAME);
        unsafe {
            let h = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
            if h.is_null() {
                self.retry_after = Some(now + Duration::from_secs(10));
                return false;
            }
            let view = MapViewOfFile(h, FILE_MAP_READ, 0, 0, 0);
            if view.is_null() {
                CloseHandle(h);
                self.retry_after = Some(now + Duration::from_secs(10));
                return false;
            }
            self.handle = h as isize;
            self.view = view as *const u8;
            self.retry_after = None;
            true
        }
    }

    fn bytes(&self, len: usize) -> Option<&[u8]> {
        if self.view.is_null() || len > MAX_SM {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(self.view, len) })
    }
}

fn le_u32(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn le_f64(b: &[u8], off: usize) -> f64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    f64::from_le_bytes(a)
}

fn decode(raw: &[u8]) -> String {
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    // ANSI/latin-1 字节，按 latin-1 映射为 Unicode（每个字节一个 char）
    raw[..end].iter().map(|&b| b as char).collect::<String>().trim().to_string()
}

/// 返回 CPU 封装功耗（瓦特）；HWiNFO 未运行/无 Shared Memory 支持时返回 None。
pub fn read_cpu_package_watts() -> Option<f64> {
    let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
    if !st.ensure_open() {
        return None;
    }

    // header
    let hdr = {
        let view = st.view;
        if view.is_null() {
            return None;
        }
        unsafe { std::slice::from_raw_parts(view, HEADER_SIZE) }
    };
    let hdr_copy: [u8; HEADER_SIZE] = hdr.try_into().ok()?;
    let magic = le_u32(&hdr_copy, 0);
    let version = le_u32(&hdr_copy, 4);
    let s_off = le_u32(&hdr_copy, 0x14) as usize;
    let s_size = le_u32(&hdr_copy, 0x18) as usize;
    let s_cnt = le_u32(&hdr_copy, 0x1C) as usize;
    let e_off = le_u32(&hdr_copy, 0x20) as usize;
    let e_size = le_u32(&hdr_copy, 0x24) as usize;
    let e_cnt = le_u32(&hdr_copy, 0x28) as usize;

    if magic != MAGIC_OK {
        if magic == MAGIC_DEAD {
            st.close(); // HWiNFO 已退出
        }
        return None;
    }
    if version != 1 && version != 2 {
        return None;
    }
    if e_size < ENTRY_FIXED || e_cnt == 0 || e_cnt > MAX_ENTRIES {
        return None;
    }
    let need = e_off
        .checked_add(e_size.checked_mul(e_cnt)?)?
        .checked_add(16)?;
    if need > MAX_SM {
        return None;
    }

    // 持有 HWiNFO 更新互斥锁（最多等 200ms），防读到撕裂数据
    let mut_name = wide(SM_MUTEX);
    let mutex_guard = unsafe {
        let m = OpenMutexW(SYNCHRONIZE, 0, mut_name.as_ptr());
        if m.is_null() {
            None
        } else if WaitForSingleObject(m, 200) == WAIT_OBJECT_0 {
            Some(m)
        } else {
            CloseHandle(m);
            None
        }
    };

    let result = (|| -> Option<f64> {
        // 传感器名表
        let mut sensor_names: Vec<String> = Vec::new();
        if s_size >= SENSOR_FIXED && s_cnt > 0 && s_cnt <= MAX_SENSORS {
            let s_ok = s_off
                .checked_add(s_size.checked_mul(s_cnt)?)
                .map(|end| end <= MAX_SM)
                .unwrap_or(false);
            if s_ok {
                if let Some(raw) = st.bytes(s_off + s_size * s_cnt) {
                    sensor_names.reserve(s_cnt);
                    for i in 0..s_cnt {
                        let base = s_off + i * s_size;
                        let orig = decode(&raw[base + 8..base + 136]);
                        let user = decode(&raw[base + 136..base + 264]);
                        sensor_names.push(if user.is_empty() { orig } else { user });
                    }
                }
            }
        }

        let raw = st.bytes(need)?;
        let mut cpu_power: Vec<(String, f64)> = Vec::new();
        let mut any_package: Vec<f64> = Vec::new();
        for i in 0..e_cnt {
            let base = e_off + i * e_size;
            let rtype = le_u32(raw, base);
            if rtype != TYPE_POWER {
                continue;
            }
            let sidx = le_u32(raw, base + 4) as usize;
            let mut label = decode(&raw[base + 12..base + 140]);
            if label.is_empty() {
                label = decode(&raw[base + 140..base + 268]);
            }
            let value = le_f64(raw, base + 0x11C);
            if label.is_empty() || value <= 0.0 {
                continue;
            }
            let low = label.to_lowercase();
            let sname = sensor_names
                .get(sidx)
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if sname.contains("cpu") || sname.starts_with("cpu") {
                cpu_power.push((low.clone(), value));
                if low.contains("package") {
                    return Some(value);
                }
            }
            if low.contains("package") {
                any_package.push(value);
            }
        }
        if let Some((_, v)) = cpu_power.first() {
            return Some(*v);
        }
        any_package.first().copied()
    })();

    if let Some(m) = mutex_guard {
        unsafe {
            ReleaseMutex(m);
            CloseHandle(m);
        }
    }
    result
}
