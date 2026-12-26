//! 体积变化文本口径 — 与 Python 版 `compressor.fmt_saving_pct` 保持完全一致。
//!
//! 全项目统一约定：**变小(节省)显示 `-x%`，变大显示 `+x%`**；
//! 绝对值不足 0.5% 显示 `0%`（避免 `-0%` / `+0%`）；缺值显示 `—`。

/// 体积变化率文本（GUI 表格 / 合并流图浮窗 / 日志共用）。
pub fn fmt_saving_pct(output_size: u64, original_size: u64) -> String {
    if output_size == 0 || original_size == 0 {
        return "—".to_string();
    }
    let pct = (1.0 - output_size as f64 / original_size as f64) * 100.0;
    if pct.abs() < 0.5 {
        return "0%".to_string();
    }
    if pct > 0.0 {
        format!("-{pct:.0}%")
    } else {
        format!("+{:.0}%", -pct)
    }
}

/// 体积是否变大（GUI 用它决定"警告色 vs 节省色"口径）。
pub fn is_larger(output_size: u64, original_size: u64) -> bool {
    original_size != 0 && output_size > original_size
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saving_sign_convention() {
        assert_eq!(fmt_saving_pct(500, 1000), "-50%");
        assert_eq!(fmt_saving_pct(1500, 1000), "+50%");
        assert_eq!(fmt_saving_pct(0, 1000), "—");
        assert_eq!(fmt_saving_pct(1000, 0), "—");
        assert_eq!(fmt_saving_pct(999, 1000), "0%");
        assert_eq!(fmt_saving_pct(1003, 1000), "0%");
    }

    #[test]
    fn larger() {
        assert!(is_larger(101, 100));
        assert!(!is_larger(100, 100));
        assert!(!is_larger(0, 0));
    }
}
