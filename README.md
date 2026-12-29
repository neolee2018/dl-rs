# dl-rs

轻量多连接下载工具（Rust）。下载核心参考 IDM 的动态分段机制，去掉内核驱动和自研协议栈。

包含：下载引擎、后台队列、命令行、HLS/DASH 流媒体下载、网页视频解析、浏览器扩展、Windows 图形界面和安装包。

## 安装（Windows 10/11）

1. 从 [Releases](https://github.com/neolee2018/dl-rs/releases) 下载 `dl-rs-<版本>-windows-x64-setup.exe` 并安装（装在当前用户下，不需要管理员权限）
2. 安装程序会自动注册浏览器桥接
3. 打开 dl-rs → 设置，复制扩展目录；在 `chrome://extensions` 或 `edge://extensions` 开启开发者模式 → "加载已解压的扩展程序" → 选该目录
4. Windows 安装包已附带 yt-dlp（网页视频解析）；站点改版导致解析失败时，在安装目录运行 `yt-dlp -U` 更新
5. 下载 HLS/DASH 视频时需要 ffmpeg 合并（放到 dl-rs 安装目录或 PATH 里即可）；没有 ffmpeg 时保存为 `.ts` 或分开的音视频文件

也可以用免安装版 `windows-x64-portable.zip`：解压后运行 `install.bat` 注册浏览器桥接，再运行 `dl-rs.exe`。

### 弹窗显示"⚠ ext vX · host vY"（版本不一致）

浏览器启动的仍是旧版本的 `dl-nmhost.exe`（注册表里的桥接还指向旧的免安装目录，或旧文件当时被占用没能替换）。鼠标悬停在这行上会显示旧 host 的路径和修复命令。手动修复：打开"命令提示符"，执行（安装版的默认目录；免安装版换成新版本解压的目录）：

```bat
"%LOCALAPPDATA%\dl-rs\dl.exe" stop
"%LOCALAPPDATA%\dl-rs\dl-nmhost.exe" install
"%LOCALAPPDATA%\dl-rs\dl-nmhost.exe" status
```

`install` 会把 Chrome、Edge、Chromium、Brave 的注册全部改指向这个目录，并列出被替换的旧注册；`status` 显示每个浏览器实际会启动哪个 `dl-nmhost.exe`。然后在 `chrome://extensions`（或 `edge://extensions`）点扩展上的刷新按钮。从 v0.6.2 起，安装程序会先结束正在运行的 dl / dl-nmhost 再替换文件，dl-rs 图形界面启动时也会自动修正指向旧目录的注册。

## 功能

### 下载引擎
- 多连接动态分段：空闲连接从剩余最多的区间中点切开，低于 `--min-split` 不再切
- 连接续流：一段下完直接滚进相邻的空闲段，少发请求
- 预分配文件 + 按偏移写盘，没有"合并分段"这一步
- 断点续传：旁路 `.dlstate` 文件，`快照 → fsync 数据 → 原子替换`
- `If-Range` + ETag/Last-Modified 校验；服务器两者都没有时，比对文件开头 64 KB 的哈希
- 单个连接重试耗尽时，它的分段交还给其他连接，不中断整个下载
- 服务器限连接（429/503）时自动收缩，之后试探增加
- 慢连接替换、无 Range 自动降级单连接
- 文件名解析（RFC 5987、中文、Windows 非法字符/保留名、重名加 `(1)`）
- 限速、HTTP/SOCKS5 代理、自定义请求头、SHA-256 校验

### 流媒体（HLS / DASH）
- HLS：主播放列表选最高分辨率，支持独立音轨、AES-128 解密、`EXT-X-BYTERANGE`、fMP4（`EXT-X-MAP`）
- 直播 HLS：持续录制直到播放列表结束；停止录制即保存
- DASH：静态 MPD，多 Period 依次拼接，选最佳视频+音频，支持 SegmentTemplate（`$Number$`/`$Time$`/SegmentTimeline、presentationTimeOffset）、SegmentList、单文件
- 分片流式写盘、按空闲时间判超时，大分片中断后从断点继续
- 中途切换 init 段（插播广告、多 Period）的流分段封装后用 ffmpeg 拼接
- 分片并发下载、可断点续传；最后用 ffmpeg 无损封装成 mp4
- 有 DRM 的流（SAMPLE-AES、Widevine/PlayReady）会直接拒绝，不做破解

### 网页视频解析
- 给一个视频页面地址（命令行 `--kind page`、界面选「网页视频」、扩展弹窗「Download this page's video」或右键菜单）
- 有 yt-dlp 时用它解析各大站点（找 `DL_YTDLP`、程序目录、PATH），只取真实媒体地址，下载仍走本工具的多连接 / HLS / DASH 引擎；视频音频分开时用 ffmpeg 合并
- 没有 yt-dlp 或解析失败时用内置通用解析：`<video>/<source>`、og:video / twitter:player:stream、JSON-LD contentUrl、页面脚本里的 m3u8/mpd/mp4 地址
- 页面 Cookie 只发给同源的媒体地址
- `dl info <页面>` 列出解析结果和全部格式
- 不处理 DRM；下载站点内容请遵守该站服务条款

### 下载文件夹
- 默认用 Windows 的「下载」文件夹（如果在资源管理器里把它移到了 D:\Downloads，会自动跟随）
- 界面：设置 → 默认下载目录 → 浏览…；命令行：`dl config --dir D:\Downloads`
- 保存时检查路径是完整路径且可写，设置保存在 settings.json，重启后保留

### 后台队列
- `dl daemon` 常驻后台，任务存在 `queue.json`，重启后自动继续
- 同时下载数、默认目录、连接数可配置（`settings.json`）
- 客户端（命令行、扩展、图形界面）通过本机 127.0.0.1 + 随机令牌通信；Cookie 只走本地连接，不出现在命令行

### 浏览器扩展（Chrome / Edge / Brave，不支持 Firefox）
- 接管浏览器下载（>1 MB；大小未知时只接管常见下载类型），连同 Cookie、Referer、User-Agent 交给队列；表单 POST 产生的下载留给浏览器
- 流媒体的 Cookie 只发给页面同源的请求，CDN 上的分片和密钥请求不带 Cookie
- 嗅探时记下播放器实际发出的 Origin、Referer、Authorization 和站点自定义 X- 请求头，发送下载时一起转交；没有捕获到 Origin 时按 Referer 补上
- 下载失败会写明是播放列表、密钥还是分片被拒、在哪个域名
- 嗅探到资源时不弹系统通知，只在图标角标和弹窗"On this page"列表里显示；下载完成或失败时才弹通知（每个任务每次状态变化只通知一次，点击"完成"通知可在文件夹中显示文件；可在弹窗底部"Notify when done or failed"关闭）
- 资源列表显示后缀和大小；m3u8/mpd 读取清单估算大小（带 ≈），有字节范围时为精确值，并显示清晰度和时长
- 下载列表：完成项显示平均速度和最高速度，📁 在资源管理器中定位文件，「Clear history」一键清空已完成和失败的记录（文件保留）
- 仅支持 Chromium 内核浏览器；Firefox 不支持 MV3 service worker，暂不可用
- 嗅探页面媒体：视频/音频文件、HLS、DASH、YouTube googlevideo 流；弹窗里一键下载、查看队列进度、暂停/继续
- YouTube 的 SABR 流（播放器协商、无文件地址）会标出且不能下载

### 图形界面
- 队列列表：进度、速度、连接数、剩余时间；暂停/继续/移除/打开文件/在文件夹中显示
- 粘贴链接添加，自动识别 m3u8/mpd
- 设置：默认目录、同时任务数、连接数、注册浏览器桥接
- 关闭窗口不影响下载（下载在后台进程里）

## 命令行

```bash
dl <URL>                                   # 前台下载（自动识别 .m3u8/.mpd）
dl -c 16 -d D:\Downloads <URL>
dl --kind hls -o show.mp4 <URL>
dl --kind page <视频页面>                  # 解析网页里的视频
dl info <视频页面>                         # 只看解析结果
dl -H "Cookie: a=b" --referer <页面> <URL>

dl add <URL>                               # 加入后台队列（自动启动守护进程）
dl list [-w]                               # 查看队列（-w 每秒刷新）
dl pause <ID> / dl resume <ID>
dl remove <ID> [--delete]
dl clear                                   # 清除已完成
dl stop                                    # 停止守护进程（未完成的下次继续）
```

## 构建

```bash
cargo build --release              # dl、dl-nmhost
cargo test --workspace             # 单元 + 集成测试（装了 ffmpeg 时包含真实媒体测试）
cd gui && npx @tauri-apps/cli@2 build   # 图形界面 + 安装包（需先构建上面两个）
```

推送 `v*` 标签后 GitHub Actions 自动编译并发布：Windows（安装版、免安装版、命令行）和 Linux 命令行；以及 macOS（Apple 芯片）命令行包。macOS 包依赖 GitHub 的 macOS 编译机，偶尔分配不到时那一版会缺 macOS 包（v0.4.0 就缺）。

## 结构

```
crates/
  dl-core/    下载引擎；stream/ 下是 HLS、DASH、ffmpeg 封装
  dl-ipc/     客户端与守护进程之间的本地协议
  dl-daemon/  后台队列
  dl-cli/     命令行 dl
  dl-nmhost/  浏览器 Native Messaging 桥接
gui/          Tauri 图形界面（ui/ 前端，src-tauri/ 后端与安装包配置）
extension/    MV3 浏览器扩展
packaging/    免安装版脚本
```
