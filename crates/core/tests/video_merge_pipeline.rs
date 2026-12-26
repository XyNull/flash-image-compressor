//! 视频合并流水线集成测试（真实 ffmpeg/ffprobe）：同编码复制流拼接 + 混编统一转码。

use flashcomp_core::ffmpeg::{run_capture, which};
use flashcomp_core::{Config, VideoMerger};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

fn test_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/test-tmp")
        .join(format!("vm_it_{}_{}", std::process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_clip(ffmpeg: &Path, out: &Path, size: &str, dur: &str, codec: &str) {
    let args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("testsrc=duration={dur}:size={size}:rate=30"),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-c:v".into(),
        codec.into(),
        out.to_string_lossy().into_owned(),
    ];
    let r = run_capture(ffmpeg, &args, Duration::from_secs(60));
    assert!(r.ok(), "make_clip({codec}) 失败: {}", r.err_text());
}

fn say_collector() -> (impl Fn(&str) + Sync, Mutex<Vec<String>>) {
    (|s: &str| eprintln!("[say] {s}"), Mutex::new(Vec::new()))
}

#[test]
fn same_codec_clips_concat_and_transcode_to_av1() {
    let Some(ffmpeg) = which("ffmpeg") else {
        eprintln!("skip: ffmpeg 不可用");
        return;
    };
    if !which("ffprobe").is_some() {
        eprintln!("skip: ffprobe 不可用");
        return;
    }
    let dir = test_dir("same");
    make_clip(&ffmpeg, &dir.join("a.mp4"), "320x240", "1", "libx264");
    make_clip(&ffmpeg, &dir.join("b.mp4"), "320x240", "1", "libx264");

    let merger = VideoMerger::new(Config::default());
    let (say, _logs) = say_collector();
    let report = merger.merge_directory(&dir, &say, None, None);

    assert_eq!(report.merged, 1, "应合并 1 组; messages={:?}", report.messages);
    assert_eq!(report.mixed_groups, 0);
    let out = dir.join("V1.mp4");
    assert_eq!(report.outputs, vec![out.clone()]);
    assert!(out.exists(), "应产出 V1.mp4");
    assert!(
        report.duration_issues.is_empty(),
        "时长异常: {:?}",
        report.duration_issues
    );
    let p = merger.probe(&out);
    assert!(p.ok, "产物探测失败: {}", p.error);
    assert_eq!((p.width, p.height), (320, 240));
    assert!(p.vcodec.starts_with("av1"), "产物编码应 av1, 实际 {}", p.vcodec);
    assert!(
        (p.duration - 2.0).abs() < 0.35,
        "成片时长应≈2s, 实际 {}",
        p.duration
    );

    // 源视频删掉后再跑：V1.mp4 成为 AV1 独苗 → 识别为"前期合并产物"，不再重复处理
    fs::remove_file(dir.join("a.mp4")).unwrap();
    fs::remove_file(dir.join("b.mp4")).unwrap();
    let report2 = merger.merge_directory(&dir, &say, None, None);
    assert_eq!(report2.already_merged, 1, "messages={:?}", report2.messages);
    assert_eq!(report2.merged, 0);
    assert_eq!(report2.groups, 0, "成品剔除后无可合并组");
    assert!(report2.messages.iter().any(|m| m.contains("无待合并组")));
}

#[test]
fn mixed_codec_group_unified_transcode_merge() {
    let Some(ffmpeg) = which("ffmpeg") else {
        eprintln!("skip: ffmpeg 不可用");
        return;
    };
    if !which("ffprobe").is_some() {
        eprintln!("skip: ffprobe 不可用");
        return;
    }
    let dir = test_dir("mixed");
    make_clip(&ffmpeg, &dir.join("a.mp4"), "320x240", "1", "libx264");
    make_clip(&ffmpeg, &dir.join("b.mp4"), "320x240", "1", "libx265");

    let merger = VideoMerger::new(Config::default());
    let (say, _logs) = say_collector();
    let report = merger.merge_directory(&dir, &say, None, None);

    assert_eq!(report.merged, 1, "混编组应统一转码合并; messages={:?}", report.messages);
    assert_eq!(report.mixed_groups, 1);
    let out = dir.join("V1.mp4");
    assert!(out.exists());
    let p = merger.probe(&out);
    assert!(p.ok && p.vcodec.starts_with("av1"), "vcodec={}", p.vcodec);
    assert!(
        (p.duration - 2.0).abs() < 0.5,
        "混编成片时长应≈2s, 实际 {}",
        p.duration
    );
}

/// 网络共享（SMB/UNC）目录上的合并转码：验证成品本地暂存、校验后再写回共享目录的链路。
/// 运行：`FLASHCOMP_SMB_BENCH_DIR='\\192.168.2.96\download' cargo test -p flashcomp-core --test video_merge_pipeline smb_video_merge_stage_check -- --ignored --nocapture`
#[test]
#[ignore]
fn smb_video_merge_stage_check() {
    let Some(base) = std::env::var_os("FLASHCOMP_SMB_BENCH_DIR").map(PathBuf::from) else {
        return;
    };
    let Some(ffmpeg) = which("ffmpeg") else { return };
    let dir = base.join(format!("__flash_smb_vmerge_check_{}", std::process::id()));
    assert!(!dir.exists());
    fs::create_dir_all(&dir).unwrap();

    // 在本地临时目录生成片段再拷到 NAS（避免测试夹具生成依赖网络输出）
    let local_tmp = std::env::temp_dir().join(format!("smb_vmerge_src_{}", std::process::id()));
    fs::create_dir_all(&local_tmp).unwrap();
    for name in ["a.mp4", "b.mp4"] {
        let l = local_tmp.join(name);
        make_clip(&ffmpeg, &l, "640x480", "1.5", "libx264");
        fs::copy(&l, dir.join(name)).unwrap();
    }
    let _ = fs::remove_dir_all(&local_tmp);

    let merger = VideoMerger::new(Config::default());
    let (say, logs) = say_collector();
    let report = merger.merge_directory(&dir, &say, None, None);
    let out = dir.join("V1.mp4");
    let out_ok = out.exists();
    let p = merger.probe(&out);
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(report.merged, 1, "网络目录合并应成功; messages={:?} logs={:?}", report.messages, logs.lock().unwrap());
    assert!(out_ok, "网络目录成品应已落盘");
    assert!(p.ok && p.vcodec.starts_with("av1"), "网络成品应为 AV1: {:?}", p);
    assert!((p.duration - 3.0).abs() < 0.5, "时长应≈3s，实际 {}", p.duration);
    eprintln!("SMB_MERGE_OK duration={} size_ok={out_ok}", p.duration);
}
