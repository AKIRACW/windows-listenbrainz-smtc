# windows-listenbrainz-smtc

Windows **SMTC（System Media Transport Controls）** 音乐播放统计 + **ListenBrainz** 上报工具，使用 Rust 编写。提供命令行（CLI）与原生桌面图形界面（GUI）两种用法。

- 监听系统内**所有** SMTC 会话（椒盐音乐、其他播放器、浏览器等）；
- 累计真实播放时长写入本地 SQLite，提供终端报表与图形化仪表盘；
- 播放达到门槛时向 ListenBrainz 提交 `single` 记录，曲目开始时提交 `playing_now`；
- 每个会话（按 App ID/AUMID）有独立统计开关，可关闭非音乐的会话；
- 无有效元数据（缺标题或艺人）的会话不统计；
- 网络失败自动进入持久化 outbox 队列重试，重启进程不丢待上报记录；
- GUI 的 **ListenBrainz** 页面可查看账号公开收听统计的完整数据面板（总收听/所选范围收听与日均、累计聆听时长、独立艺人/专辑/曲目，收听活跃度与专辑拼贴、热门艺人/专辑/曲目、每日时段热力图、音乐年代、艺人来源地区、曲风分布、曲风时段、常听艺人演变），统计结果按用户名+范围缓存到本地 SQLite，刷新时先展示缓存并注明数据获取时间；
- 支持主题色自定义（12 个预设配色或 RGB 滑块自定义），实时应用到按钮、开关、导航高亮与统计图表；设置页可开关「透明效果」（Windows 11 磨砂亚克力 Acrylic 材质）；可执行文件内嵌多分辨率应用图标（资源管理器、任务栏与快捷方式均正常显示）。

## 环境要求

- Windows 10/11（x64）
- Rust stable MSVC 工具链（rustup，`x86_64-pc-windows-msvc`）
- Visual Studio C++ 生成工具 + Windows SDK（用于链接与编译 bundled SQLite）
- 可访问 `https://api.listenbrainz.org`

本机已安装：`rustc 1.101.0`；VS Community 2026（MSVC 14.52）+ Windows SDK 10.0.26100。

## 构建与测试

```powershell
cd C:\AZGit\windows-listenbrainz-smtc
cargo build              # debug 产物: target\debug\windows-listenbrainz-smtc.exe / listenbrainz-smtc-gui.exe
cargo build --release    # release 产物: target\release\windows-listenbrainz-smtc.exe / listenbrainz-smtc-gui.exe
cargo test               # 单元测试（门槛规则、ListenBrainz 载荷、Token 校验分类）
```

## 图形界面（GUI）

启动方式（任选其一）：

```powershell
# 直接运行无控制台窗口的 GUI 可执行文件
.\target\release\listenbrainz-smtc-gui.exe

# 或通过 CLI 子命令启动
.\target\release\windows-listenbrainz-smtc.exe gui

# 或 cargo 运行
cargo run --release --bin listenbrainz-smtc-gui
```

GUI 内置后台引擎（与 CLI `run` 共用同一套 SMTC 监听、状态机、outbox 上报线程），打开即开始监听与统计。默认关闭主窗口时最小化到系统托盘、后台统计继续运行（托盘图标左键恢复窗口，右键菜单可“显示主窗口 / 退出”）；可在设置中改为“退出应用”，关闭窗口时自动结算当前曲目并停止监听。侧栏底部显示当前正在播放的专辑封面、曲名、艺人、播放状态与进度。界面使用系统字体（拉丁字符 Segoe UI Variable、中文微软雅黑）并适当放大字号，采用 **Windows 11 原生 Fluent / WinUI 3 风格**：窗口为无边框一体化设计，**顶部自定义标题栏（品牌 + 拖动/双击最大化 + 最小化/最大化/关闭按钮）、侧栏与主内容区共用同一份连续背景材质，没有独立标题栏色块、分割线或独立侧栏底色**，窗口四周保留 5px 边缘/四角拖拽缩放。透明效果开启时（默认）以当前桌面壁纸生成强模糊、深色着色并叠加细颗粒磨砂噪声的亚克力背景，卡片采用半透明磨砂表面 + 低对比度白色描边；透明效果关闭时整窗回到统一的不透明深蓝灰底色（#1C2028）。其余配色：卡片 #2B2F38、1px 细边框 #363C48、4px 卡片/控件圆角、无彩色氛围光；侧栏为 WinUI NavigationView 样式平面导航列表，选中项使用中性浅灰底 + 左侧主题色短指示条；页面使用大号中文标题（无英文 eyebrow），主题强调色仅用于开关、进度条、选中指示与统计图表；开关采用 WinUI ToggleSwitch（40×20 轨道 + 12px 圆形滑块，右侧带「开/关」状态文字）。布局如下：

