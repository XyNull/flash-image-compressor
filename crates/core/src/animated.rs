//! 动图检测（GIF / 动画 WebP / APNG）。
//!
//! 仅判定"是否多帧"，供压缩引擎决定走静态压缩还是动图→MP4 路径。
//! WebP 同时解析 ANMF 帧时长，供后续 FFmpeg 管道路径算平均帧率
//! （与 Python `video_converter._parse_webp_frame_rate` 同一算法）。
//!
//! 所有判定均提供 `_bytes` 内存版本：压缩阶段小文件一次读入内存后，
//! 魔数、动图判定、解码共用同一份字节，零额外 SMB 文件打开往返。

use crate::detector::Format;
use std::io::{BufRead, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

/// 动画 WebP 的帧信息（对应 Python 的 `_parse_webp_frame_rate` 输入）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WebpAnimInfo {
    pub frame_count: usize,
    pub total_ms: u64,
    /// 平均帧率（frame_count*1000/total_ms，保留 3 位小数）；无法解析时 24.0。
    pub fps: f64,
}

fn gif_is_animated_reader<R: BufRead + Seek>(r: R) -> bool {
    let Ok(decoder) = image::codecs::gif::GifDecoder::new(r) else {
        return false;
    };
    use image::AnimationDecoder;
    let mut frames = decoder.into_frames();
    match frames.next() {
        Some(Ok(_)) => matches!(frames.next(), Some(Ok(_))),
        _ => false,
    }
}

/// GIF 是否多帧：用 gif 解码器按帧迭代，数到第 2 帧即停。
pub fn gif_is_animated(path: &Path) -> bool {
    let Ok(file) = crate::io_util::open_read(path, crate::io_util::ReadMode::Sequential) else {
        return false;
    };
    gif_is_animated_reader(BufReader::with_capacity(64 * 1024, file))
}

/// 从内存字节判定 GIF 是否多帧。
pub fn gif_is_animated_bytes(data: &[u8]) -> bool {
    gif_is_animated_reader(Cursor::new(data))
}

fn png_is_apng_reader<R: Read + Seek>(mut r: R) -> Option<bool> {
    let mut sig = [0u8; 8];
    r.read_exact(&mut sig).ok()?;
    if sig != [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return None;
    }
    loop {
        let mut hdr = [0u8; 8];
        r.read_exact(&mut hdr).ok()?;
        let len = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as u64;
        let ctype = &hdr[4..8];
        if ctype == b"acTL" {
            if len < 4 {
                return None;
            }
            let mut num = [0u8; 4];
            r.read_exact(&mut num).ok()?;
            return Some(u32::from_be_bytes(num) > 1);
        }
        if ctype == b"IDAT" || ctype == b"IEND" {
            return Some(false);
        }
        // 直接 seek 跳过 payload + CRC，不在 SMB 上读取丢弃的块内容（如 iCCP/tEXt）
        r.seek(SeekFrom::Current((len + 4) as i64)).ok()?;
    }
}

/// PNG 是否 APNG：扫描 PNG 块，找到 `acTL` 且 num_frames > 1。
pub fn png_is_apng(path: &Path) -> bool {
    crate::io_util::open_read(path, crate::io_util::ReadMode::Header)
        .ok()
        .and_then(png_is_apng_reader)
        .unwrap_or(false)
}

/// 从内存字节判定 PNG 是否 APNG。
pub fn png_is_apng_bytes(data: &[u8]) -> bool {
    png_is_apng_reader(Cursor::new(data)).unwrap_or(false)
}

fn parse_webp_animation_reader<R: Read + Seek>(f: &mut R) -> Option<WebpAnimInfo> {
    let mut header = [0u8; 12];
    f.read_exact(&mut header).ok()?;
    if &header[0..4] != b"RIFF" || &header[8..12] != b"WEBP" {
        return None;
    }
    let mut total_ms: u64 = 0;
    let mut count: usize = 0;
    // 防止畸形文件死循环：最多扫描 100000 个块。
    for _ in 0..100_000 {
        let mut hdr = [0u8; 8];
        if f.read_exact(&mut hdr).is_err() {
            break;
        }
        let cid = &hdr[0..4];
        let csz = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as u64;
        if cid == b"ANMF" {
            // ANMF header: x(3) y(3) w(3) h(3) duration(3) flags(1)
            let mut data = [0u8; 16];
            if f.read_exact(&mut data).is_err() {
                break;
            }
            let dur = u32::from_le_bytes([data[12], data[13], data[14], 0]);
            total_ms += dur as u64;
            count += 1;
            if csz < 16 {
                break;
            }
            let rest = csz - 16;
            let skip = rest + (csz % 2);
            if f.seek(SeekFrom::Current(skip as i64)).is_err() {
                break;
            }
        } else {
            let skip = csz + (csz % 2);
            if f.seek(SeekFrom::Current(skip as i64)).is_err() {
                break;
            }
        }
    }
    if count == 0 {
        return None;
    }
    let fps = if total_ms > 0 {
        (count as f64 * 1000.0 / total_ms as f64 * 1000.0).round() / 1000.0
    } else {
        24.0
    };
    Some(WebpAnimInfo {
        frame_count: count,
        total_ms,
        fps,
    })
}

/// 解析动画 WebP 的 ANMF 块帧数与总时长。
///
/// 与 Python `_parse_webp_frame_rate` 一样基于 RIFF 块遍历：
/// 逻辑与容错策略一致（解析失败返回 None，调用方按非动画处理或回退 24 fps）。
pub fn parse_webp_animation(path: &Path) -> Option<WebpAnimInfo> {
    let mut f = crate::io_util::open_read(path, crate::io_util::ReadMode::Header).ok()?;
    parse_webp_animation_reader(&mut f)
}

/// 从内存字节解析动画 WebP 信息。
pub fn parse_webp_animation_bytes(data: &[u8]) -> Option<WebpAnimInfo> {
    parse_webp_animation_reader(&mut Cursor::new(data))
}

/// 通用入口：按格式判断是否多帧动图。
pub fn is_animated(fmt: Format, path: &Path) -> bool {
    match fmt {
        Format::Gif => gif_is_animated(path),
        Format::WebP => parse_webp_animation(path)
            .map(|i| i.frame_count > 1)
            .unwrap_or(false),
        Format::Png => png_is_apng(path),
        _ => false,
    }
}

/// 内存版本：与 `is_animated` 判定口径一致，零文件 I/O。
pub fn is_animated_bytes(fmt: Format, data: &[u8]) -> bool {
    match fmt {
        Format::Gif => gif_is_animated_bytes(data),
        Format::WebP => parse_webp_animation_bytes(data)
            .map(|i| i.frame_count > 1)
            .unwrap_or(false),
        Format::Png => png_is_apng_bytes(data),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_apng_bytes_and_seek_skip_work() {
        // PNG sig + tEXt chunk (len 4) + acTL chunk (num_frames=3)
        let mut data = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        data.extend_from_slice(&4u32.to_be_bytes());
        data.extend_from_slice(b"tEXt");
        data.extend_from_slice(b"abcd");
        data.extend_from_slice(&[0, 0, 0, 0]); // CRC
        data.extend_from_slice(&8u32.to_be_bytes());
        data.extend_from_slice(b"acTL");
        data.extend_from_slice(&3u32.to_be_bytes());
        assert_eq!(png_is_apng_bytes(&data), true);
        assert!(!is_animated_bytes(Format::Jpeg, &data));
    }
}
