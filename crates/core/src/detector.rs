//! 魔数格式识别（与 Python 版 `detector.py` 逐分支对齐）。
//!
//! 只读文件头字节判断真实格式，完全忽略扩展名。

use std::io::Read;
use std::path::Path;

/// 支持的图片格式（与 Python `SUPPORTED_FORMATS` 集合一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    Jpeg,
    Png,
    WebP,
    Avif,
    Heic,
    Gif,
    Bmp,
    Tiff,
}

impl Format {
    /// 小写格式名（与 Python detector 返回值一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Format::Jpeg => "jpeg",
            Format::Png => "png",
            Format::WebP => "webp",
            Format::Avif => "avif",
            Format::Heic => "heic",
            Format::Gif => "gif",
            Format::Bmp => "bmp",
            Format::Tiff => "tiff",
        }
    }

    pub fn parse(s: &str) -> Option<Format> {
        match s {
            "jpeg" => Some(Format::Jpeg),
            "png" => Some(Format::Png),
            "webp" => Some(Format::WebP),
            "avif" => Some(Format::Avif),
            "heic" => Some(Format::Heic),
            "gif" => Some(Format::Gif),
            "bmp" => Some(Format::Bmp),
            "tiff" => Some(Format::Tiff),
            _ => None,
        }
    }

    /// 全部支持格式（对应 Python `SUPPORTED_FORMATS`）。
    pub const ALL: [Format; 8] = [
        Format::Jpeg,
        Format::Png,
        Format::WebP,
        Format::Avif,
        Format::Heic,
        Format::Gif,
        Format::Bmp,
        Format::Tiff,
    ];

    /// 是否在 `SUPPORTED_FORMATS` 内（8 种全部在列）。
    pub fn is_supported(self) -> bool {
        true
    }

    /// 映射到 `image` crate 的解码格式；HEIC/AVIF 当前无解码器。
    pub fn image_format(self) -> Option<image::ImageFormat> {
        match self {
            Format::Jpeg => Some(image::ImageFormat::Jpeg),
            Format::Png => Some(image::ImageFormat::Png),
            Format::WebP => Some(image::ImageFormat::WebP),
            Format::Gif => Some(image::ImageFormat::Gif),
            Format::Bmp => Some(image::ImageFormat::Bmp),
            Format::Tiff => Some(image::ImageFormat::Tiff),
            Format::Heic | Format::Avif => None,
        }
    }
}

/// 当前构建是否具备 HEIC/AVIF 解码能力（对应 Python `HEIF_AVAILABLE`）。
///
/// 首版未链接 libheif，与 Python 版"未安装 pillow-heif"时行为一致：
/// 识别为 heic/avif 但解码阶段报错。
pub const HEIF_AVAILABLE: bool = false;

const HEIC_BRANDS: [&[u8]; 10] = [
    b"heic", b"heix", b"hevc", b"hevx", b"heim", b"heis", b"hevm", b"hevs", b"mif1", b"msf1",
];
const AVIF_BRANDS: [&[u8]; 3] = [b"avif", b"avis", b"mif1"];

/// 从内存缓冲区前若干字节识别格式（至少 32 字节，更多亦可）。
pub fn detect_format_from_bytes(data: &[u8]) -> Option<Format> {
    if data.len() < 4 {
        return None;
    }
    // JPEG: FF D8 FF
    if data.len() >= 3 && data[..3] == [0xFF, 0xD8, 0xFF] {
        return Some(Format::Jpeg);
    }
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if data.len() >= 8 && data[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        return Some(Format::Png);
    }
    // GIF87a / GIF89a
    if data.len() >= 6 && (&data[..6] == b"GIF87a" || &data[..6] == b"GIF89a") {
        return Some(Format::Gif);
    }
    // BMP: BM
    if data[..2] == *b"BM" {
        return Some(Format::Bmp);
    }
    // TIFF: II 2A 00 / MM 00 2A
    if data[..4] == [b'I', b'I', 0x2A, 0x00] || data[..4] == [b'M', b'M', 0x00, 0x2A] {
        return Some(Format::Tiff);
    }
    // WebP: RIFF .... WEBP
    if data[..4] == *b"RIFF" && data.len() >= 12 && &data[8..12] == b"WEBP" {
        return Some(Format::WebP);
    }
    // HEIC / AVIF: ISOBMFF ftyp box at offset 4
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        let brand = &data[8..12];
        if HEIC_BRANDS.iter().any(|b| *b == brand) {
            return Some(Format::Heic);
        }
        if AVIF_BRANDS.iter().any(|b| *b == brand) {
            return Some(Format::Avif);
        }
    }
    None
}

/// 读取文件头 32 字节识别格式；读取失败返回 None（与 Python 行为一致）。
///
/// 走 `FILE_FLAG_RANDOM_ACCESS` + 全共享句柄：避免 SMB 客户端为 32 字节预读整段，
/// 也避免与其它进程的读取/重命名产生共享冲突。
pub fn detect_format(file_path: &Path) -> Option<Format> {
    let mut f = crate::io_util::open_read(file_path, crate::io_util::ReadMode::Header).ok()?;
    let mut header = [0u8; 32];
    let n = f.read(&mut header).ok()?;
    detect_format_from_bytes(&header[..n])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_detection() {
        assert_eq!(detect_format_from_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(Format::Jpeg));
        assert_eq!(
            detect_format_from_bytes(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]),
            Some(Format::Png)
        );
        assert_eq!(detect_format_from_bytes(b"GIF89a......"), Some(Format::Gif));
        assert_eq!(detect_format_from_bytes(b"GIF87a......"), Some(Format::Gif));
        assert_eq!(detect_format_from_bytes(b"BM......"), Some(Format::Bmp));
        assert_eq!(detect_format_from_bytes(b"II\x2a\x00...."), Some(Format::Tiff));
        assert_eq!(detect_format_from_bytes(b"MM\x00\x2a...."), Some(Format::Tiff));
        assert_eq!(detect_format_from_bytes(b"RIFF\x10\x00\x00\x00WEBPVP8 "), Some(Format::WebP));
        let mut ftyp = vec![0u8, 0, 0, 24];
        ftyp.extend_from_slice(b"ftypheic....");
        assert_eq!(detect_format_from_bytes(&ftyp), Some(Format::Heic));
        let mut ftyp_avif = vec![0u8, 0, 0, 24];
        ftyp_avif.extend_from_slice(b"ftypavif....");
        assert_eq!(detect_format_from_bytes(&ftyp_avif), Some(Format::Avif));
        assert_eq!(detect_format_from_bytes(b"hello world, not an image"), None);
        assert_eq!(detect_format_from_bytes(b"abc"), None);
        assert_eq!(detect_format_from_bytes(&[0; 32]), None);
    }

    #[test]
    fn parse_roundtrip() {
        for f in Format::ALL {
            assert_eq!(Format::parse(f.as_str()), Some(f));
        }
    }
}
