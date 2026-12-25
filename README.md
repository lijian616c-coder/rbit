# rbit

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024_Edition-orange.svg)](https://www.rust-lang.org/)
[![CI](https://github.com/lijian616c-coder/rbit/actions/workflows/ci.yml/badge.svg)](https://github.com/lijian616c-coder/rbit/actions/workflows/ci.yml)

一个干净、极简、零广告、零后台驻留的 **纯 Rust 多协议桌面下载器**。

基于 [`librqbit`](https://github.com/ikatson/rqbit) 异步 BitTorrent 引擎、自研多线程 HTTP Range 断点续传引擎与 [`eframe` / `egui`](https://github.com/emilk/egui) 原生桌面界面构建，并配套免注册表的 Manifest V3 浏览器扩展与可插拔视频站点引擎。

---

## 核心特性

- **纯净无流氓行为**：单文件可执行程序，无弹窗广告、无捆绑服务；关闭窗口即保存全部进度/断点、自动还原代理并彻底退出进程。
- **绿色便携模式**：当 `rbit.exe` 同级目录存在 `portable.flag` 或 `data/` 目录时，所有配置、BT 会话、DHT 路由表、公共 Tracker 缓存、断点与默认下载目录全部保留在软件自身目录内，不污染系统盘。
- **BT / 磁力全能（类 qBittorrent 体验）**：
  - 支持 `.torrent` 文件（含直接拖拽到窗口）、`magnet:` 磁力链接、40 位裸 InfoHash；
  - 内置 DHT、TCP + uTP 双栈（含 IPv6）、UPnP 自动端口映射、局域网发现（LSD）、FastResume 与单文件勾选下载；
  - 自动从多镜像订阅源同步公共 Tracker 并自动注入任务，支持自定义 Tracker。
- **HTTP / HTTPS 多线程分片 + 真·断点续传**：
  - 自动探测 `HEAD` / `Range: bytes=0-0`，支持 1～32 并发分片线程、分片进度实时可视化、断流自动重连；
  - 定期与退出时落盘分片偏移（`.rbitpart` + `http_tasks.json`），暂停或重启软件零重复续传；
  - 支持透传并持久化 `Referer` / `Cookie` / `User-Agent`，避免防盗链 403；
  - 自动根据 `Content-Type` 为无后缀直链补全扩展名，并支持**画廊/图站二级 HTML 预览页自动穿透提取高清原图**（内置温和并发限流）。
- **浏览器网页感应与右键扩展（Chrome / Edge 通用）**：
  - 本地回环桥接服务（仅监听 `127.0.0.1:16800`，无需修改注册表）；
  - 自动接管指定扩展名的浏览器下载（`rbit` 未运行时自动放行浏览器自身下载）；
  - 右键菜单：下载单链（自动穿透二级页原图）、直接下载当前图片/媒体、**批量扫描本页全部资源并按扩展名/图集分组自选下载**、一键带登录态下载当前页视频；
  - 轻量实时网页音视频流嗅探。
- **可插拔全平台视频引擎 & 微信视频号按需嗅探**：
  - 支持接入 [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) + [`FFmpeg`](https://ffmpeg.org/)（放入 `tools/` 目录，支持软件内一键下载/更新 `yt-dlp`），覆盖 **B站 / 抖音（支持直接贴 APP 分享口令） / YouTube / 小红书 / X / `.m3u8`** 等 1000+ 站点，浏览器扩展可直接导出 Netscape Cookie 透传绕过 Windows Cookie 加密锁；
  - 支持按需挂载 [`wx_channels_download`](https://github.com/ltaoo/wx_channels_download)（`tools/wx_channels.exe`）用于微信视频号嗅探解密：默认关闭，开启前自动备份并串联现有 Windows 系统代理（不中断科学上网），停止或关闭窗口自动精准还原（含崩溃重启自愈守护）。

---

## 常用快捷键

在主任务列表选中任务后：

| 快捷键 | 功能 |
| :--- | :--- |
| `Delete` | 立即从列表移除任务（**保留本地磁盘文件**，方便连按清理） |
| `Shift + Delete` | 弹出确认框并默认勾选「连同磁盘文件一起删除」（`Enter` 确认 / `Esc` 取消） |
| `Space` | 快速暂停 / 继续当前选中任务 |

---

## 快速开始

### 方式一：直接下载 Release 便携包（Windows）

1. 前往 [Releases](https://github.com/lijian616c-coder/rbit/releases) 下载 `rbit-v*-windows-x86_64-portable.zip` 并解压到任意目录；
2. 双击 `rbit.exe` 即可运行（默认开启绿色便携模式）。

### 方式二：安装配套浏览器扩展（Chrome / Edge）

1. 在浏览器地址栏打开 `chrome://extensions/`（Edge 打开 `edge://extensions/`）；
2. 打开「开发人员模式」；
3. 点击「加载已解压的扩展程序」，选择 `browser-extension` 目录即可。

### 方式三：启用可选视频站点引擎（`tools/` 目录）

为了保持项目体积精简与许可证清晰，Release 便携包默认不包含第三方外部二进制。如需启用视频站点或微信视频号支持：

- **B站 / 抖音 / YouTube / m3u8 等**：
  - 在 `rbit` 的「设置」中点击 **「一键下载/更新 yt-dlp」** 自动下载 `tools/yt-dlp.exe`；
  - 将官方 `ffmpeg.exe` 与 `ffprobe.exe` 放入 `tools/` 目录即可支持 1080P/4K 音视频无损合并为 MP4（下载地址：[yt-dlp/FFmpeg-Builds](https://github.com/yt-dlp/FFmpeg-Builds/releases)）。
- **微信视频号按需嗅探（可选）**：
  - 从 [ltaoo/wx_channels_download](https://github.com/ltaoo/wx_channels_download/releases) 下载 Windows 版本并将可执行文件重命名为 `wx_channels.exe` 放入 `tools/` 目录，即可在 `rbit` 顶部栏一键启停。

---

## 从源码构建

需要 Rust 1.95+（推荐最新稳定版；Windows 推荐 `x86_64-pc-windows-msvc` 工具链与 Visual Studio Build Tools）。

```powershell
# 运行全部单元测试与集成测试
cargo test

# 开发模式运行（显示控制台日志）
cargo run

# 编译发布版单文件 EXE（Windows 下自动隐藏控制台黑框）
cargo build --release

# 一键打包绿色便携 ZIP 包（输出在 dist/ 目录）
powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1
```

---

## 项目结构

```text
rbit/
├── src/
│   ├── main.rs            # 应用入口、中文字体加载与原生图标生成
│   ├── config.rs          # JSON 配置持久化与绿色便携模式检测
│   ├── engine.rs          # 统一异步调度引擎（BT / HTTP / 视频 / 微信视频号）
│   ├── http_dl.rs         # 多线程 Range 分片 HTTP 引擎与断点续传
│   ├── html_media.rs      # Content-Type 自动补全后缀与二级 HTML 原图穿透解析
│   ├── trackers.rs        # 公共 Tracker 多镜像同步与本地缓存
│   ├── bridge.rs          # 仅监听 127.0.0.1 的本地浏览器扩展 HTTP 桥接服务
│   ├── video_dl.rs        # 可插拔 yt-dlp + ffmpeg 视频引擎封装
│   ├── wechat_channels.rs # 微信视频号按需代理控制与系统代理备份/串联/自愈
│   ├── format.rs          # 字节、速率、ETA、分享率格式化工具
│   └── ui.rs              # 基于 egui / eframe 的类 qBittorrent 桌面界面
├── browser-extension/     # Chrome / Edge 通用 Manifest V3 扩展
├── scripts/               # 便携版打包脚本
└── .github/workflows/     # GitHub Actions CI 与自动发布工作流
```

---

## 致谢

本项目站在以下优秀开源项目的肩膀上构建：

- [librqbit](https://github.com/ikatson/rqbit) — 高性能纯 Rust 异步 BitTorrent 引擎
- [egui / eframe](https://github.com/emilk/egui) — 纯 Rust 立即模式跨平台 GUI 框架
- [yt-dlp](https://github.com/yt-dlp/yt-dlp) & [FFmpeg](https://ffmpeg.org/) — 强大的开源视频解析与音视频处理工具链
- [wx_channels_download](https://github.com/ltaoo/wx_channels_download) — 开源微信视频号下载工具
- [ngosang/trackerslist](https://github.com/ngosang/trackerslist) & [XIU2/TrackersListCollection](https://github.com/XIU2/TrackersListCollection) — 公开维护的 BitTorrent Tracker 列表

---

## 免责声明与许可

- 本项目以 [MIT License](LICENSE) 开源，仅供个人学习、技术研究与合法资源下载使用。
- 请遵守所在地区法律法规及各内容平台的服务条款与版权规范，切勿将本项目用于侵犯版权或任何违法用途。
