# rbit（清流下载）

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2024_Edition-orange.svg)](https://www.rust-lang.org/)
[![CI](https://github.com/lijian616c-coder/rbit/actions/workflows/ci.yml/badge.svg)](https://github.com/lijian616c-coder/rbit/actions/workflows/ci.yml)

**下载界的一股清流** —— 一个干净、极简、零广告、零捆绑的 **纯 Rust 多协议桌面下载器与网页内容采集助手**。

基于 [`librqbit`](https://github.com/ikatson/rqbit) 异步 BitTorrent 引擎、自研多线程 HTTP Range 断点续传引擎与 [`eframe` / `egui`](https://github.com/emilk/egui) 原生桌面界面构建，内置百度网盘浏览/转存模块、免注册表的 Manifest V3 浏览器扩展（`v0.3.0`）与可插拔视频站点引擎。

---

## 核心特性

### 纯净克制 · 现代桌面体验
- **无流氓行为 & 绿色便携**：单文件可执行程序，无弹窗广告、无捆绑后台服务；当 `rbit.exe` 同级目录存在 `portable.flag` 或 `data/` 目录时自动启用绿色便携模式，配置、BT 会话、DHT 路由表、公共 Tracker 缓存、断点与默认下载目录全部留在软件自身目录内，不污染系统盘。
- **系统托盘 & 单实例唤醒**：点击右上角 `X` 或最小化默认收纳到右下角系统托盘继续后台下载与浏览器接管，仅托盘右键「完全退出」才彻底关闭（可在设置中切换回退出确认框）；再次打开图标自动唤醒并置顶现有窗口，不会重复多开（退出前自动落盘全部进度/断点并还原代理）。
- **分组折叠 & 清爽界面**：任务列表自动分为可折叠的「正在下载」与「已完成」两组，分组栏支持右键一键「删除所有」（可选连同本地磁盘文件一起删除）；内置高对比度浅色 / 深色主题与清晰中文排版。

### BT / 磁力全能（类 qBittorrent 体验）
- **多源直达，免先下种子**：支持 `.torrent` 文件（含直接拖拽到窗口）、浏览器带登录态 Cookie 内存直拉 `.torrent`、动态 `application/x-bittorrent` 响应自动转交 BT、`magnet:` 磁力链接与 40 位裸 InfoHash。
- **完整协议栈 & 磁力极速解析**：内置 DHT（6 节点全球高存活引导）、TCP + uTP 双栈（含 IPv6）、UPnP 自动端口映射、局域网发现（LSD）、FastResume 与单文件勾选下载；解析磁力时并发执行 **HTTPS 公共种子缓存秒拉（本地校验 SHA-1 防篡改）** + **Leecher 模式（`left > 0`）多路 UDP/HTTP Tracker 预汇报找做种节点** + **每 50 秒自动重连刷新**，侧边栏实时显示阶段进度与耗时，并支持单项 `×` 取消或「全部取消」；设置中支持按需开启 **BT 可选 SOCKS5 代理**。
- **已完成防误重下**：自动维护已完成种子归档记录（`bt_completed.json`），文件解压移走或删除后重启软件不会从 0% 重新拉取；支持在设置中开启「BT 完成后自动暂停做种」。
- **多源并发公共 Tracker 聚合**：并发拉取并去重多路公开 Tracker 源自动注入任务，内置「精选推荐（400+）」与「极限全量（1300+）」预设，并支持自定义 Tracker。
- **内置公开种子搜索 & Tracker 查人数（Scrape）**：
  - 左侧「公共 Tracker → 种子搜索」默认并发检索 [Torrents.csv](https://torrents-csv.com/)、[Bitsearch](https://bitsearch.eu/api)、[Knaben](https://knaben.org/api/v1/) 和 APIBay，关键词仅发送给已勾选源，支持分页加载更多与失败源单独重试；
  - 列表按 InfoHash 跨来源去重（同名不同哈希分别保留），悬停「来源」列可查看全部命中源，可一键复制磁力或按当前设置直接添加下载；
  - 支持选择公共 Tracker 对结果行或任意磁力/BTIH 单独执行 [UDP (BEP 15)](https://www.bittorrent.org/beps/bep_0015.html) / [HTTP(S) (BEP 48)](https://www.bittorrent.org/beps/bep_0048.html) Scrape 查询，仅查做种与下载人数而不启动下载。

### HTTP / HTTPS 多线程分片 + 真·断点续传
- 自动探测 `HEAD` / `Range: bytes=0-0`，支持 1～32 并发分片线程、分片进度实时可视化、断流自动重连；
- 定期与退出时落盘分片偏移（`.rbitpart` + `http_tasks.json`），暂停或重启软件零重复续传；
- 支持透传并持久化 `Referer` / `Cookie` / `User-Agent`，避免防盗链 403；
- 自动根据 `Content-Type` 为无后缀直链补全扩展名，并支持**画廊/图站二级 HTML 预览页自动穿透提取高清原图**（内置温和并发限流）。

### 百度网盘集成（可选编译开关 `baidu`，默认启用）
- **免 F12 自动登录**：安装清流浏览器扩展（`v0.3.0`）后，在 Chrome/Edge 登录 `pan.baidu.com` 即可自动把会话同步到本地 `rbit`；未装扩展时也可使用手机百度/网盘 App 扫码或手动粘贴 Cookie。凭证单独保存在 `data/baidu_session.bin`，在 Windows 上通过 **DPAPI** 加密存储（仅当前系统用户可解密），绝不写入 `config.json`，本地同步接口也严格拒绝非浏览器扩展来源请求且永不回显凭证。
- **共用 RBIT 多线程引擎 & 临时链接自动续签**：网盘浏览、云端搜索、单文件/整目录下载全部交由 RBIT 自研 HTTP 分片引擎统一调度，与 BT/HTTP/视频共用任务列表；支持独立的并发文件数（默认 2）与线程数（默认 4，避免非会员限流）限制；下载中或重启恢复时若百度临时直链（`dlink`）过期，引擎会自动重新解析最新直链并无缝续传。
- **分享链接转存下载**：在任意 `pan.baidu.com/s/...` 分享页点击右下角扩展注入的「用清流下载」按钮（或右键链接 / 直接把分享口令粘贴进「添加任务」），即可列出分享目录并一键转存到自己的网盘（默认 `/清流转存`）后自动开始下载。
- **安全边界说明**：本工具**不冒充官方客户端**（不安装自签名根证书拦截 `localhost.pan.baidu.com`，也不注册 `baiduyunguanjia://` 协议），亦不破解百度服务端会员限速；如需构建不含网盘模块的纯下载器版本，可使用 `cargo build --release --no-default-features`。

### 浏览器网页感应扩展（`v0.3.0`，Chrome / Edge 通用）
- **免注册表本地桥接**：仅监听 `127.0.0.1:16800`，`rbit` 未运行时自动放行浏览器自身下载，并已屏蔽浏览器启动时的历史下载记录回放；
- **百度网盘自动同步与分享页按钮**：自动同步 `pan.baidu.com` 登录态，在分享页右下角注入「用清流下载」按钮并提供右键菜单转存入口；
- **右键与批量资源下载**：支持接管指定扩展名下载、右键单链下载（自动穿透二级页原图 / 自动转交动态种子）、下载当前图片/媒体、**批量扫描本页全部资源并按扩展名/图集分组自选下载**、一键带登录态下载当前页视频与实时音视频流嗅探；
- **网页文字提取 & 多章节批量合并**：
  - 支持一键提取当前页面正文，自动过滤导航栏、广告、评论等干扰块，并支持点选指定正文区域；
  - 支持识别文章目录/连载章节列表，自选章节范围批量抓取并合并整理为 **TXT** 或 **Markdown**，可一键复制、浏览器导出或直存到 `rbit` 下载目录。

### 可插拔全平台视频引擎 & 微信视频号按需嗅探
- **全平台视频下载**：支持接入 [`yt-dlp`](https://github.com/yt-dlp/yt-dlp) + [`FFmpeg`](https://ffmpeg.org/)（放入 `tools/` 目录，支持软件内一键下载/更新 `yt-dlp`），支持多任务并发、实时速率与进度回显、416 断点重试与活动任务去重，覆盖 **B站（含 4K 音视频无损合并）/ 抖音（支持直接粘贴 APP 分享口令）/ YouTube / 小红书 / X / `.m3u8`** 等 1000+ 站点，浏览器扩展可直接导出 Netscape Cookie 透传绕过 Windows Cookie 加密锁；
- **微信视频号按需嗅探**：支持按需挂载 [`wx_channels_download`](https://github.com/ltaoo/wx_channels_download)（`tools/wx_channels.exe`）：默认关闭，开启前自动备份并串联现有 Windows 系统代理（不中断科学上网），停止或关闭窗口自动精准还原（含崩溃重启自愈守护）。

---

## 常用快捷键与操作

在主任务列表选中任务后：

| 操作 / 快捷键 | 功能 |
| :--- | :--- |
| `Delete` | 立即从列表移除选中任务（**保留本地磁盘文件**，方便连按清理） |
| `Shift + Delete` | 弹出删除确认框并默认勾选「连同磁盘文件一起删除」（`Enter` 确认 / `Esc` 取消） |
| `Space` | 快速暂停 / 继续当前选中任务 |
| 右键分组标题栏 | 在「正在下载」或「已完成」分组标题上右键，可一键「删除所有」（可选同时删文件） |

---

## 快速开始

### 方式一：直接下载 Release 便携包（Windows）

1. 前往 [Releases](https://github.com/lijian616c-coder/rbit/releases) 下载 `rbit-v*-windows-x86_64-portable.zip` 并解压到任意目录；
2. 双击 `rbit.exe` 即可运行（默认开启绿色便携模式）。

### 方式二：安装配套浏览器扩展（`v0.3.0`，Chrome / Edge）

1. 在浏览器地址栏打开 `chrome://extensions/`（Edge 打开 `edge://extensions/`）；
2. 打开「开发人员模式」；
3. 点击「加载已解压的扩展程序」，选择 `browser-extension` 目录即可；
4. 如需使用**百度网盘模块**：安装扩展后在浏览器正常登录 `pan.baidu.com` 即自动同步登录态，打开任意分享页可点击右下角 **「用清流下载」** 一键转存并下载。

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

# 可选：编译不含百度网盘模块的纯下载器版本
cargo build --release --no-default-features

# 一键打包绿色便携 ZIP 包（输出在 dist/ 目录，默认 v0.2.0）
powershell -ExecutionPolicy Bypass -File scripts/package-windows.ps1
```

---

## 项目结构

```text
rbit/
├── src/
│   ├── main.rs                 # 应用入口、单实例守护、中文字体加载与原生图标生成
│   ├── single_instance.rs      # Windows 命名互斥量与回环唤醒已有窗口
│   ├── tray.rs                 # 系统托盘图标、右键菜单与显示/隐藏控制
│   ├── config.rs               # JSON 配置持久化与绿色便携模式检测
│   ├── engine.rs               # 统一异步调度引擎（BT / HTTP / 百度网盘 / 视频 / 微信视频号）
│   ├── bt_history.rs           # 已完成 BT 任务归档记录（防止移走文件后误重下）
│   ├── magnet_boost.rs         # 磁力极速解析（公共缓存 SHA-1 校验秒拉 + Leecher 预汇报 + 6 节点 DHT 引导）
│   ├── http_dl.rs              # 多线程 Range 分片 HTTP 引擎、断点续传与种子内存直拉
│   ├── html_media.rs           # Content-Type 自动补全后缀与二级 HTML 原图穿透解析
│   ├── trackers.rs             # 公共 Tracker 多源并发聚合同步与预设管理
│   ├── torrent_search.rs       # 公开索引搜索与 Tracker Scrape 查询
│   ├── torrent_search/index.rs # 各搜索源请求、响应解析与分页
│   ├── baidu/                  # 百度网盘集成模块（feature `baidu` 控制：DPAPI 会话、API、分享转存、扫码、调度）
│   ├── bridge.rs               # 仅监听 127.0.0.1 的本地浏览器扩展 HTTP 桥接服务（含文本直存与网盘同步）
│   ├── video_dl.rs             # 可插拔 yt-dlp + ffmpeg 多并发视频引擎封装
│   ├── wechat_channels.rs      # 微信视频号按需代理控制与系统代理备份/串联/自愈
│   ├── format.rs               # 字节、速率、ETA、分享率格式化工具
│   ├── ui.rs                   # 基于 egui / eframe 的主界面、主题系统与精简弹窗
│   ├── ui/baidu_pan.rs         # 百度网盘浏览页与分享链接转存弹窗
│   └── ui/torrent_search.rs    # 种子搜索与 Scrape 查询窗口
├── browser-extension/          # Chrome / Edge 通用 Manifest V3 扩展（v0.3.0）
│   ├── background.js           # 下载接管、右键菜单、百度登录同步、视频流嗅探与桥接通信
│   ├── baidu_share.js          # 百度网盘分享页「用清流下载」按钮注入脚本
│   ├── popup.html / popup.js   # 扩展状态、视频流列表与快捷入口
│   ├── batch.html / batch.js   # 页面资源按扩展名/图集分组批量下载界面
│   └── text_extractor.js / text.html / text.js  # 网页正文提取与多章节目录批量合并
├── scripts/                    # 便携版打包脚本
└── .github/workflows/          # GitHub Actions CI 与自动发布工作流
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
