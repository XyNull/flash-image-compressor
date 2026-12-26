//! 压缩流水线集成测试（对齐 Python `test_core.py` 的核心断言点）。

use flashcomp_core::animated;
use flashcomp_core::compressor::{compress_batch, CompressJob, ImageCompressor};
use flashcomp_core::{Config, Format};
use image::{ImageFormat, RgbImage, RgbaImage};
use std::fs;
use std::path::PathBuf;

fn test_dir(name: &str) -> PathBuf {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-tmp");
    let dir = root.join(format!("it_{}_{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// "类照片"平滑渐变图（PNG 中等可压、JPEG 明显更小）。
fn photo_like(w: u32, h: u32) -> RgbImage {
    let mut buf = Vec::with_capacity((w * h * 3) as usize);
    for y in 0..h {
        for x in 0..w {
            let r = ((x * 255 / w.max(1)) as f32 * 0.8 + (y * 32 / h.max(1)) as f32) as u8;
            let g = ((y * 255 / h.max(1)) as u8).wrapping_add(((x / 8) % 16) as u8);
            let b = (((x + y) % 256) as u8).wrapping_add(40);
            buf.extend_from_slice(&[r, g, b]);
        }
    }
    RgbImage::from_raw(w, h, buf).unwrap()
}

/// 确定性噪声图（几乎不可压缩，用于触发"超过目标体积→缩放"）。
fn noise(w: u32, h: u32, seed: u64) -> RgbImage {
    let mut s = seed;
    let mut buf = Vec::with_capacity((w * h * 3) as usize);
    for _ in 0..(w * h * 3) {
        s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        buf.push((s >> 33) as u8);
    }
    RgbImage::from_raw(w, h, buf).unwrap()
}

#[test]
fn png_rgb_compresses_to_subdir_and_original_untouched() {
    let dir = test_dir("png_rgb");
    let src = dir.join("photo.png");
    let img = photo_like(640, 480);
    img.save_with_format(&src, ImageFormat::Png).unwrap();
    let original_bytes = fs::read(&src).unwrap();

    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&src, None, None, None);

    assert!(r.success, "error: {:?}", r.error);
    assert!(!r.skipped, "skip_reason={:?}", r.skip_reason);
    assert_eq!(r.fmt, Some(Format::Png));
    assert_eq!(r.original_size, original_bytes.len() as u64);
    assert!(r.output_size < r.original_size, "{} vs {}", r.output_size, r.original_size);
    assert_eq!(r.scale_count, 0);
    let out = r.output_path.clone().unwrap();
    assert_eq!(out, dir.join("compressed").join("photo.jpg"));
    assert!(out.exists());
    assert_eq!(fs::metadata(&out).unwrap().len(), r.output_size);
    // 原文件只读：逐字节未变
    assert_eq!(fs::read(&src).unwrap(), original_bytes);
    // 输出确实是 JPEG（FF D8 FF）
    assert_eq!(&fs::read(&out).unwrap()[..3], &[0xFF, 0xD8, 0xFF]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn rgba_transparent_pixels_composited_over_background() {
    let dir = test_dir("rgba_bg");
    let src = dir.join("alpha.png");
    let mut img = RgbaImage::new(32, 32);
    for p in img.pixels_mut() {
        *p = image::Rgba([0, 0, 0, 0]); // 全透明
    }
    img.save_with_format(&src, ImageFormat::Png).unwrap();

    let mut cfg = Config::default();
    cfg.compression.background_color = [255, 0, 0]; // 红底
    cfg.compression.quality = 100;
    let comp = ImageCompressor::new(cfg);
    let r = comp.compress(&src, None, None, None);
    assert!(r.success, "{:?}", r.error);
    let out = r.output_path.unwrap();
    let decoded = image::open(&out).unwrap().to_rgb8();
    let px = decoded.get_pixel(10, 10);
    // JPEG 有损，但纯红底应明显偏红
    assert!(px[0] > 200 && px[1] < 60 && px[2] < 60, "pixel={:?}", px);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn oversize_image_scaled_until_under_target() {
    let dir = test_dir("scale");
    let src = dir.join("noise.png");
    noise(1000, 750, 42).save_with_format(&src, ImageFormat::Png).unwrap();

    let mut cfg = Config::default();
    cfg.compression.target_size_mb = 0.25; // 256 KiB
    cfg.compression.quality = 90;
    let target = (0.25f64 * 1024.0 * 1024.0) as u64;
    let comp = ImageCompressor::new(cfg);
    let r = comp.compress(&src, None, None, None);

    assert!(r.success, "{:?}", r.error);
    assert!(!r.skipped, "skip_reason={:?}", r.skip_reason);
    assert!(r.scale_count >= 1, "应触发缩放: scale_count={}", r.scale_count);
    assert!(r.output_size <= target, "{} > {}", r.output_size, target);
    // 尺寸确实变小了
    let out = r.output_path.unwrap();
    let (w, h) = image::image_dimensions(&out).unwrap();
    assert!(w < 1000 && h < 750, "输出尺寸未缩小: {w}x{h}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn force_convert_keeps_larger_only_when_format_differs() {
    let dir = test_dir("force_convert");
    // 纯色小图：PNG 极小，转 JPEG 必然变大
    let src = dir.join("flat.png");
    let mut img = RgbImage::new(16, 16);
    for p in img.pixels_mut() {
        *p = image::Rgb([255, 255, 255]);
    }
    img.save_with_format(&src, ImageFormat::Png).unwrap();

    // 先测 force_convert = false：PNG → JPEG 变大即跳过，不产出文件
    let mut cfg_off = Config::default();
    cfg_off.compression.force_convert = false;
    let comp_off = ImageCompressor::new(cfg_off);
    let r_off = comp_off.compress(&src, None, None, None);
    assert!(r_off.success);
    assert!(r_off.skipped);
    assert_eq!(r_off.skip_reason.as_deref(), Some("larger"));
    assert!(r_off.output_path.is_none());
    assert!(!dir.join("compressed").join("flat.jpg").exists());

    // force_convert = true（默认）：PNG → JPEG 变大也保留
    let comp_on = ImageCompressor::new(Config::default());
    let r = comp_on.compress(&src, None, None, None);
    assert!(r.success && !r.skipped, "skip={} err={:?}", r.skipped, r.error);
    assert!(r.output_size >= r.original_size, "本用例应触发 变大 分支");
    assert!(r.forced_format);
    assert!(r.output_path.unwrap().exists());

    // JPEG → JPEG 不算换格式：即使 force_convert=true，重压缩变大仍跳过
    // 源：噪声图以极低质量(10)编码 → 很小；再用高质量(100)重压 → 必然变大
    let jpg_src = dir.join("flat_lowq.jpg");
    let noise_img = noise(64, 64, 7);
    let mut buf: Vec<u8> = Vec::new();
    let mut enc = jpeg_encoder::Encoder::new(&mut buf, 10);
    enc.encode(noise_img.as_raw(), 64, 64, jpeg_encoder::ColorType::Rgb).unwrap();
    fs::write(&jpg_src, &buf).unwrap();
    let mut cfg_hi = Config::default();
    cfg_hi.compression.quality = 100;
    cfg_hi.compression.progressive = false;
    cfg_hi.compression.optimize = false;
    let comp_hi = ImageCompressor::new(cfg_hi);
    let r2 = comp_hi.compress(&jpg_src, None, None, None);
    assert!(r2.success);
    assert!(r2.skipped, "JPEG→JPEG 变大应跳过: out={} orig={}", r2.output_size, r2.original_size);
    assert_eq!(r2.skip_reason.as_deref(), Some("larger"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn folder_drop_preserves_relative_structure() {
    let dir = test_dir("folder_root");
    let sub = dir.join("sub").join("deep");
    fs::create_dir_all(&sub).unwrap();
    let src = sub.join("pic.png");
    photo_like(200, 150).save_with_format(&src, ImageFormat::Png).unwrap();

    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&src, Some(&dir), None, None);
    assert!(r.success && !r.skipped, "{:?} {:?}", r.error, r.skip_reason);
    let out = r.output_path.unwrap();
    assert_eq!(out, dir.join("compressed").join("sub").join("deep").join("pic.jpg"));
    assert!(out.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn animated_gif_converts_to_mp4_via_ffmpeg() {
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame};

    let dir = test_dir("gif_anim");
    let src = dir.join("anim.gif");
    let file = fs::File::create(&src).unwrap();
    let mut enc = GifEncoder::new(file);
    for i in 0..6u32 {
        let rgb = photo_like(320, 240);
        let mut f = RgbaImage::new(320, 240);
        for (x, y, p) in rgb.enumerate_pixels() {
            let add = (i * 17) as u8;
            f.put_pixel(x, y, image::Rgba([p[0].wrapping_add(add), p[1], p[2].wrapping_add(add / 2), 255]));
        }
        let frame = Frame::from_parts(f, 0, 0, Delay::from_numer_denom_ms(100, 1));
        enc.encode_frame(frame).unwrap();
    }
    drop(enc);

    // 确认动图判定命中 → 走 video_converter（H.265 MP4）路径
    assert!(animated::is_animated(Format::Gif, &src));

    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&src, None, None, None);
    if let Some(e) = r.error.as_deref() {
        assert!(
            e.starts_with("FFmpeg") && e.contains("所有编码器均失败") == false,
            "转码不应失败: {e}"
        );
    }
    assert!(r.success, "err={:?}", r.error);
    if r.skipped {
        // 无可用编码器（animated）或转码后反而更大（larger）
        assert!(
            matches!(r.skip_reason.as_deref(), Some("animated") | Some("larger")),
            "skip_reason={:?}",
            r.skip_reason
        );
        assert!(r.output_path.is_none());
        if r.skip_reason.as_deref() == Some("larger") {
            assert!(!dir.join("compressed").join("anim.mp4").exists(), "larger 时应删除产物");
        }
    } else {
        assert!(r.is_video, "动图产物应是视频");
        assert!(r.encoder.is_some());
        let out = dir.join("compressed").join("anim.mp4");
        assert_eq!(r.output_path.as_deref(), Some(out.as_path()));
        assert!(out.exists(), "应输出 compressed/anim.mp4");
        assert!(r.output_size > 0 && r.output_size < r.original_size);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn static_gif_still_compresses_as_image() {
    use image::codecs::gif::GifEncoder;
    use image::{Delay, Frame};

    let dir = test_dir("gif_static");
    let src = dir.join("one.gif");
    let file = fs::File::create(&src).unwrap();
    let mut enc = GifEncoder::new(file);
    let f = RgbaImage::from_fn(64, 64, |x, y| {
        image::Rgba([(x * 4) as u8, (y * 4) as u8, 128, 255])
    });
    enc.encode_frame(Frame::from_parts(f, 0, 0, Delay::from_numer_denom_ms(100, 1)))
        .unwrap();
    drop(enc);

    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&src, None, None, None);
    assert!(r.success);
    // 单帧 GIF 按静态图压缩（可能因变大被跳过，但绝不应是 animated）
    assert_ne!(r.skip_reason.as_deref(), Some("animated"));
    if !r.skipped {
        assert!(r.output_path.unwrap().exists());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn apng_detection_scans_actl_chunk() {
    let dir = test_dir("apng");
    let p = dir.join("fake.apng");
    let mut b: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    // IHDR chunk (13 bytes payload + 4 crc)
    b.extend_from_slice(&13u32.to_be_bytes());
    b.extend_from_slice(b"IHDR");
    b.extend_from_slice(&[0u8; 13]);
    b.extend_from_slice(&[0u8; 4]);
    // acTL chunk: num_frames = 2, num_plays = 0
    b.extend_from_slice(&8u32.to_be_bytes());
    b.extend_from_slice(b"acTL");
    b.extend_from_slice(&2u32.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes());
    b.extend_from_slice(&[0u8; 4]);
    fs::write(&p, &b).unwrap();
    assert!(animated::png_is_apng(&p));

    // num_frames = 1 → 非动画
    let p2 = dir.join("fake_static.apng");
    let mut b2 = b.clone();
    let pos = b2.len() - 12;
    b2[pos..pos + 4].copy_from_slice(&1u32.to_be_bytes());
    fs::write(&p2, &b2).unwrap();
    assert!(!animated::png_is_apng(&p2));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn webp_animation_parser_reads_anmf_durations() {
    let dir = test_dir("webp_anim");
    let p = dir.join("anim.webp");
    let mut chunks: Vec<u8> = Vec::new();
    // VP8X chunk (10 bytes payload)
    chunks.extend_from_slice(b"VP8X");
    chunks.extend_from_slice(&10u32.to_le_bytes());
    chunks.extend_from_slice(&[0u8; 10]);
    for dur_ms in [100u32, 50u32] {
        chunks.extend_from_slice(b"ANMF");
        chunks.extend_from_slice(&16u32.to_le_bytes());
        let mut hdr = [0u8; 16];
        hdr[12..15].copy_from_slice(&dur_ms.to_le_bytes()[..3]);
        chunks.extend_from_slice(&hdr);
    }
    let mut file: Vec<u8> = Vec::new();
    file.extend_from_slice(b"RIFF");
    file.extend_from_slice(&((4 + chunks.len()) as u32).to_le_bytes());
    file.extend_from_slice(b"WEBP");
    file.extend_from_slice(&chunks);
    fs::write(&p, &file).unwrap();

    let info = animated::parse_webp_animation(&p).unwrap();
    assert_eq!(info.frame_count, 2);
    assert_eq!(info.total_ms, 150);
    // round(2*1000/150, 3) = 13.333
    assert!((info.fps - 13.333).abs() < 1e-6, "fps={}", info.fps);
    assert!(animated::is_animated(Format::WebP, &p));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn heic_and_avif_report_missing_decoder_not_crash() {
    let dir = test_dir("heic");
    let p = dir.join("x.heic");
    let mut ftyp = vec![0u8, 0, 0, 24];
    ftyp.extend_from_slice(b"ftypheic\x00\x00\x00\x00mif1");
    fs::write(&p, &ftyp).unwrap();
    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&p, None, None, None);
    assert!(!r.success);
    assert_eq!(r.fmt, Some(Format::Heic));
    assert!(r.error.as_deref().unwrap_or("").contains("HEIF"), "{:?}", r.error);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn batch_parallel_keeps_order_and_completes() {
    let dir = test_dir("batch");
    let mut jobs = Vec::new();
    for i in 0..6 {
        let p = dir.join(format!("img_{i}.png"));
        photo_like(320 + i * 16, 240).save_with_format(&p, ImageFormat::Png).unwrap();
        let size = fs::metadata(&p).unwrap().len();
        jobs.push(CompressJob {
            path: p,
            root: Some(dir.clone()),
            known_fmt: Some(Format::Png),
            known_size: Some(size),
        });
    }
    let comp = ImageCompressor::new(Config::default());
    let results = compress_batch(&comp, &jobs);
    assert_eq!(results.len(), jobs.len());
    for (i, (r, j)) in results.iter().zip(jobs.iter()).enumerate() {
        assert!(r.success, "job {i}: {:?}", r.error);
        assert_eq!(r.input_path, j.path, "结果顺序应与任务顺序一致");
        assert_eq!(r.fmt, Some(Format::Png));
    }
    // 输出结构：compressed/img_i.jpg
    for i in 0..6 {
        assert!(dir.join("compressed").join(format!("img_{i}.jpg")).exists());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unsupported_file_fails_cleanly() {
    let dir = test_dir("unsupported");
    let p = dir.join("note.txt");
    fs::write(&p, b"not an image at all").unwrap();
    let comp = ImageCompressor::new(Config::default());
    let r = comp.compress(&p, None, None, None);
    assert!(!r.success);
    assert!(r.error.as_deref().unwrap_or("").contains("Unsupported"));
    let _ = fs::remove_dir_all(&dir);
}
