//! 图片压缩引擎 — 与 Python 版 `compressor.py` 的压缩策略逐条对齐。
//!
//! 单图流水线:
//!   1. 魔数识别格式（detector）
//!   2. 动图检测（GIF / 动画 WebP / APNG）→ 动图占位跳过（视频转换在 P2 接入）
//!   3. 解码 → 转 RGB（透明像素与 `background_color` 合成）
//!   4. 编码为 JPEG（quality / progressive / optimize 可配）
//!   5. 输出 > `target_size_mb` → 按超限比例预算新尺寸 → 缩放 → 重新编码，循环
//!   6. 压缩后 ≥ 原图 → 跳过（`skip_reason = "larger"`）；`force_convert` 换格式例外
//!   7. 写入 `compressed/` 子目录（原文件只读）
//!
//! 输出路径策略:
//!   - 单文件: `parent/compressed/stem.jpg`
//!   - 文件夹: `root/compressed/<相对路径>/stem.jpg`

use crate::config::Config;
use crate::video_converter::VideoConverter;
use crate::detector::{detect_format, detect_format_from_bytes, Format, HEIF_AVAILABLE};
use std::fs;
use std::io::{BufReader, Cursor};
use std::path::{Path, PathBuf};

/// 单张图片的压缩结果（与 Python `CompressionResult` 字段一一对应）。
#[derive(Debug, Clone)]
pub struct CompressionResult {
    pub input_path: PathBuf,
    pub output_path: Option<PathBuf>,
    pub success: bool,
    pub original_size: u64,
    pub output_size: u64,
    pub scale_count: u32,
    pub error: Option<String>,
    /// 原始格式（detector 口径的小写名）
    pub fmt: Option<Format>,
    /// 已跳过不保存
    pub skipped: bool,
    /// "animated" | "larger"
    pub skip_reason: Option<String>,
    /// 是否为视频转换结果（P2 接入）
    pub is_video: bool,
    /// FFmpeg 编码器（P2 接入）
    pub encoder: Option<String>,
    /// 换格式后体积变大，仍按 force_convert 保留
    pub forced_format: bool,
}

impl Default for CompressionResult {
    fn default() -> Self {
        Self {
            input_path: PathBuf::new(),
            output_path: None,
            success: false,
            original_size: 0,
            output_size: 0,
            scale_count: 0,
            error: None,
            fmt: None,
            skipped: false,
            skip_reason: None,
            is_video: false,
            encoder: None,
            forced_format: false,
        }
    }
}

/// 内部：成功路径的产出（外层补齐输入/原始体积/格式等公共字段）。
struct Attempt {
    skipped: bool,
    skip_reason: Option<&'static str>,
    final_size: u64,
    scale_count: u32,
    forced_format: bool,
    bytes: Option<Vec<u8>>,
}

/// 批量压缩任务（供 GUI / CLI 并行调用；字段对应 Python `compress()` 的入参）。
#[derive(Debug, Clone)]
pub struct CompressJob {
    pub path: PathBuf,
    pub root: Option<PathBuf>,
    pub known_fmt: Option<Format>,
    pub known_size: Option<u64>,
}

pub struct ImageCompressor {
    cfg: Config,
    converter: VideoConverter,
    /// 本批次已确认创建成功的输出目录缓存（避免每张图在 SMB 上重复 create_dir_all）。
    created_dirs: std::sync::Mutex<std::collections::HashSet<PathBuf>>,
}

