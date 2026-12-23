# 抖音关注清理助手

**douyin-follow-cleaner** — 一键扫描你的抖音关注列表，找出其中**超过 N 天（默认 60 天）没有更新**的账号，导出清单，并可选地**批量取关**。

Rust + 系统 WebView2 原生桌面应用 · 约 1 MB · 免安装 · 数据不出本机。  

## 为什么有这个项目

抖音 App 自带的「关注」批量管理，只能筛选**超过 180 天未更新**的账号，而且列表**不能完整显示**（会出现遗漏）。

对于关注数已经达到 1 万、无法再关注新账号的用户来说，清理长期未更新的账号是腾出关注名额的有效途径。  
所以有了这个项目：把筛选阈值降到默认 60 天，完整拉取全部关注列表并逐个检查，支持导出清单，也支持在验证后批量取关。  

![主页](docs/ui-main.png)

---

## ⚠️ 免责声明（请先阅读）

- 本项目仅供**个人学习与自用**，用于整理自己的关注列表。
- 自动化访问抖音**可能违反其用户协议**，也可能触发风控（临时限制接口、要求验证码等）。**使用风险由使用者自行承担。**
- 请**不要**高频、大规模、商业化使用，也不要用于抓取他人数据。
- **「一键取关」会用你自己录制的请求批量取消关注，属于不可逆操作。** 请务必先用 1 个账号验证效果再考虑批量；建议每轮 20~50 个、分多天进行。取关频率过高可能触发风控，风险由使用者自行承担。
- 所有数据（登录态、数据库、报告）只保存在你的电脑本地，**不会上传到任何服务器**。

如果你不能接受以上风险，请不要使用本项目。

---

## 功能

| 功能 | 说明 |
|---|---|
| 🔍 一键扫描 | 自动拉取全部关注账号，逐个判断最后更新时间 |
| ♻️ 增量扫描 | 只检查「超期未更新」和「新关注」的账号，不重复劳动 |
| ⏯️ 断点续传 | 停止后再开始是**接着走**：24 小时内已检查过的账号自动跳过，不从头重来 |
| ✅ 勾选与批量选择 | 逐行勾选 / 表头全选 / 按「距今天数」滑杆区间批量勾选 / 一键选中已开过的 |
| 🚪 批量打开主页 | 用默认浏览器逐个打开选中账号的主页，每个间隔 ≥1 秒，每 20 个暂停等你确认 |
| 🗑️ 一键取关 | 录制一次真实取关请求后即可批量取关；超期未更新与异常账号都可取关；弹窗显示进度条与预计完成时间；命中风控立即熔断，中断后可接着做 |
| 🏷️ 进度标记 | 「已开过」（本次会话）/「已取关」（持久化）标注在勾选框旁，可一键隐藏已取关 |
| 🔄 列表差异对比 | 距上次超过 24 小时会完整重读关注列表，新增按未检查、消失按已取关处理。关注数超过 1 万时接口只返回前 1 万，此时以**实际取到的列表**为准，不因数量对不上而跳过 |
| 🎚️ 超期阈值可调 | 设置页用滑杆在 30 / 60 / 90 / 180 / 360 天之间切换，也可填任意值；主页统计与列表实时跟着变，不用重新扫描 |
| 😴 预防性休息 | 每处理 N 个账号主动暂停，尽量不触发风控 |
| 📄 导出报告 | 导出 CSV 表格 + 一键查看可视化 HTML 报告 |
| 🔒 全程本地 | 复用系统已装的 Edge 内核，后台无窗口运行，不下载额外浏览器 |

---

## 界面预览

界面只有两个页面：**主页**（概览 + 扫描进度 + 结果清单，合一页）和**设置**。

| 主页 · 结果清单 | 异常账号 |
|---|---|
| ![主页结果](docs/ui-main-results.png) | ![异常](docs/ui-errors.png) |

| 设置页 |
|---|
| ![设置](docs/ui-settings.png) |