| 页面 | 功能 |
|---|---|
| 总览 | 今日/近 7 天/近 30 天/全部汇总卡（有效播放、聆听时长、独立曲目、独立艺人）、正在播放（真实专辑封面 + 门槛进度条）、会话统计开关（显示应用图标）、近 7 天聆听趋势、ListenBrainz 上报状态、最近播放 |
| 播放记录 | 最近 200 条播放段（时间、曲目、专辑、来源、收听/门槛、状态），可刷新；表头固定，仅列表内容滚动 |
| 会话管理 | 列出当前全部 SMTC 会话、应用图标与元数据，逐会话切换统计开关（写入 `config.toml`，立即生效） |
| 上报队列 | 查看待上报的 `playing_now` / `single` 记录、重试次数与最后错误，支持“立即重试全部” |
| ListenBrainz | 输入 ListenBrainz 用户名查看完整数据面板：4 项 KPI（总收听/所选范围收听与日均/累计聆听时长/独立艺人·专辑·曲目）、收听活跃度与专辑拼贴、热门艺人/专辑/曲目 Top 10、每日时段热力图（含日均行与最活跃时段）、音乐年代分布、艺人来源地区、曲风分布、曲风时段堆叠图、常听艺人演变；支持本周/本月/今年/全部切换。数据按「用户名 + 范围」缓存到本地 SQLite，刷新时先显示上次数据并标注获取时间；小账号（≤5000 条记录）直接基于原始收听记录实时统计核心指标、时段热力图与艺人演变，避免官方 stats 接口滞后/返回空，曲风/年代/地区使用 MusicBrainz 汇总数据；面板随窗口宽度自适应（宽窗口 KPI 4 列、较窄窗口自动 2×2，长数值自动缩放字号，图表与卡片不会超出可视区域） |
| 设置 | WinUI 设置行卡片：透明效果开关（实时切换磨砂亚克力材质并保存到配置）、关闭窗口时的行为（最小化到托盘 / 退出应用）、开机自启；主题色（12 个 Windows 色块网格 + RGB 滑块自定义并实时预览保存）；`playing_now` 开关与记录门槛滑块；输入并校验保存 User Token（不回显）、设置用户名；查看配置文件/数据库/日志路径 |

> 注意：
> - GUI 与 CLI `run` 均会启动监听引擎，请勿同时运行多个实例，否则同一播放会被重复记录/上报。
> - GUI 启动后会在项目目录 `data/` 下创建/使用 `history.db` 与 `app.log`；配置文件始终为项目目录下的 `config.toml`。
> - 无控制台窗口中如果 GUI 启动失败，错误会写入 `data/gui-error.log`。

## 使用

首次使用先生成配置并写入 ListenBrainz Token（输入不回显，校验通过后保存）：

```powershell
cargo run -- set-token
```

其余命令（也可以直接运行编译后的 exe）：

| 命令 | 说明 |
|---|---|
| `run` | 启动后台监听（默认命令）。Ctrl+C 退出时会结算当前曲目 |
| `gui` | 打开图形界面（等价于运行 `listenbrainz-smtc-gui.exe`） |
| `sessions` | 列出当前所有 SMTC 会话：应用、App ID、播放状态、进度、元数据、统计开关 |
| `disable <关键字>` | 关闭某个会话的统计（按 App ID 精确匹配，或应用名关键字；写入 `config.toml`） |
| `enable <关键字>` | 重新开启某个会话的统计 |
| `set-token` | 交互输入 ListenBrainz User Token，校验通过后保存 |
| `test-token` | 校验已保存的 Token 是否有效 |
| `stats [范围]` | 统计报表；范围：`today`（默认）/ `week`（近 7 天）/ `month`（近 30 天）/ `all` |
| `recent [N]` | 最近 N 条播放记录（默认 10） |
| `help` | 帮助 |