impl ImageCompressor {
    pub fn new(cfg: Config) -> Self {
        Self {
            converter: VideoConverter::new(cfg.clone()),
            cfg,
            created_dirs: std::sync::Mutex::new(std::collections::HashSet::new()),
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// 压缩单张图片（策略与 Python `ImageCompressor.compress` 对齐）。
    pub fn compress(
        &self,
        input_path: &Path,
        root_dir: Option<&Path>,
        known_fmt: Option<Format>,
        known_size: Option<u64>,
    ) -> CompressionResult {
        // 1. 格式识别（可用扫描阶段缓存）
        let fmt = known_fmt.or_else(|| detect_format(input_path));
        let Some(fmt) = fmt.filter(|f| f.is_supported()) else {
            return CompressionResult {
                input_path: input_path.to_path_buf(),
                error: Some("Unsupported format or not an image".into()),
                ..Default::default()
            };
        };

        // HEIC / AVIF 解码能力检查（对应 Python 的 pillow-heif 检查）
        if matches!(fmt, Format::Heic | Format::Avif) && !HEIF_AVAILABLE {
            return CompressionResult {
                input_path: input_path.to_path_buf(),
                fmt: Some(fmt),
                error: Some(format!(
                    "{} requires HEIF decoder (libheif, not enabled in this build)",
                    fmt.as_str().to_uppercase()
                )),
                ..Default::default()
            };
        }

        let output_path = self.output_path(input_path, root_dir);

        // 2. 原始体积（可用扫描阶段缓存，避免 SMB 额外 stat）
        let original_size = match known_size {
            Some(n) if n > 0 => n,
            _ => fs::metadata(input_path).map(|m| m.len()).unwrap_or(0),
        };

        // 小文件一次性读入内存（SMB 友好：动图判定 + 解码共用这一次顺序读取）
        let threshold = (self.cfg.io.small_file_threshold_mb * 1024.0 * 1024.0) as u64;
        let file_data: Option<Vec<u8>> = if original_size > 0 && original_size <= threshold {
            crate::io_util::read_all(input_path, original_size).ok()
        } else {
            None
        };

        // 动图（GIF 多帧 / APNG / 动画 WebP）→ 转 MP4 H.265（FFmpeg 不可用回退跳过）
        // 已在内存里的直接查字节，避免动图检查再开一遍 SMB 文件重复下载前段数据。
        let animated = match file_data.as_deref() {
            Some(b) => crate::animated::is_animated_bytes(fmt, b),
            None => crate::animated::is_animated(fmt, input_path),
        };
        if animated {
            return self
                .converter
                .convert(input_path, root_dir, Some(fmt.as_str()), original_size);
        }

        let attempt = self.run(input_path, fmt, original_size, file_data.as_deref());

        match attempt {
            Ok(a) => {
                if a.skipped {
                    return CompressionResult {
                        input_path: input_path.to_path_buf(),
                        output_path: None,
                        success: true,
                        original_size,
                        output_size: a.final_size,
                        scale_count: a.scale_count,
                        fmt: Some(fmt),
                        skipped: true,
                        skip_reason: a.skip_reason.map(|s| s.to_string()),
                        ..Default::default()
                    };
                }
                // 写输出（目录创建带缓存；写失败时自动重建目录重试一次）
                if let Some(bytes) = a.bytes {
                    if let Err(e) = crate::io_util::write_file_cached_dir(
                        &self.created_dirs,
                        &output_path,
                        &bytes,
                    ) {
                        return CompressionResult {
                            input_path: input_path.to_path_buf(),
                            output_path: Some(output_path),
                            success: false,
                            original_size,
                            fmt: Some(fmt),
                            error: Some(e.to_string()),
                            ..Default::default()
                        };
                    }
                }
                CompressionResult {
                    input_path: input_path.to_path_buf(),
                    output_path: Some(output_path),
                    success: true,
                    original_size,
                    output_size: a.final_size,
                    scale_count: a.scale_count,
                    fmt: Some(fmt),
                    forced_format: a.forced_format,
                    ..Default::default()
                }
            }
            Err(err) => CompressionResult {
                input_path: input_path.to_path_buf(),
                output_path: Some(output_path),
                success: false,
                original_size,
                fmt: Some(fmt),
                error: Some(err),
                ..Default::default()
            },
        }
    }

    fn run(
        &self,
        input_path: &Path,
        fmt: Format,
        original_size: u64,
        file_data: Option<&[u8]>,
    ) -> Result<Attempt, String> {
        // 若来自内存缓冲且没有 known_fmt，这里仍以已知 fmt 为准（detector 已确认）。

        // 解码（原文件只读）
        let img = self.decode(fmt, file_data, input_path)?;

        // 转 RGB（透明区域按背景色合成）
        let c = &self.cfg.compression;
        let mut img = to_rgb(img, c.background_color);

        // 输出格式: 首版仅验证 jpeg（与 Python 的"仅 JPEG 完整测试"口径一致）
        if c.output_format.eq_ignore_ascii_case("jpeg") || c.output_format.eq_ignore_ascii_case("jpg")
        {
        } else {
            return Err(format!(
                "output_format '{}' is not supported in this build (only jpeg)",
                c.output_format
            ));
        }

        let target_bytes = (c.target_size_mb * 1024.0 * 1024.0) as u64;
        let mut scale_count: u32 = 0;
        let mut final_bytes: Vec<u8>;

        loop {
            final_bytes = encode_jpeg(&img, c.quality.min(100), c.progressive, c.optimize)?;
            let final_size = final_bytes.len() as u64;
            if final_size <= target_bytes {
                break;
            }
            scale_count += 1;
            if scale_count > c.max_scale_iterations {
                break; // 安全阀: 达到最大缩小轮数
            }
            // 按超限比例预算目标尺寸（与 Python 同一公式；JPEG 体积近似与像素数线性）
            let ratio = final_size as f64 / target_bytes.max(1) as f64;
            let scale = ((ratio.sqrt()) * 0.97).max(1.05);
            let new_w = ((img.width() as f64 / scale) as u32).max(1);
            let new_h = ((img.height() as f64 / scale) as u32).max(1);
            img = resize_lanczos(&img, new_w, new_h);
        }

        let final_size = final_bytes.len() as u64;

        // 6. 跳过判定：压后 ≥ 原图则跳过；force_convert 且"换格式"时保留
        let forced = c.force_convert && fmt.as_str() != c.output_format;
        if final_size >= original_size && !forced && original_size > 0 {
            return Ok(Attempt {
                skipped: true,
                skip_reason: Some("larger"),
                final_size,
                scale_count,
                forced_format: false,
                bytes: None,
            });
        }

        let forced_format = final_size >= original_size;
        Ok(Attempt {
            skipped: false,
            skip_reason: None,
            final_size,
            scale_count,
            forced_format,
            bytes: Some(final_bytes),
        })
    }

    fn decode(
        &self,
        fmt: Format,
        file_data: Option<&[u8]>,
        input_path: &Path,
    ) -> Result<image::DynamicImage, String> {
        let ifmt = fmt
            .image_format()
            .ok_or_else(|| format!("{} not decodable in this build", fmt.as_str()))?;
        match file_data {
            Some(bytes) => image::ImageReader::with_format(Cursor::new(bytes), ifmt)
                .decode()
                .map_err(|e| e.to_string()),
            None => {
                // 大文件走 256KB 大缓冲顺序读：默认 8KB BufReader 在 SMB 上会产生大量小读请求
                let f = crate::io_util::open_read(input_path, crate::io_util::ReadMode::Sequential)
                    .map_err(|e| e.to_string())?;
                image::ImageReader::with_format(
                    BufReader::with_capacity(256 * 1024, f),
                    ifmt,
                )
                .decode()
                .map_err(|e| e.to_string())
            }
        }
    }

    fn out_ext(&self) -> String {
        let of = self.cfg.compression.output_format.to_lowercase();
        if of == "jpeg" { "jpg".into() } else { of }
    }

    /// 计算输出路径：单文件 `parent/<subdir>/stem.<ext>`；
    /// 文件夹拖入 `root/<subdir>/<rel-dir>/stem.<ext>`（与 Python 一致）。
    pub fn output_path(&self, input_path: &Path, root_dir: Option<&Path>) -> PathBuf {
        let subdir = &self.cfg.output.subdir_name;
        let ext = self.out_ext();
        if let Some(root) = root_dir {
            if let Ok(rel) = input_path.strip_prefix(root) {
                let stem = rel
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let mut out = root.join(subdir);
                if let Some(parent) = rel.parent() {
                    if !parent.as_os_str().is_empty() {
                        out = out.join(parent);
                    }
                }
                return out.join(format!("{stem}.{ext}"));
            }
        }
        let stem = input_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        input_path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_default()
            .join(subdir)
            .join(format!("{stem}.{ext}"))
    }
}

/// 批量压缩：rayon 并行；结果顺序与 jobs 一致（对应 Python 线程池批量压缩）。
pub fn compress_batch(compressor: &ImageCompressor, jobs: &[CompressJob]) -> Vec<CompressionResult> {
    use rayon::prelude::*;
    jobs.par_iter()
        .map(|j| {
            compressor.compress(
                &j.path,
                j.root.as_deref(),
                j.known_fmt,
                j.known_size,
            )
        })
        .collect()
}

/// 转 RGB：带 alpha 的图按背景色做 alpha 合成（对应 Python `_to_rgb`）。
fn to_rgb(img: image::DynamicImage, bg: [u8; 3]) -> image::RgbImage {
    if !img.color().has_alpha() {
        return img.to_rgb8();
    }
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = image::RgbImage::new(w, h);
    for (dst, src) in out.pixels_mut().zip(rgba.pixels()) {
        let a = src[3] as u32;
        if a == 255 {
            dst[0] = src[0];
            dst[1] = src[1];
            dst[2] = src[2];
        } else if a == 0 {
            dst[0] = bg[0];
            dst[1] = bg[1];
            dst[2] = bg[2];
        } else {
            let inv = 255 - a;
            dst[0] = ((src[0] as u32 * a + bg[0] as u32 * inv + 127) / 255) as u8;
            dst[1] = ((src[1] as u32 * a + bg[1] as u32 * inv + 127) / 255) as u8;
            dst[2] = ((src[2] as u32 * a + bg[2] as u32 * inv + 127) / 255) as u8;
        }
    }
    out
}

fn encode_jpeg(
    img: &image::RgbImage,
    quality: u8,
    progressive: bool,
    optimize: bool,
) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut enc = jpeg_encoder::Encoder::new(&mut buf, quality);
    enc.set_progressive(progressive);
    enc.set_optimized_huffman_tables(optimize);
    enc.encode(
        img.as_raw(),
        img.width() as u16,
        img.height() as u16,
        jpeg_encoder::ColorType::Rgb,
    )
    .map_err(|e| e.to_string())?;
    Ok(buf)
}

fn resize_lanczos(img: &image::RgbImage, w: u32, h: u32) -> image::RgbImage {
    image::imageops::resize(img, w, h, image::imageops::FilterType::Lanczos3)
}

// 保留给 P2 动图路径使用
#[allow(dead_code)]
fn _detect_from_bytes_reexport(data: &[u8]) -> Option<Format> {
    detect_format_from_bytes(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_path_single_and_folder() {
        let cfg = Config::default();
        let c = ImageCompressor::new(cfg);
        let out = c.output_path(Path::new("D:/pics/a.PNG"), None);
        assert_eq!(out, PathBuf::from("D:/pics/compressed/a.jpg"));
        let out2 = c.output_path(Path::new("D:/pics/sub/a.webp"), Some(Path::new("D:/pics")));
        assert_eq!(out2, PathBuf::from("D:/pics/compressed/sub/a.jpg"));
    }
}
