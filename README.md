# dl-rs

轻量多连接下载工具（Rust）。下载核心参考 IDM 的动态分段机制，去掉内核驱动和自研协议栈。

当前进度：**M1 命令行版 + 浏览器扩展**。

## 功能

- 多连接动态分段：空闲连接从剩余最多的区间中点切开，低于 `--min-split` 不再切
- 连接自动"续流"：一段下完直接滚进相邻的空闲段，少发请求（很多服务器限制的是请求频率）
- 预分配文件 + 按偏移写盘，没有"合并分段"这一步
- 断点续传：旁路 `.dlstate` 文件，`快照 → fsync 数据 → 原子替换状态文件`，崩溃也不会把未落盘数据记成已完成
- `If-Range` + ETag/Last-Modified 校验，服务器文件变了自动从头下
- 链接过期可换新地址续传（同一输出文件名 + 大小/ETag 一致即可）
- 服务器限连接（429/503）时自动收缩到服务器能接受的连接数，之后每 30 秒试探加一条
- 慢连接替换：低于平均速度 30% 持续约 10 秒就重连
- 不支持 Range 的服务器自动降级为单连接
- 文件名：`Content-Disposition`（含 RFC 5987 `filename*`）→ URL → 默认名；过滤 Windows 非法字符和保留名；重名自动加 `(1)`
- 全局限速、HTTP/SOCKS5 代理、自定义请求头、SHA-256 校验
- Ctrl+C 暂停并保存进度，再次运行同一命令继续

## 浏览器扩展（Chrome / Edge / Brave）

- 接管浏览器下载：取消浏览器自己的下载，连同 Cookie、Referer、User-Agent 交给 `dl`（大于 1 MB 的文件）
- 嗅探页面媒体：视频/音频文件、HLS（m3u8）、DASH（mpd）、YouTube googlevideo 流，图标角标显示数量，弹窗里一键下载
- YouTube：按 itag 归并同一路流并去掉 `range`/`rn` 等每次变化的参数；播放器用 SABR（POST + UMP）协商的流会标出来，它不是可直接下载的文件地址
- 右键菜单"Download with dl-rs"
- 本地桥接程序 `dl-nmhost`（Native Messaging），扩展 ID 固定为 `cpjmbifobahnekhkmfejokhombhnljbp`

安装（Windows）：解压 Release 包 → 运行 `install.bat` → 打开 `chrome://extensions` 或 `edge://extensions`，开启开发者模式 → "加载已解压的扩展程序"选包里的 `extension` 文件夹。

## 用法

```bash
dl https://example.com/file.iso                 # 8 连接，存到当前目录
dl -c 16 -d D:\Downloads <URL>                  # 16 连接，指定目录
dl -o out.zip --limit 5M <URL>                  # 指定文件名并限速 5 MB/s
dl -H "Cookie: a=b" --referer <页面> <URL>       # 带登录态
dl --proxy socks5h://127.0.0.1:1080 <URL>
dl --sha256 <hex> <URL>                          # 下完校验
DL_LOG=dl_core=debug dl <URL>                    # 查看分段/重连日志
```

## 构建

```bash
cargo build --release          # 产物：target/release/dl(.exe)，约 5 MB
cargo test                     # 单元测试 + 模拟服务器集成测试
```

Windows 需安装 Rust（MSVC 工具链）。TLS 用 rustls（aws-lc-rs），首次编译需要 CMake 和 C 编译器（VS Build Tools 已包含）。

## 结构

```
crates/
  dl-core/   下载引擎
    probe.rs      首次请求：大小、Range 支持、ETag，连接留作 0 号工作者
    segments.rs   分段计划：claimed/written 双游标，切分、续流、释放
    engine.rs     调度器、工作者、限连自适应、慢连接替换、持久化、收尾
    state.rs      .dlstate 读写（原子替换）
    fileio.rs     跨平台按偏移写（pwrite / seek_write）
    filename.rs   文件名解析与清洗
    ratelimit.rs  全局令牌桶
  dl-cli/    命令行（clap + indicatif）
  dl-nmhost/ Native Messaging 桥接：收扩展消息、启动 dl、install/uninstall 注册
extension/   MV3 扩展：background.js（接管+嗅探）、media.js（识别规则，可单测）、popup
packaging/   安装脚本
```

## 测试覆盖

模拟服务器可配置：不支持 Range、中途断连、随机 429、限并发连接数、ETag 变化、限速。集成测试覆盖：
逐字节一致、SHA-256 校验、无 Range 降级、断连恢复、429 恢复、取消后续传（含换 URL）、文件变化重下、空文件、
服务器文件名/重名、限速生效、限连时不卡死且请求数受控。

## 路线图

- M2：守护进程 + 下载队列（扩展已完成）
- M3：HLS/DASH（清单解析 + 分片并发 + ffmpeg 合并）
- M4：Tauri 图形界面、安装包
