//! 配置加载模块 — 与 Python 版 `config.py` 的默认值、深合并语义一致。
//!
//! - 文件不存在 → 自动生成带中文注释的默认 `config.toml` 并返回默认配置；
//! - 用户配置缺项自动补默认（serde `#[serde(default)]` + 各段 `Default`），
//!   未知项忽略（不设 `deny_unknown_fields`）——等价于 Python 的深合并；
//! - `update_config_file` 用 `toml_edit` 写回，**保留行内注释与排版**。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// 首次运行自动生成的默认配置文件内容（带中文注释，随二进制内嵌）。
pub const CONFIG_TEMPLATE: &str = include_str!("config.toml.template");

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CompressionConfig {
    pub quality: u8,
    pub target_size_mb: f64,
    pub scale_step: f64,
    pub max_scale_iterations: u32,
    pub output_format: String,
    pub background_color: [u8; 3],
    pub progressive: bool,
    pub optimize: bool,
    pub force_convert: bool,
}

impl Default for CompressionConfig {
    fn default() -> Self {
        Self {
            quality: 90,
            target_size_mb: 5.0,
            scale_step: 0.9,
            max_scale_iterations: 6,
            output_format: "jpeg".into(),
            background_color: [255, 255, 255],
            progressive: true,
            optimize: true,
            force_convert: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OutputConfig {
    pub subdir_name: String,
    pub default_mode: String,
}

impl Default for OutputConfig {
    fn default() -> Self {
        Self {
            subdir_name: "compressed".into(),
            default_mode: "subdir".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ParallelConfig {
    pub max_workers: usize,
}

impl Default for ParallelConfig {
    fn default() -> Self {
        Self { max_workers: 0 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct IoConfig {
    pub small_file_threshold_mb: f64,
    pub scan_workers: usize,
}

impl Default for IoConfig {
    fn default() -> Self {
        Self {
            small_file_threshold_mb: 2.0,
            scan_workers: 8,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OverwriteConfig {
    pub retry_count: u32,
    pub retry_delay_ms: Vec<u64>,
}

impl Default for OverwriteConfig {
    fn default() -> Self {
        Self {
            retry_count: 2,
            retry_delay_ms: vec![500, 1000],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VideoConfig {
    pub crf: i32,
    pub encoder_priority: Vec<String>,
    pub timeout: u64,
    pub extension: String,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            crf: 28,
            encoder_priority: vec!["nvidia".into(), "intel_qsv".into(), "cpu".into()],
            timeout: 300,
            extension: "mp4".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct VideoMergeConfig {
    pub encoder: String,
    pub fallback_encoder: String,
    pub quality: i32,
    pub qsv_preset: String,
    pub qsv_profile: String,
    pub keyframe_interval: f64,
    pub audio_codec: String,
    pub audio_profile: String,
    pub audio_bitrate: String,
    pub keep_channels: bool,
    pub tolerance_px: u32,
    pub max_videos_per_group: u32,
    pub max_output_files: u32,
    pub output_prefix: String,
    pub output_extension: String,
    pub overwrite_existing: bool,
    pub mixed_codec_merge: bool,
    pub timeout: u64,
    pub concat_workers: usize,
    pub transcode_workers: usize,
    pub concat_genpts: bool,
    pub normalize_pts: bool,
    pub duration_check: bool,
    pub duration_tolerance_pct: f64,
    pub duration_tolerance_min_s: f64,
    pub duration_repair: bool,
}

impl Default for VideoMergeConfig {
    fn default() -> Self {
        Self {
            encoder: "av1_qsv".into(),
            fallback_encoder: "libsvtav1".into(),
            quality: 26,
            qsv_preset: "veryfast".into(),
            qsv_profile: "main".into(),
            keyframe_interval: 2.0,
            audio_codec: "aac".into(),
            audio_profile: "aac_low".into(),
            audio_bitrate: "192k".into(),
            keep_channels: true,
            tolerance_px: 100,
            max_videos_per_group: 100,
            max_output_files: 10,
            output_prefix: "V".into(),
            output_extension: "mp4".into(),
            overwrite_existing: false,
            mixed_codec_merge: true,
            timeout: 3600,
            concat_workers: 10,
            transcode_workers: 2,
            concat_genpts: true,
            normalize_pts: true,
            duration_check: true,
            duration_tolerance_pct: 3.0,
            duration_tolerance_min_s: 1.0,
            duration_repair: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UiConfig {
    pub max_name_len: usize,
    pub max_path_len: usize,
    pub title: String,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            max_name_len: 22,
            max_path_len: 55,
            title: "图片压缩工具箱".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LoggingConfig {
    pub log_dir: String,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            log_dir: "./logs".into(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(default)]
pub struct Config {
    pub compression: CompressionConfig,
    pub output: OutputConfig,
    pub parallel: ParallelConfig,
    pub io: IoConfig,
    pub overwrite: OverwriteConfig,
    pub video: VideoConfig,
    pub video_merge: VideoMergeConfig,
    pub ui: UiConfig,
    pub logging: LoggingConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("读取配置失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("解析配置失败: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("配置文档不合法: {0}")]
    Edit(String),
}

/// 应用名子目录（用于用户配置目录）。
pub const APP_DIR_NAME: &str = "flash-image-compressor";
/// 可选环境变量覆盖：指定后配置文件直接放在该目录（用于测试或自定义位置）。
pub const CONFIG_DIR_ENV: &str = "FLASHCOMP_CONFIG_DIR";

fn home_dir_from_env() -> Option<PathBuf> {
    if let Some(v) = std::env::var_os("USERPROFILE").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v));
    }
    if let Some(v) = std::env::var_os("HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(v));
    }
    let drive = std::env::var_os("HOMEDRIVE").unwrap_or_default();
    let path = std::env::var_os("HOMEPATH").unwrap_or_default();
    if !drive.is_empty() && !path.is_empty() {
        let mut buf = drive;
        buf.push(path);
        return Some(PathBuf::from(buf));
    }
    None
}

/// 用户级配置目录（默认 `~/.config/flash-image-compressor`），与 exe 所在位置无关。
///
/// 优先级：`FLASHCOMP_CONFIG_DIR` 环境变量 > `%USERPROFILE%\.config`（`HOME` / `HOMEDRIVE+HOMEPATH`
/// 兜底）> 系统临时目录兜底。目录本身不保证已创建（`load_config` 首次写入时创建）。
pub fn app_config_dir() -> PathBuf {
    if let Some(v) = std::env::var_os(CONFIG_DIR_ENV).filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    if let Some(home) = home_dir_from_env() {
        return home.join(".config").join(APP_DIR_NAME);
    }
    std::env::temp_dir().join(APP_DIR_NAME)
}

/// 旧版默认配置目录（2026-12-23 短暂使用的 `%APPDATA%\flash-image-compressor`）。
fn legacy_appdata_config_dir() -> Option<PathBuf> {
    std::env::var_os("APPDATA")
        .filter(|s| !s.is_empty())
        .map(|v| PathBuf::from(v).join(APP_DIR_NAME))
        .or_else(|| {
            home_dir_from_env().map(|h| {
                h.join("AppData")
                    .join("Roaming")
                    .join(APP_DIR_NAME)
            })
        })
}

/// 默认配置路径：`<用户配置目录>/config.toml`（exe 放在任意位置均读写同一份配置）。
pub fn default_config_path() -> PathBuf {
    app_config_dir().join("config.toml")
}

/// 默认日志目录（`log_dir = "./logs"` 相对用户配置目录解析，即 `~/.config/flash-image-compressor/logs`）。
pub fn default_log_dir() -> PathBuf {
    app_config_dir().join("logs")
}

/// 迁移旧目录的 `config.toml`、`gui_state.json` 与 `logs/*.log`。
///
/// 只在目标文件尚不存在时复制（不覆盖已有文件，也不删除旧文件）。
fn migrate_legacy_into(legacy_dir: &Path, target_dir: &Path) {
    if legacy_dir == target_dir {
        return;
    }
    let legacy_cfg = legacy_dir.join("config.toml");
    let target_cfg = target_dir.join("config.toml");
    if !target_cfg.exists() && legacy_cfg.is_file() {
        let _ = fs::create_dir_all(target_dir);
        let _ = fs::copy(&legacy_cfg, &target_cfg);
    }
    let legacy_state = legacy_dir.join("gui_state.json");
    let target_state = target_dir.join("gui_state.json");
    if !target_state.exists() && legacy_state.is_file() {
        let _ = fs::create_dir_all(target_dir);
        let _ = fs::copy(&legacy_state, &target_state);
    }
    // 历史日志按文件名补缺复制（同日已存在的不覆盖，避免冲掉新日志）
    let legacy_logs = legacy_dir.join("logs");
    if let Ok(rd) = fs::read_dir(&legacy_logs) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("log") {
                continue;
            }
            let dst = target_dir.join("logs").join(entry.file_name());
            if !dst.exists() {
                let _ = fs::create_dir_all(target_dir.join("logs"));
                let _ = fs::copy(&p, &dst);
            }
        }
    }
}

/// 加载配置：文件不存在则写入默认模板并返回默认配置。
///
/// 若加载的是默认配置路径且尚不存在，按「旧 `%APPDATA%` 目录 → exe 同目录」顺序
/// 把旧 `config.toml` / `gui_state.json` / `logs/*.log` 迁移到 `~/.config` 下
/// （不覆盖已有文件，也不删除旧文件），否则生成默认模板。
/// 用户配置与默认值按字段合并（缺项补默认、未知项忽略）。
pub fn load_config(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        if path == default_config_path() {
            if let Some(parent) = path.parent() {
                if let Some(appdata_legacy) = legacy_appdata_config_dir() {
                    migrate_legacy_into(&appdata_legacy, parent);
                }
                let legacy_dir = std::env::current_exe()
                    .ok()
                    .and_then(|p| p.parent().map(Path::to_path_buf));
                if let Some(ld) = legacy_dir {
                    migrate_legacy_into(&ld, parent);
                }
            }
        }
        if !path.exists() {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(parent);
                }
            }
            fs::write(path, CONFIG_TEMPLATE)?;
            return Ok(Config::default());
        }
    }
    let text = fs::read_to_string(path)?;
    let cfg: Config = toml::from_str(&text)?;
    Ok(cfg)
}

/// 设置对话框写回用的值类型（覆盖本项目全部配置字段形态）。
#[derive(Debug, Clone, PartialEq)]
pub enum ConfigValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    IntArray(Vec<i64>),
    StrArray(Vec<String>),
}

impl ConfigValue {
    pub fn to_toml_value(&self) -> toml_edit::Value {
        match self {
            ConfigValue::Bool(b) => toml_edit::Value::from(*b),
            ConfigValue::Int(i) => toml_edit::Value::from(*i),
            ConfigValue::Float(f) => toml_edit::Value::from(*f),
            ConfigValue::Str(s) => toml_edit::Value::from(s.as_str()),
            ConfigValue::IntArray(v) => {
                let mut arr = toml_edit::Array::new();
                for i in v {
                    arr.push(*i);
                }
                toml_edit::Value::Array(arr)
            }
            ConfigValue::StrArray(v) => {
                let mut arr = toml_edit::Array::new();
                for s in v {
                    arr.push(s.as_str());
                }
                toml_edit::Value::Array(arr)
            }
        }
    }
}

/// 逐项写回配置文件，保留原有排版与行内注释。
///
/// 行为对齐 GUI 设置对话框的保存：只更新已存在的 `[section].key`，
/// 不存在的项跳过；返回实际写入成功的 `"section.key"` 列表。
pub fn update_config_file(
    path: &Path,
    updates: &[(&str, &str, ConfigValue)],
) -> Result<Vec<String>, ConfigError> {
    let text = fs::read_to_string(path)?;
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| ConfigError::Edit(e.to_string()))?;
    let mut done = Vec::new();
    for (section, key, value) in updates {
        let Some(item) = doc.get_mut(*section) else {
            continue;
        };
        let Some(table) = item.as_table_like_mut() else {
            continue;
        };
        let Some(existing) = table.get_mut(*key) else {
            continue;
        };
        // 保留旧值的 decor（= 行内注释与等号两侧空白）
        let decor = existing.as_value().map(|v| v.decor().clone());
        let mut new_val = value.to_toml_value();
        if let Some(d) = decor {
            *new_val.decor_mut() = d;
        }
        *existing = toml_edit::Item::Value(new_val);
        done.push(format!("{section}.{key}"));
    }
    fs::write(path, doc.to_string())?;
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        // 用工作区内的 target/test-tmp（沙箱下系统 TEMP 可能不可写）
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
        let dir = root.join(format!("cfg_{}_{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("config.toml")
    }

    #[test]
    fn template_matches_defaults() {
        let p = tmp("template");
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg, Config::default());
        assert!(p.exists());
        // 模板必须能被解析，且解析结果 == 默认值（保证生成即一致）
        let cfg2: Config = toml::from_str(&fs::read_to_string(&p).unwrap()).unwrap();
        assert_eq!(cfg2, Config::default());
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn partial_config_deep_merges_with_defaults() {
        let p = tmp("partial");
        fs::write(
            &p,
            r#"
[compression]
quality = 77
target_size_mb = 2.5

[video_merge]
quality = 30
unknown_key = "ignored"
"#,
        )
        .unwrap();
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.compression.quality, 77);
        assert_eq!(cfg.compression.target_size_mb, 2.5);
        assert_eq!(cfg.compression.progressive, true); // 缺项补默认
        assert_eq!(cfg.video_merge.quality, 30);
        assert_eq!(cfg.video_merge.encoder, "av1_qsv"); // 段内缺项补默认
        assert_eq!(cfg.video_merge.concat_workers, 10);
        assert_eq!(cfg.logging.log_dir, "./logs");
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn update_preserves_inline_comments() {
        let p = tmp("update");
        let _ = load_config(&p).unwrap();
        let done = update_config_file(
            &p,
            &[
                ("compression", "quality", ConfigValue::Int(80)),
                ("compression", "target_size_mb", ConfigValue::Float(3.5)),
                ("compression", "background_color", ConfigValue::IntArray(vec![1, 2, 3])),
                ("video", "encoder_priority", ConfigValue::StrArray(vec!["cpu".into()])),
                ("compression", "not_exist", ConfigValue::Bool(true)),
            ],
        )
        .unwrap();
        assert_eq!(
            done,
            vec![
                "compression.quality",
                "compression.target_size_mb",
                "compression.background_color",
                "video.encoder_priority"
            ]
        );
        let text = fs::read_to_string(&p).unwrap();
        assert!(text.contains("quality = 80"), "{text}");
        // 行内注释保留
        assert!(text.contains("quality = 80                 # JPEG 质量 0-100"), "{text}");
        assert!(text.contains("# 超过此体积则循环缩小"), "{text}");
        let cfg = load_config(&p).unwrap();
        assert_eq!(cfg.compression.quality, 80);
        assert_eq!(cfg.compression.target_size_mb, 3.5);
        assert_eq!(cfg.compression.background_color, [1, 2, 3]);
        assert_eq!(cfg.video.encoder_priority, vec!["cpu".to_string()]);
        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn default_config_path_is_user_level_not_exe_dir() {
        let cp = default_config_path();
        assert_eq!(cp.file_name().unwrap(), "config.toml");
        assert_eq!(cp.parent().unwrap(), app_config_dir());
        // 必须与 exe 所在目录解耦（除非显式用环境变量把配置目录指到 exe 目录）
        let exe_dir = std::env::current_exe().unwrap().parent().unwrap().to_path_buf();
        if std::env::var_os(CONFIG_DIR_ENV).is_none() {
            assert_ne!(cp.parent().unwrap(), exe_dir);
            if let Some(home) = home_dir_from_env() {
                assert_eq!(
                    cp.parent().unwrap(),
                    home.join(".config").join(APP_DIR_NAME)
                );
            }
        }
        assert_eq!(default_log_dir(), app_config_dir().join("logs"));
    }

    #[test]
    fn migrate_legacy_copies_once_without_overwrite() {
        let cfg_file = tmp("migrate");
        let base = cfg_file.parent().unwrap();
        let legacy = base.join("exe_dir");
        let target = base.join("dotconfig").join("flash-image-compressor");
        fs::create_dir_all(legacy.join("logs")).unwrap();
        fs::create_dir_all(target.join("logs")).unwrap();
        fs::write(legacy.join("config.toml"), b"[compression]\nquality = 71\n").unwrap();
        fs::write(legacy.join("gui_state.json"), br#"{"theme":"light"}"#).unwrap();
        fs::write(legacy.join("logs").join("imgcompressor_2026-01-01.log"), b"old-log").unwrap();
        fs::write(target.join("logs").join("imgcompressor_2026-01-02.log"), b"new-log").unwrap();

        migrate_legacy_into(&legacy, &target);
        let migrated = load_config(&target.join("config.toml")).unwrap();
        assert_eq!(migrated.compression.quality, 71);
        assert_eq!(
            fs::read_to_string(target.join("gui_state.json")).unwrap(),
            r#"{"theme":"light"}"#
        );
        assert_eq!(
            fs::read_to_string(target.join("logs/imgcompressor_2026-01-01.log")).unwrap(),
            "old-log"
        );
        assert_eq!(
            fs::read_to_string(target.join("logs/imgcompressor_2026-01-02.log")).unwrap(),
            "new-log"
        );

        // 目标已存在时不再覆盖
        fs::write(legacy.join("config.toml"), b"[compression]\nquality = 12\n").unwrap();
        migrate_legacy_into(&legacy, &target);
        let again = load_config(&target.join("config.toml")).unwrap();
        assert_eq!(again.compression.quality, 71);
        // 旧文件保留不删
        assert!(legacy.join("config.toml").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
