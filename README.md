# flash-image-compressor

<p align="left">
  <img src="assets/app_icon.png" width="96" alt="flash-image-compressor icon" />
</p>

拖放式批量图片压缩与视频处理工具箱 —— [image-compressor-toolbox](https://github.com/XyNull/image-compressor-toolbox) 的 **Rust + egui 重写版**。单文件免 Python 环境、秒开、界面流畅，并针对局域网 SMB 远程目录做了专门优化。

## 功能

- **双标签页界面**：图片列表与视频合并流图拆分为两个浏览器风格标签页显示，各自独占中央区域；支持点击标签、`Ctrl+Tab` / `Ctrl+1` / `Ctrl+2` 切换，并自动记住上次打开的标签页。
- **图片批量压缩**：基于魔数识别格式（JPEG / PNG / WebP / AVIF / HEIC / GIF / BMP / TIFF），自动转 RGB、按质量与目标体积循环缩小；支持「输出到 `compressed/` 子目录」与「直接覆盖原图」两种模式（覆盖带重试与残留检测恢复）。
- **动图转视频**：动图 GIF / APNG 自动调用 FFmpeg 转 MP4（H.265，优先 NVENC / QSV，回退 CPU libx265）；体积变大时自动跳过。
- **视频合并转码 AV1**：同目录同规格视频自动分组拼接并转码 AV1（`av1_qsv` / `libsvtav1` / `libaom-av1`），支持音轨混编、时长校验与 PTS 异常自动修复，自绘合并流水线示意图实时显示进度。
- **SMB 局域网优化**：并行目录遍历、单文件单趟 stat、并行魔数/视频 ffprobe 探测（带缓存）、合并残留检测目录列表复用、256KB 大块缓冲读取、本地暂存转码产物校验后再顺序写回 SMB，避免 `+faststart` 在网络盘上的二次全文件重写。
- **Windows 性能细节**：自动关闭进程/线程 EcoQoS 功耗节流（含每个 ffmpeg/ffprobe 子进程），读取 HWiNFO 共享内存显示 CPU 封装功耗。

## 配置与日志位置

配置文件、界面状态和日志统一放在用户目录下，**exe 放在硬盘任意位置、任意文件名打开，读写的都是同一份配置**：

| 内容 | 默认路径 |
| --- | --- |
| 配置文件 | `~/.config/flash-image-compressor/config.toml`（Windows 即 `%USERPROFILE%\.config\flash-image-compressor\config.toml`） |
| 主题等界面状态 | `~/.config/flash-image-compressor/gui_state.json` |
| 运行日志 / panic 日志 | `~/.config/flash-image-compressor/logs/` |

- 首次启动若目标位置还没有 `config.toml`，会依次尝试从旧默认目录（`%APPDATA%\flash-image-compressor`）和 exe 同目录复制迁移 `config.toml`、`gui_state.json` 与历史日志（不覆盖已有文件，也不删除旧文件）。
- 如需把配置放到其他位置，可设置环境变量 `FLASHCOMP_CONFIG_DIR` 指定目录。
- 在 GUI「设置」里修改参数会保留 TOML 原有注释写回 `config.toml`。

## 构建

需要 Rust（edition 2024，建议 1.95+）与已加入 PATH 的 `ffmpeg` / `ffprobe`：

```bash
cargo build --release -p flash-image-compressor
```

产物位于 `target/release/flash-image-compressor.exe`（release 为纯 GUI 子系统，无控制台黑框，内置 `assets/app_icon.ico` 图标与窗口/任务栏图标）。

## 本地签名（可选）

自签证书可减少 SmartScreen「未知发布者」提示（仅在本机信任该根证书时有效，不能替代对外发布的正式代码签名证书）。每次重新编译后签名会失效，需重新运行：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\sign-local.ps1
# 如需把公钥导入当前用户受信任根证书颁发机构（Windows 会弹一次确认框）：
powershell -ExecutionPolicy Bypass -File scripts\sign-local.ps1 -TrustRoot
```

## 测试

```bash
cargo test --workspace
```

测试覆盖魔数识别、动图判定、压缩/覆盖流水线、视频合并转码流水线（真实 FFmpeg）与扫描/配置/设置写回。SMB 远程基准与网络路径暂存检查为默认跳过的测试，可通过环境变量指定网络目录后加 `-- --ignored --nocapture` 单独运行。