示例：

```powershell
cargo run -- sessions
cargo run -- disable Salt
cargo run -- run
cargo run -- stats today
```

> 运行中的 `run` 进程会自动热加载 `config.toml`（约 1 秒内生效），因此 `enable / disable` 无需重启守护进程。
> 当前未做单实例限制，请勿同时运行多个 `run` 进程，否则同一播放会被重复记录。

## ListenBrainz 上报规则

与现有 `C:\AZGit\spw-listenbrainz` 插件保持一致：

| 事件 | listen_type | 说明 |
|---|---|---|
| 曲目开始播放（Playing） | `playing_now` | 不带 `listened_at`；可在配置中关闭 |
| 播放达到门槛 | `single` | `listened_at` 取曲目开始时间（Unix 秒） |

- 门槛：`min(曲长 × threshold_percent%, 240 秒)`，默认 `threshold_percent = 50`，即“播放到曲长一半或满 4 分钟，取较早者”；曲长未知时按 4 分钟。
- 上报字段：`track_metadata.artist_name / track_name / release_name`，
  `additional_info.duration`（秒）、`media_player`（来源应用显示名）、
  `submission_client = windows-listenbrainz-smtc`、`submission_client_version`。
- 失败重试：outbox 持久化队列，退避间隔 5s → 15s → 60s → 300s → 900s（封顶 15 分钟）；
  `playing_now` 超过 5 分钟未发出直接丢弃；HTTP 401/403 暂停本轮并提示检查 Token。
- Token 通过 `GET /1/validate-token` 校验；注意 ListenBrainz 对无效 Token 也可能返回 HTTP 200，因此以响应 JSON 的 `valid` 字段为准。

## 本地统计口径

- **聆听时长**：仅累计 `Playing` 状态下的墙钟时间（每次轮询增量上限 2 秒，避免系统休眠/卡顿多算），暂停不计时。
- **有效播放**：`listened_ms >= threshold_ms`（与 ListenBrainz 门槛一致）。
- **跳过**：曲目结算时聆听时长未达门槛（`skipped = 1`），不计入有效播放次数，但保留记录可供 `recent` 查看。
- **一段播放的结束**：切歌、播放器进入 `Stopped/Closed`、会话从 SMTC 消失、被 `disable` 关闭统计、进程正常退出；
  暂停不会结束当前段，恢复后继续累计。
- **重播/循环**：同一曲目进度从后段（达到门槛或曲长 80% 以后）大幅回跳 ≥3 秒时，结算旧段并开始新的一段播放。
- **有效元数据**：标题与艺人必须同时非空；浏览器视频/无元数据会话不统计。
- **会话标识**：优先使用 `SourceAppUserModelId`（AUMID）；同一 AUMID 多会话时追加 `#2`、`#3` 区分。

## 配置与数据文件（均在项目目录内）

```text
windows-listenbrainz-smtc/
├── config.toml              # 配置（已 gitignore，含 Token 请勿外传）
├── data/
│   ├── history.db           # SQLite：plays + outbox（WAL 模式）
│   └── app.log              # 运行日志
├── Cargo.toml / Cargo.lock
└── src/
```

`config.toml` 字段：

