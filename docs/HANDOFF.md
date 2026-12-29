# dl-rs 交接说明（2026-12-29，v0.6.0）

## 结构
- `crates/dl-core`：下载引擎（多连接分段、续传 `.dlstate`）、`stream/`（HLS/DASH、ffmpeg 封装）、`extract/`（网页解析：yt-dlp 桥接 + 内置通用解析）、`job.rs`（file/hls/dash/page）
- `crates/dl-ipc`：本机 JSON-over-TCP 协议，令牌在 `daemon.json`
- `crates/dl-daemon`：后台队列（`queue.json`、`settings.json`），平均/最高速度统计
- `crates/dl-cli`：`dl` 命令（下载、队列、`config`、`info`、`daemon`）
- `crates/dl-nmhost`：浏览器 Native Messaging 桥（仅 Chromium 系）
- `extension/`：MV3 扩展（嗅探、接管、请求头捕获、通知、弹窗队列）
- `gui/`：Tauri 2 桌面端（`gui/ui` 前端，`gui/src-tauri` 后端，NSIS 安装包附带 yt-dlp）

## 构建与测试
- `cargo test --workspace`、`cargo clippy --workspace --all-targets`（v0.6.0：Rust 71 个测试）
- `cd extension && node --test`（9 个测试）
- 部分测试需要 ffmpeg / yt-dlp，没装时自动跳过
- GUI 只在 CI 的 windows-latest 上编译

## 发布
- 改版本号：`Cargo.toml`（workspace）、`gui/src-tauri/Cargo.toml`、`gui/src-tauri/tauri.conf.json`、`extension/manifest.json`
- 推送 `vX.Y.Z` 标签 → `release.yml` 编译 Windows（安装版/免安装/命令行）、Linux、macOS（编译机偶尔分配不到）并发布

## 未完成 / 已知问题
- 未签名：Defender 会对命令行 zip 报 Wacatac 类误报；根治需要代码签名证书，或向微软提交误报
- GUI 和安装包尚未在真实 Win11 上系统点测
- Firefox 不支持（MV3 service worker）
- 一次性/脚本实时签名的流媒体地址转交后会失效，外部下载器无法绕过
- 不处理 DRM
