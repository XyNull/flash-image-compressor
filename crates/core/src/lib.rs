//! flashcomp-core — flash-image-compressor 的核心引擎（纯库，不依赖 GUI）。
//!
//! 模块对应 Python 版：
//! - [`detector`]  ← detector.py（魔数识别）
//! - [`animated`]  ← video_converter.py 的动图判定 + WebP ANMF 解析
//! - [`compressor`]← compressor.py（单图压缩流水线）
//! - [`config`]    ← config.py（默认模板 / 深合并 / 保注释写回）
//! - [`logger`]    ← logger.py（按日期落盘日志）
//! - [`saving`]    ← compressor.py 的 fmt_saving_pct / is_larger（体积口径单点）
//! - [`overwrite`] ← gui/overwrite.py（覆盖移动 + 残留检测）
//! - [`hwaccel`]   ← hwaccel.py（NVIDIA / QSV / CPU 探测）
//! - [`video_converter`] ← video_converter.py（动图 → MP4 H.265）
//! - [`video_merge`]     ← video_merge.py（同目录视频合并 + AV1 转码流水线）
//! - [`ffmpeg`]    ← 子进程辅助（隐藏控制台 / 超时 / which）
//! - [`win_perf`]  ← win_perf.py（功耗节流 / EcoQoS）
//! - [`hwinfo_power`] ← hwinfo_power.py（HWiNFO 共享内存 CPU 功耗）

pub mod animated;
pub mod compressor;
pub mod config;
pub mod detector;
pub mod ffmpeg;
pub mod hwaccel;
pub mod hwinfo_power;
pub mod io_util;
pub mod logger;
pub mod overwrite;
pub mod saving;
pub mod video_converter;
pub mod video_merge;
pub mod win_perf;

pub use compressor::{compress_batch, CompressJob, CompressionResult, ImageCompressor};
pub use config::{
    app_config_dir, default_config_path, default_log_dir, load_config, update_config_file, Config,
    ConfigError, ConfigValue, CONFIG_TEMPLATE,
};
pub use detector::{detect_format, detect_format_from_bytes, Format};
pub use hwaccel::{HardwareAccelerator, HwType};
pub use io_util::{is_network_path, open_with_shell};
pub use logger::Logger;
pub use overwrite::{
    detect_leftover, detect_leftover_in_dirs, execute_overwrite, find_compressed_dirs,
    find_original, OverwriteReport,
};
pub use saving::{fmt_saving_pct, is_larger};
pub use video_converter::VideoConverter;
pub use video_merge::{
    audio_bitrate_for, even_size, fmt_duration, parse_fps, qsv_qp_for_quality, setpts_filter,
    MergeGroup, MergePlan, MergeReport, TaskState, VideoMerger, VideoProbe, VIDEO_EXTS,
};