| 字段 | 默认值 | 说明 |
|---|---|---|
| `token` | `""` | ListenBrainz User Token（用 `set-token` 交互写入） |
| `playing_now` | `true` | 曲目开始时是否上报正在播放 |
| `threshold_percent` | `50.0` | 记录门槛百分比（1–100），与 240 秒取较早者 |
| `disabled_apps` | `[]` | 关闭统计的会话（App ID/AUMID），由 `disable` / `enable` 或 GUI 会话开关维护 |
| `username` | `""` | ListenBrainz 用户名，用于 GUI 的 ListenBrainz 页面查看公开统计 |
| `close_action` | `"minimize_to_tray"` | 关闭主窗口时的行为：`minimize_to_tray`（最小化到托盘，继续后台统计）或 `quit`（直接退出应用） |
| `accent_color` | `"#34D399"` | 界面强调色（`#RRGGBB`），可在设置页选择预设或自定义 RGB |
| `transparency` | `true` | 是否开启透明效果（Windows 11 磨砂亚克力 Acrylic 背景 + 半透明卡片；顶部标题栏、侧栏与内容区共用背景融为一体），可在设置页实时开关 |

SQLite 表：

- `plays`：`app_id, app_name, title, artist, album, album_artist, genres, duration_ms, started_at, ended_at, listened_ms, threshold_ms, skipped, scrobbled, scrobble_at`
- `outbox`：`listen_type, payload_json, created_at, attempts, next_attempt_at, last_error`
- `lb_cache`：`username, range, fetched_at, payload_json`（ListenBrainz 公开统计本地缓存，按用户名+范围覆盖）

守护进程启动时会自动清理上次异常退出遗留的未结算记录（按已记录的 `listened_ms` 结算）。

## 目录结构

```text
src/
├── main.rs               # CLI 入口（run / gui / sessions / enable / disable / set-token / test-token / stats / recent）
├── bin/listenbrainz-smtc-gui.rs  # GUI 可执行文件入口（无控制台窗口）
├── gui.rs                # eframe/egui 桌面界面（总览/播放记录/会话管理/上报队列/ListenBrainz/设置）、系统托盘
├── autostart.rs          # 开机自启（HKCU\Software\Microsoft\Windows\CurrentVersion\Run）
├── engine.rs             # 后台引擎：STA SMTC 监听线程 + outbox 上报线程 + 共享状态
├── lib.rs                # 库导出（CLI 与 GUI 共用）
├── smtc.rs               # SMTC 监听：STA 消息泵、全会话轮询、事件置脏、元数据缓存、专辑封面与应用图标提取
├── tracker.rs            # 播放状态机：门槛 / 暂停 / 切歌 / 重播 / 跳过 / 落库 / 入队
├── store.rs              # SQLite 持久化：plays + outbox + lb_cache 及 GUI 查询
├── listenbrainz.rs       # HTTP 客户端（ureq）：上报、Token 校验、公开统计
├── config.rs             # config.toml 读写与门槛计算
├── stats.rs              # 统计查询与终端报表
├── log.rs / util.rs      # 日志与时间/时长格式化
```

## 已知限制 / 后续可扩展

- 暂无本地网页面板或 CSV 导出；GUI 与 CLI 尚未做单实例互斥；开机自启仅写入当前用户（无需管理员权限），启动命令为当前运行的可执行文件路径；
- SMTC 不提供 MusicBrainz ID，上报不含 MBID；多艺人沿用播放器给出的字符串；
- 专辑封面取自 SMTC 缩略图，应用图标取自打包应用 Logo 或正在运行进程的 exe 图标资源；若播放器不提供缩略图或无法解析图标，界面回退为渐变封面/首字母色块；
- ListenBrainz 小账号（≤5000 条记录）实时统计依赖 `/1/user/{user}/listens`，大账号使用官方 stats 接口；官方统计本身存在一定更新延迟，均以界面标注的获取时间为准；曲风、年代与艺人来源地区来自 ListenBrainz 的 MusicBrainz 汇总缓存，更新可能略晚于原始收听记录；专辑拼贴使用本地渐变色块占位，不加载远程封面（coverartarchive 会重定向到 archive.org，本机访问易超时）；
- 浏览器（如 Edge/Chrome）若 SMTC 元数据缺少艺人，会被视为无元数据而不统计，可用 `sessions` 确认后 `disable` 或在 GUI 会话管理中关闭；
- 某些播放器不更新 timeline 进度（始终为 0），不影响墙钟计时，但重播检测可能依赖 `Stopped`/元数据变化。