**取关相关：**

| 取关入口与选中状态 | 勾选 + 已开过 / 已取关标记 |
|---|---|
| ![取关](docs/unfollow-bar.png) | ![标记](docs/marks.png) |

| 按距今天数滑杆批量勾选 · 运行日志栏（可折叠） |
|---|
| ![滑杆与日志](docs/layout-log-panel.png) |

---

## 环境要求

- **Windows 10 / 11**
- **Microsoft Edge WebView2 运行时** —— Win11 与较新的 Win10 已内置；老系统可从[微软官网](https://developer.microsoft.com/microsoft-edge/webview2/)免费安装
- 运行时**不需要**装 Rust / Node / Python 等任何东西

---

## 快速开始

### 方式一：直接下载（最省事）

到 [Releases](../../releases/latest) 下载最新的 `douyin-follow-cleaner-*-win64.zip`（挑版本号最大的那个），解压后得到三个文件：

```
douyin-follow-cleaner.exe
WebView2Loader.dll
config.example.json
```

双击 `douyin-follow-cleaner.exe` 即可，无需安装。

> **`WebView2Loader.dll` 必须与 exe 放在同一目录**，否则会提示缺少 DLL。
> 想改默认配置的话，把 `config.example.json` 复制一份改名为 `config.json`，放同目录。

### 方式二：自己编译

```bat
build.bat
```

脚本会自动检查工具链、编译、并把 `WebView2Loader.dll` 复制到产物旁边。首次编译约 10 分钟。

产物在 `target\release\`：

| 文件 | 大小 |
|---|---|
| `douyin-follow-cleaner.exe` | 约 1.0 MB |
| `WebView2Loader.dll` | 160 KB |

<details>
<summary>手动编译 / 环境准备</summary>

需要 **Rust（GNU 目标）**，无需 Visual Studio：

```bash
rustup toolchain install stable-x86_64-pc-windows-gnu
```

GNU 目标编译 `windows` crate 需要 **binutils**（提供 `dlltool` / `as`）。从 [MSYS2 仓库](https://repo.msys2.org/mingw/mingw64/) 下载 `mingw-w64-x86_64-binutils-*.zst`，解压后把 `mingw64\bin` 里的内容放到 `%USERPROFILE%\.rustup\binutils`。

然后：

```bash
cargo build --release
```

</details>

### 首次使用

1. 双击 `douyin-follow-cleaner.exe`
2. 点界面右上角**「登录抖音」**，用抖音 App 扫码
3. 回到主页点**「开始扫描」**
4. 扫描完成后切到「超期未更新」，就是你要的清单

> 登录态会保存在 exe 同级的 `data/profile/`，之后不用重复扫码。

---

## 扫描速度

在「设置」页可以切换速度档，**默认「标准」**：

| 档位 | 小批次暂停 | 预防性休息 | 请求间隔 | 风险 |
|---|---|---|---|---|
| 保守 | 每 20~40 个停 8~15 秒 | 每 300~500 个停 25~40 分钟 | 1500~2800ms | 最低 |
| **标准（默认）** | 每 40~70 个停 5~10 秒 | 每 600~900 个停 15~25 分钟 | 900~1500ms | 中 |
| 快速 | 每 80~150 个停 2~5 秒 | 每 1200~1800 个停 10~20 分钟 | 300~600ms | **高** |

> 实测抖音大约每 1000~1500 次请求会触发一次接口级风控。命中后程序会重试 **3 次、每次等 30 分钟**，仍失败才停止本轮（进度已保存，可稍后继续）。
> **风控自适应休息**：未触发过风控时按档位的「预防性休息」间隔（每 N 个账号）主动休息；一旦触发过风控，程序会记录「上次主动休息后隔了多少个账号被风控」，向下取整到 500 的倍数（500 / 1000 / 1500 …，最小 500），把之后的主动休息间隔收紧到该值（与速度档最小间隔取更小值）并提前休息，同时把学到的间隔持久化到 `app-settings.json` 的 `riskEvery`，下次启动仍然生效。例如上次休息后约 1370 个账号被风控 → 以后每 1000 个账号就主动休息一次。
> 关注列表改为**滚动关注页、由页面自己发带 `a_bogus` 签名的请求**，程序拦截每一页请求并按 **6.5~9.5 秒/页**放行；断点续拉时，前面的分页用本地缓存直接回给页面（不消耗抖音额度），页面直接跳到上次进度。被限流固定等 **30 分钟**重试，最多 3 次；仍失败就停止并保留断点（12 小时内再点扫描会从中断处继续）。出现滑块/安全验证时会弹出提示，并打开可见浏览器窗口让你手动完成验证。
> 全量扫描 9000+ 账号预计需要数小时，可以挂着过夜跑。

---

## 输出文件

所有文件保存在数据目录（exe 同级的 `data/`）：

| 文件 | 内容 |
|---|---|
| `douyin_accounts.db` | SQLite 数据库，主数据源 |
| `report.html` | 可视化报告（界面「完整报告」可打开） |
| `stale_accounts.csv` | 超期未更新账号：账号名 / 账号ID / 账号URL / 最后更新日期 / 距今天数 / 作品数 |
| `error_accounts.csv` | 异常账号（无作品、私密、接口异常等） |
| `all_accounts.csv` | 全部账号 |
| `following_all.json` / `following_meta.json` | 关注列表缓存与断点续传元数据 |
| `profile/` | 浏览器登录态（**含隐私，切勿外传**） |
| `unfollow_template.json` | 录制的取关请求（**含会话指纹参数，切勿外传**） |
| `agent_token.txt` | AI Agent / 脚本调用本地接口的令牌（跨重启固定，**切勿外传**） |
| `locked.json` / `unfollow_queue.json` | 锁定账号列表 / 取关剩余队列（重启后可继续） |

数据库表结构：

```sql
CREATE TABLE accounts (
  sec_uid TEXT PRIMARY KEY,   -- 抖音安全 ID
  uid TEXT,                   -- 数字 ID
  nickname TEXT,              -- 账号名
  home_url TEXT,              -- 主页 URL
  avatar TEXT,
  aweme_count INTEGER,        -- 作品数
  last_update_ts INTEGER,     -- 最后更新时间戳
  last_update_date TEXT,      -- 最后更新日期 YYYY-MM-DD
  status TEXT,                -- active | stale | error
  note TEXT,                  -- 异常原因
  first_seen_at INTEGER,      -- 首次见到（用于识别"新关注"）
  last_checked_at INTEGER,    -- 上次检查时间（用于「停止后继续」跳过已检查的）
  unfollowed_at INTEGER       -- 已取关时间（NULL 表示未取关）
);
```

用 SQL 直接查：

```bash
sqlite3 data/douyin_accounts.db \
  "SELECT nickname, uid, last_update_date,
          (strftime('%s','now')-last_update_ts)/86400 AS days
   FROM accounts
   WHERE last_update_ts IS NOT NULL
     AND (strftime('%s','now')-last_update_ts)/86400 > 60
   ORDER BY days DESC;"
```

---

## 命令行参数

```bash
douyin-follow-cleaner.exe --port=8799     # 指定界面端口（被占用时会自动往后找）
douyin-follow-cleaner.exe --out=D:\data   # 指定数据目录
```

---

## AI Agent 接口

程序启动后在本机 `127.0.0.1:<端口>` 提供 HTTP 接口，AI Agent / 脚本可以直接操作整个软件（与界面用的是同一套接口）。

**鉴权**：每次启动随机生成的界面令牌只嵌在页面里，不适合脚本；另外会在数据目录生成一个**跨重启固定**的 Agent 令牌文件 `data/agent_token.txt`（首次启动自动创建）。请求时带任一令牌即可：

```bash
TOKEN=$(cat data/agent_token.txt)
curl -s http://127.0.0.1:8799/api/agent/help -H "Authorization: Bearer $TOKEN"
```

也支持 `X-Token: <token>` 请求头。`Host` 必须是 `127.0.0.1:<端口>` 或 `localhost:<端口>`（端口被占用时会自动往后找，实际端口看界面地址栏或 `app.log`）。

**接口清单**：`GET /api/agent/help` 返回机器可读的完整端点列表（含参数说明）。常用：

| 方法 | 路径 | 说明 |
|---|---|---|
| GET | `/api/agent/help` | 接口说明（端点、鉴权方式、数据目录） |
| GET | `/api/state?since=<logSeq>` | 完整状态快照：登录、扫描进度、汇总统计、设置、增量日志、取关进度与队列剩余 |
| GET | `/api/settings` / POST `/api/settings` | 读取 / 修改设置（`staleDays`、`speed`），修改即保存 |
| POST | `/api/login` | 打开扫码登录窗口（需人工扫码） |
| POST | `/api/scan/start` / `pause` / `resume` / `stop` | 扫描控制（异步任务，用 `/api/state` 查进度） |
| GET | `/api/results?type=...&q=...` | 查询账号列表（`stale/active/error/pending/unfollowed/all`） |
| GET | `/api/homepages?type=...&q=...` | 获取账号主页 URL 列表 |
| GET | `/api/export?type=...` | 导出 CSV |
| POST | `/api/lock` | 锁定/解锁账号（锁定后不会被取关） |
| POST | `/api/unfollow/capture` | 录制取关请求（需在弹出的浏览器里手动取消关注一次） |
| POST | `/api/unfollow/start` / `stop` | 取关指定账号（`targets`）或 `{"resume":true}` 继续剩余队列 |
| POST | `/api/data/clear` | 清空所有数据（`alsoLogin:true` 同时清登录态） |

> 取关属于不可逆操作。Agent 自动取关前请先用 1 个账号验证模板有效。

---

## 配置

复制 `config.example.json` 为 `config.json`，放在 exe 同级目录即可覆盖默认值。所有字段都有默认值，可以只写需要改的部分。

> 界面「设置」页已改为**改动即保存**（无「保存设置」按钮），设置同时写入 `data/app-settings.json`，下次启动自动恢复。

常用项：

| 字段 | 默认 | 说明 |
|---|---|---|
| `staleDays` | 60 | 最新作品距今超过多少天算「未更新」。设置页的滑杆改的就是这一项 |
| `speed` | `standard` | 速度档位：`conservative` / `standard` / `fast` |
| `recheckHours` | 24 | 已检查过的账号在多少小时内不重复检查（用于「停止后继续」） |
| `retry.retryWaitSec` | 1800 | 账号检查命中风控后每次重试的等待秒数 |

---

## 工作原理

1. **登录**：用系统 Edge 内核打开抖音，你扫码后把登录态存到本地 `profile/`。
2. **拉关注列表**：复用页面自身发出的请求参数（含签名），翻页取全部关注账号。
3. **逐个检查**：对每个账号请求其主页接口，取最新作品时间，判断是否超过阈值。
4. **入库 + 出报告**：结果写入 SQLite，同时生成 CSV 与 HTML 报告。

### 几个实测经验（已内置在代码里）

- 关注列表接口自己拼 URL 直连会 504（缺页面生成的 `a_bogus` 签名），所以改为**滚动关注页，让页面自己发请求**，程序用 CDP 拦截请求并控制放行节奏。
- 页面单页请求约 3 秒超时，重试同一页时程序直接用已取到的响应体本地应答，不会重复请求抖音。
- 列表接口的限流恢复慢，命中后固定等 **30 分钟**重试（最多 3 次）；每页间隔 6.5~9.5 秒。仍失败就停下保留断点（12 小时内有效）。
- 风控是按请求数累积的，所以关注列表的翻页节奏故意放慢，账号检查阶段按「扫描速度」档位主动休息。
- 断点续拉时本地补进度，每页只回 1 条占位条目、`offset` 每次最多推进 200：直接把几千条缓存条目塞给页面会让渲染进程涨到 2GB+，占位跳转让页面快速落到上次进度且内存低得多。
- 关注列表接口每页固定返回 20 条（实测把请求里的 `count` 改成 50，服务端仍按 20 条返回、`offset` 只 +20），想更快只能缩短间隔，而间隔太短会被限流（约 110~170 页后返回 502），所以节奏定在 6.5~9.5 秒/页。
- 账号检查（作品接口）实测在约 55 次/分钟时，250~700 个账号就会触发风控，所以「标准」档把单次间隔拉到 0.9~1.5 秒、每 600~900 个主动休息 15~25 分钟。
- **完全不用浏览器不可行**：登录需扫码，且关注列表 / 作品接口都强制校验页面生成的签名（纯 HTTP 客户端无法生成）。

---

## 常见问题

**Q: 卡在"等待中"不动？**
说明触发了风控，或正在等待你手动完成验证。按界面提示处理即可；被限流时程序会自动重试（每次等 30 分钟，最多 3 次），**数据不会丢。**

**Q: 提示"尚未登录"？**
回到首页点「登录抖音」，扫码即可。

**Q: 有些账号显示"无作品/私密"？**
该账号没有公开作品、是私密账号或已注销，会归入「异常账号」。

**Q: 扫描点「停止」后，再点「开始扫描」会从头来吗？**
不会。24 小时内已检查过的账号会被跳过，直接接着上次的进度走。

**Q: 「一键取关」安全吗？会不会取关错人？**
取关用的是**你自己录制的那次真实请求**，只把目标账号 ID 换掉，其余参数原样重放。请务必**先用 1 个账号验证**再批量。命中风控会立即熔断停止。抖音改版或长时间未用后录制可能失效，到「设置」页重新录制即可。

**Q: 取关到一半停了，要重新勾选吗？**
不用。停止后按钮会变成「继续取关剩余 N 个」，点它只做没做完的那部分，不会重复取关已完成的。

**Q: 双击没反应 / 提示缺少 DLL？**
`WebView2Loader.dll` 必须和 exe 放在同一目录。若仍不行，安装 [WebView2 运行时](https://developer.microsoft.com/microsoft-edge/webview2/)。

**Q: 界面能换语言吗？**
目前仅中文。欢迎提交 PR 增加多语言。

---

## 项目结构

```
douyin-follow-cleaner/
├── Cargo.toml
├── build.bat            一键构建（编译 + 复制 DLL）
├── assets/
│   └── app.html         整个界面（编译进二进制）
├── src/
│   ├── main.rs          入口：组装各层、建窗口、退出清理
│   ├── base/            L0 基础层（零业务依赖）
│   │   ├── util.rs      时间/本地时区、CSPRNG 随机数、URL 编解码、锁、原子写文件
│   │   └── config.rs    配置、速度档位、相对路径解析（基于 exe 目录）、数值范围校验
│   ├── infra/           L1 基础设施层（外部系统封装）
│   │   ├── db.rs        SQLite（动态加载系统 winsqlite3.dll）
│   │   └── cdp.rs       极简 CDP 客户端与浏览器进程管理
│   ├── domain/          L2 业务领域层（抖音站点能力，不感知应用状态与 HTTP）
│   │   └── douyin/
│   │       ├── mod.rs       会话、登录、作品时间查询
│   │       ├── follow.rs    关注列表请求闸门、断点占位跳转、滚动脚本
│   │       └── unfollow.rs  取关模板录制/保存/校验/重放
│   └── app/             L3 应用层（状态、编排、对外接口）
│       ├── state.rs     共享状态、进度、增量日志、锁定列表、取关队列持久化
│       ├── scanner.rs   扫描流程（增量 / 续传 / 限速 / 暂停停止）
│       ├── unfollow.rs  取关任务执行与 ETA
│       ├── report.rs    CSV（防公式注入）/ HTML 报告
│       └── server.rs    本地 HTTP 路由、来源校验、静态页面托管
├── docs/                截图与文档
└── config.example.json
```

**依赖方向**：`main → app → domain → infra → base`，单向无环；各层之间只通过公开函数/类型交互，`report` 不再依赖 `AppState`，`domain` 不再依赖 `state`/`server`。

---

## 架构说明

| 环节 | 做法 | 省掉了什么 |
|---|---|---|
| 界面渲染 | 用**系统自带的 WebView2**（Win10/11 内置 Edge 内核） | 不捆绑 Chromium（-150MB） |
| 后端运行时 | 用 **Rust** 编译成原生机器码 | 不捆绑 Node / Python 运行时（-80MB） |
| 数据库 | 调用系统自带的 `winsqlite3.dll` | 不捆绑 SQLite 源码 |
| 浏览器自动化 | 自己实现**原生 CDP 客户端** | 不需要 Playwright / Puppeteer |
| 界面与后端通信 | 本地 HTTP（127.0.0.1，随机端口 + 令牌鉴权 + Host/Origin 校验） | 不需要额外 IPC 抽象层 |

> 通信走本地 HTTP 而不是 WebView2 原生 IPC，是为了让界面 HTML 能被浏览器直接打开调试，
> 接口也能用 `curl` 直接测。只绑 `127.0.0.1`，端口被占用会自动往后找。

### 安全与稳定性约束（已内置）

- **本地接口来源校验**：`Host` 必须是 `127.0.0.1:<端口>` 或 `localhost:<端口>`，非 GET 请求若带 `Origin` 必须是本页面自身，防 DNS Rebinding / 跨站调用；`/api/*` 另需令牌（界面令牌每次启动随机，Agent 令牌保存在 `data/agent_token.txt` 跨重启固定，系统 CSPRNG 生成），支持 `X-Token` 或 `Authorization: Bearer`。响应带 `CSP`、`X-Content-Type-Options: nosniff`、`X-Frame-Options: DENY`、`Referrer-Policy: no-referrer`。
- **导出 CSV 防公式注入**：以 `= + - @` 等开头的单元格前加 `'`，再按 CSV 规则加引号。
- **取关目标校验**：缺 `secUid`（或模板按 `user_id` 时缺 `uid`）的目标直接拒绝，避免把录制时的示例账号原样发出去。
- **任务互斥**：登录 / 扫描 / 取关 / 录制同一时间只允许一个；点「停止」只等线程真正退出再复位状态，不会出现两个扫描抢同一个浏览器。
- **浏览器清理**：按精确端口（netstat 字段解析，先确认是 DevTools 端口）和精确 `--user-data-dir=` 匹配，只杀本应用启动的浏览器进程。
- **持久化**：锁定列表、取关剩余队列、设置都用「临时文件 + 改名」原子写入，关闭页面或重启程序后仍可「继续取关剩余 N 个」。
- **配置与路径**：`--out=` 和 `config.json` 里的相对路径都基于 exe 所在目录解析；端口、阈值、重试次数等越界值会被钳制到安全范围。
- **时间**：日志与「最后更新日期」统一使用本地时区。

---

## 排障

### 窗口打开后一片空白

1. 看 exe 同级的 `data/app.log`，是否有 `[HTTP] GET /` 记录：
   - **有** → 页面已加载，问题在前端，按 F12 看控制台
   - **没有** → WebView2 或端口问题，检查是否装了运行时
2. 如果日志里写「端口 xxx 被占用，已自动改用 yyy」是正常的，程序会自己换端口。

### 想调试前端

设环境变量 `DYC_DEBUG_PORT` 打开 DevTools 调试端口：

```bat
set DYC_DEBUG_PORT=9333
douyin-follow-cleaner.exe
```

然后用 Playwright 等工具连接 `http://127.0.0.1:9333`。

---

## License

[MIT](LICENSE)
