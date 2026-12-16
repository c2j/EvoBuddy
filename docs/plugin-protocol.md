# 外部插件协议规范（进程外插件）

外部插件与 EvoBuddy 之间**只有两个契约**：`plugin.json` 清单与本文的 stdio NDJSON 协议。
`eb-api` 是宿主内部契约（path-only、未发布），**外部插件不得依赖**——参考实例的
`Cargo.toml` 只有 `serde_json` 一个依赖，即为验收口径。

实现位置：清单与发现 `crates/plugins/eb-plugin-ext-loader/src/manifest.rs`，进程协议
`.../src/runtime.rs`，页面侧 HTTP/SSE/桥接 `crates/eb/src/plugin_web_server.rs`。

---

## 1. `plugin.json` 清单

```json
{
  "schema_version": 1,
  "id": "hello-workbench",
  "version": "0.1.0",
  "nav": { "glyph": "◈", "label": "Hello台", "badge": "EXT" },
  "workbench": {
    "layout_mode": "takeover_main",
    "allow_chat_drawer": true,
    "web_dir": "web-dist",
    "entry_html": "index.html"
  },
  "backend": {
    "command": "bin/evobuddy-ext-workbench-example",
    "args": ["--stdio"],
    "activation": "on_open"
  }
}
```

| 字段 | 必填 | 规则 |
| :-- | :-- | :-- |
| `schema_version` | 是 | 目前只接受 `1` |
| `id` | 是 | 1–64 字符，`[A-Za-z0-9_-]`，首字符必须字母数字；不得等于内置路由名（`Assistant`/`Scheduled`/`Library`/`Plugins`，大小写不敏感）；同 id 只取第一个发现者 |
| `version` | 否 | 缺省 `0.0.0`，仅展示用，宿主不做版本协商 |
| `nav.glyph` / `nav.label` / `nav.badge` | 否 | 导航行三字段，缺省空串 |
| `workbench` | 二选一 | 有则必须是对象；`web_dir` 必填且必须 canonicalize 后仍位于插件根内且是目录；`entry_html` 缺省 `index.html`，不得含 `/`、`\`、`..`；`layout_mode` 只认 `split_right`，其余（含缺省）为 `takeover_main`；`allow_chat_drawer` 缺省 `false` |
| `backend` | 二选一 | 有则必须是对象；`command` 必填、必须 canonicalize 后位于插件根内且是文件；`args` 字符串数组；`activation` 目前只有 `on_open`（缺省同） |

`workbench` 与 `backend` 至少要有一个，否则清单无效。**导航行来自清单本身**，与后端进程
能否启动无关：后端损坏时导航项仍在、前端仍可渲染，只有 `rpc.invoke` 才会报错。

### 发现

* `~/.evobuddy/plugins`（release 与 debug 都生效）；每个条目既可以是插件根本身（含
  `plugin.json`），也可以是若干插件根的容器目录。
* `EVOBUDDY_PLUGIN_DIRS`（`std::env::split_paths` 语义）**仅 debug 构建启用**：
  release 下环境变量可控的插件目录会成为提权面，因此完全不读取。
* 启动挂载时扫描一次；此后由 Settings → Plugins 页的**重新扫描**再扫（§2.7）。禁用状态持久
  在 `~/.evobuddy/plugin-state.json`，插件目录本身不受启停影响。

---

## 2. 进程协议：stdio NDJSON + JSON-RPC 2.0

宿主以子进程方式拉起 `backend.command`，stdin/stdout 各承载一个
NDJSON 流：**一行一帧，UTF-8，单帧上限 8 MiB**（`MAX_FRAME`；换行符是分隔符，不计入帧长，
因此恰好 8 MiB 的帧合法、8 MiB+1 非法）。上限约束的是**读取**而非读完之后的检查：宿主每帧最多
保留 `MAX_FRAME + 1` 字节，无换行的畸形流不会把宿主堆吃穿，随即判定协议破损并置
`Dead`（stdout 上的非 JSON 噪声行被忽略，不致命；末尾没有换行的残帧按一条普通帧交给 JSON
解析）。大载荷不内联，走 §2.5 的 file-ref，因此帧本身远小于上限。stderr
由独立线程异步排空并追加到 `~/.evobuddy/logs/plugin-<id>.log`，插件可以放心往 stderr 打日志；
排空按**字节**进行，无效 UTF-8 以 lossy 形式入日志后继续读，绝不因解码失败而停住抽水线程。

子进程的**工作目录是插件根**（`SidecarSpec.cwd` 由 loader 传入，与 `backend.command` 的
相对语义一致），环境变量继承宿主（`env` 目前为空）。后端因此可以用相对路径定位自身资源；
需要写入的数据请放 `system.init` 的 `data_dir`，不要写插件根（升级会被覆盖）。
**唯一已知的例外**是 Step 2.4 的 EvoQA 试点把导出批次写进 `workbench.web_dir/exports/`，
为的是让页面用既有的 token 静态路由直接下载；代价写在 §3.5，不要照抄成通用做法。

请求 id 由宿主自增、**多路复用**：并发 RPC 各持独立 id 与等待者，慢请求不会阻塞其他请求；
写端由**专职写线程**（`evobuddy-plugin-write-<id>`）串行化，调用方只把帧放进一个
**有界队列（8 帧）**并最多等 500 ms，队列满即返回 `plugin stdin is backed up` 而**不是**阻塞在
管道上——一个不再读 stdin 的插件因此只能拖慢自己，无法占住 transport 锁，也就无法阻止 §2.1 承诺的
`killpg`。写失败（EPIPE/子进程已亡）同样把插件判为 `Dead`。进程组独立（`setpgid`），Linux 额外
`PR_SET_PDEATHSIG`（宿主侧 `setpgid(pid,pid)` 兜住 fork↔prctl 竞态；fork 统一发生在一条长命
`evobuddy-spawner` 线程上，因为 `PR_SET_PDEATHSIG` 绑定的是**调用 clone 的线程**而非进程）、
Windows 用 Job Object，宿主退出时整组回收。

### 2.1 宿主 → 插件

| 方法 | params | 预算 | 语义 |
| :-- | :-- | :-- | :-- |
| `system.init` | `{data_dir, spool_dir, inline_limit, host_version, protocol_version, capabilities}` | 15s | 握手。`data_dir` = `~/.evobuddy/plugin-data/<id>`（已创建）；`spool_dir` = `<data_dir>/spool`（已创建）；`inline_limit` = `1048576`；`capabilities` = `["rpc.invoke","event.emit","host.action","file.ref"]`（页面 SSE 由宿主无条件提供，不作为协商项，见 §2.6） |
| `rpc.invoke` | `{cmd, args}` | 60s | 页面经 `POST /rpc` 触发的业务调用；`args` 超过 `inline_limit` 时改走 file-ref（§2.5） |
| `system.shutdown` | — | 2s 宽限 | 礼貌关闭；超时则 `killpg(SIGKILL)` |

`system.init` 的 result 里 `supported_protocol` 与宿主版本（当前 `1`）不一致时，宿主**不判死**，
而是降级为基线能力继续运行；协商规则见 §2.6。

### 2.2 插件 → 宿主

| 帧 | 形状 | 语义 |
| :-- | :-- | :-- |
| 响应 | `{"jsonrpc":"2.0","id":N,"result":{…}}` 或 `{"…","error":{"code","message"}}` | 与请求 id 对应；`error.code/message` 原样透传给页面 |
| `event.emit` | `{"jsonrpc":"2.0","method":"event.emit","params":{"topic","payload"}}` | 通知（无 id），宿主转发为该插件的 SSE 事件 |
| `host.action` | `{"jsonrpc":"2.0","method":"host.action","params":{"type", …}}` | 宿主只认 §2.6 列出的两个 `type`；未知或形状不对的会回一条 `plugin.action_rejected` 事件（**不静默丢弃**），降级时整条动作被拒 |

### 2.3 生命周期

`Stopped → Starting → Ready | Degraded(原因) → Dead(原因)`。`activation: "on_open"`：选中工作台路由时宿主
调用 `warm()` 异步拉起并握手；即便没有 warm，第一次 `rpc.invoke` 也会 `ensure_started()`
兜底自启。`Ready` 与 `Degraded` 都可正常调用，只是能力集不同（§2.6）。进程退出后相位转
`Dead`，后续 invoke 立即失败。宿主退出时对所有运行时 `shutdown_all()`。

“进程退出”有两条独立的检测路径。**快路径**是 `read_loop` 读到 stdout EOF；**慢路径**是每个在册插件
一条 500 ms 的存活轮询，它问的是进程而不是管道（`ProcessSupervisor::poll_managed`，§5）。后者专为
「后端 fork 出一个继承了自己 stdout 的子进程，随后自身退出」这种 EOF 永不到达的情形：在此之前，
宿主会一直把 `Ready` 挂在一个死进程上，每次调用都要等满 60 s RPC 超时，插件页的徽标仍写着「就绪」
（正确读数是 `Dead` → 「已退出」，§2.7 的徽标表）。轮询到退出时 supervisor 顺手 `waitpid` 回收并把
条目从在册表里摘掉，因此自杀的后端既不留僵尸，也不再算在册进程；宿主答不上来（`None`，契约的默认
实现）时轮询者**不**据此判定死亡，而是结束这条轮询线程。

### 2.4 错误码

| code | 来源 | 含义 |
| :-- | :-- | :-- |
| `-32700 / -32600 / -32601 / -32602 / -32603` | 插件 | 标准 JSON-RPC；插件自报的错误原样透传（例：未知 cmd 用 `-32601`） |
| `-32000` | 宿主 | 启动失败、握手/调用超时、相位为 `Dead`、帧超限或协议破损、**file-ref 不可用或未被授予**（§2.5、§2.6） |
| `-32603` | 宿主 | 兜底内部错误（插件未给 code 时） |

### 2.5 大载荷 file-ref

序列化后超过 `inline_limit`（1 MiB）的成员不再内联进 NDJSON 帧，而是落盘到
`<data_dir>/spool/`，帧里只留引用对象：

```json
{ "$eb_file": { "path": "/…/.evobuddy/plugin-data/<id>/spool/1a2b-….json", "bytes": 12582912 } }
```

| 项 | 规则 |
| :-- | :-- |
| 方向 | 双向对称。宿主 → 插件**只**替换 `rpc.invoke` 的 `params.args`（`cmd` 恒内联，插件不开文件即可路由）；没有 `args` 成员的方法整体替换。插件 → 宿主可把引用放在帧内任意位置（`result`、`event.emit` 的 `payload` 等） |
| 读方校验 | 路径 canonicalize 后必须仍位于**本插件自己的** `spool_dir` 内（符号链接逃逸即拒，别的插件的 spool 不可达）；必须是普通文件；实际长度必须等于 `bytes`（半写文件直接拒绝，不解析）；单文件上限 64 MiB |
| 读一次 | 读方成功解析后立即删除该文件；校验失败的文件保留，交给 TTL 清扫 |
| 清理 | 宿主每次启动（`warm` / `ensure_started`）清扫 `spool_dir` 中 mtime 超过 10 分钟的文件；宿主自己写了却没能发出去的引用，在写帧失败时立即丢弃 |
| 失败语义 | 响应帧的引用不可用 → 该 id 的等待者收到 `-32000`（带原因）；通知帧的引用不可用 → 该通知丢弃。**两种情况都不置 `Dead`**，通道继续可用 |
| 能力位 | `capabilities` 含 `file.ref`；插件若不实现读侧，遇到引用必须回 `-32602`，不能崩溃 |
| 非安全边界 | 这是"读一次、读方删除"的传输通道：不带校验和，也不防同 uid 的其他进程往 spool 里写 |

帧因此远小于 8 MiB，**超过帧上限的载荷也能过管道**（例：12 MiB 的 `result`）。宿主内联后
原样交给页面——`POST /rpc` 的响应体不受 8 MiB 请求体上限约束；但页面发起的 `args` 仍受
请求体上限约束（§3.2），所以页面侧参数最大约 8 MiB。

### 2.6 能力协商、协议降级与 `host.action` 类型集

`system.init` 的 result 里插件可以声明两件事，宿主据此把" advertised 能力"变成**真实生效**的能力：

```json
{ "supported_protocol": 1, "capabilities": ["rpc.invoke", "event.emit", "file.ref", "host.action"] }
```

| 项 | 规则 |
| :-- | :-- |
| 版本 | 宿主只懂 `PROTOCOL_VERSION = 1`。相等 → 全集求交；不等 → **降级**（见下），不再像早期那样直接判死 |
| 求交 | 结果 = 宿主声明顺序 ∩ 插件声明，未知名字丢弃。插件**省略** `capabilities` 视为"能力协商之前的老插件"，按宿主全集处理 |
| 生效 | 交集不是装饰：`file.ref` 决定是否落盘/解析引用（§2.5），`host.action` 决定是否受理动作。宿主发出的每一帧都按当前能力集裁剪 |
| 不在表内 | 页面侧的 SSE 通道（§3）由宿主无条件提供，属于宿主行为而非插件能力，因此 `sse.events` 不在能力表里；降级后 SSE 照常工作 |
| 降级 | 相位 `Degraded(原因)`，能力裁剪为基线 `["rpc.invoke","event.emit"]`。页面照常打开、`rpc.invoke`/`event.emit` 照常工作；file-ref 与 host.action 停用 |
| 降级可见 | 宿主发一条 `plugin.degraded` 事件：`{reason, host_protocol, plugin_protocol, capabilities}`，`reason` 同时是状态徽章的文案 |
| 越界处理 | 降级插件仍发引用 → 该请求 `-32000`（含原因），**不置 `Dead`**；宿主给降级插件的 `args` 若超过帧上限，同样只失败这一条请求 |
| 重连 | 进程被杀/崩溃后 `kill_transport` 清空协商结果，下一次拉起重新握手——新进程不受旧能力集约束 |

`host.action` 的 `type` 集合（宿主侧 `HOST_ACTION_TYPES`）：

| type | 必填成员 | 宿主行为 |
| :-- | :-- | :-- |
| `draft_chat_prompt` | `prompt`（非空字符串） | 入队 `PENDING_DRAFTS`，与页面 `/action` 同一个队列，GTK 主线程排空后预填对话助手 |
| `open_eb_action` | `uri`（以 `eb-action:` 开头） | 入队 `PENDING_NAV`，shell 解析 `eb-action://workbench/<id>?…` 并路由（§3.4） |

其余形状要求逐条对齐 §3.3 的桥接层：**后端动作与页面动作共用一条路由路径**，shell 无法（也
无需）区分来源。未知 `type` 或缺少必填成员时，宿主回一条
`plugin.action_rejected` 事件 `{type, reason}`，插件页面订阅它即可把自己的错误显示出来。

除插件自身 `event.emit` 外，宿主还会向该插件的 SSE 流推送这些生命周期事件：
`plugin.degraded`、`plugin.crashed`（`{reason}`）、`plugin.action_rejected`（`{type, reason}`）、
`plugin.enabled` / `plugin.disabled`（`{enabled}`）、`plugin.rescan`（`{changes}`）、
`plugin.unloaded`（`{}`）。SSE 通道由宿主提供，因此插件进程结束后事件仍然送达。

---

### 2.7 插件管理：启用/禁用、热重扫、运行中卸载

宿主侧入口是 Settings 窗口的 **Plugins** 页（账户菜单 → Settings，左侧导航 `Plugins`；不再是侧边栏导航行），每一行显示
`nav_label · id`、版本、插件根、相位徽标与协商到的能力集，并给出开关与「卸载」。

| 规则 | 行为 |
| :-- | :-- |
| 状态存储 | `~/.evobuddy/plugin-state.json`：`{"schema_version":1,"disabled":["id"]}`，只记禁用项，写盘用 `tmp` + `rename` 原子替换；集合没变就不写，所以一次普通启动不会创建或改动它 |
| 读不到状态文件 | 视为全部启用，并把原因显示在页面上（`state_error()`）；状态文件的问题绝不隐藏用户的插件 |
| 禁用 | 先 `system.shutdown`（2s 宽限后 `killpg`）再落盘；导航项隐藏、页面 404、`rpc.invoke` 回 `-32000 插件 'id' 已被禁用`，后端不再被拉起 |
| 启用 | 撤销以上封锁，进程仍是惰性的：下一次 `warm`/`invoke` 才起，并重新走 `system.init` 握手 |
| 重新扫描 | 新 id 登记；`root` 或 `version` 变了的插件先关旧进程再换新运行时；磁盘上消失的 id 直接卸载。同名同版本的插件不动，静态资源改动由页面刷新自然生效 |
| 卸载 | 从登记表移除并回收子进程，**磁盘目录保留**；之后的重新扫描会重新登记它。被卸载插件的禁用记录一并清掉，不留残开关 |
| 相位徽标 | `未运行 / 启动中 / 就绪 / 降级 / 已退出`，降级与退出把 `Phase` 里的原因挂在 tooltip 上；页面可见时每秒比对一次运行时快照，相位真的变了才重绘——进程自己起来或崩掉，徽标不会停在“上一次点击的样子” |

对应的 loader 出口：`list()`、`enable(id)`、`disable(id)`、`rescan()`、`unload(id)`、
`is_enabled(id)`、`nav_specs()`、`workbench_specs()`、`state_error()`。

**Step 1 的边界**（真机验收时请注意）：

* 启停与卸载对**已在侧边栏出现的插件**是完全动态的（隐藏/恢复行、断进程、拒调用），
  不需要重启宿主。
* ~~反过来，一个在**启动时就处于禁用**的插件没有侧边栏行可隐藏~~ —— Step 2 起这条不再成立：
  拨到开的那一刻 `reconcile_plugins` 会给它补上行与面板，见下。
* ~~重新扫描新装的插件……**侧边栏入口与 workbench 面板要等下次启动**~~ —— Step 2 起
  一次重新扫描就到位。面板集合现在是运行时可读的表：`Views` 的 `workbenches` /
  `workbench_specs` / `reveals` 改成 `RefCell`，导航的 index→route 快照改成同一张
  `nav_slots` 表，`refresh` 在读取任何状态之前先按 loader 的实时注册对齐一次
  （`mount_plugin` / `unmount_plugin`）。行的**索引只增不移**：卸载只是把行藏起来（沿用
  §2.7 的隐藏策略），别的行因此照样落到原来的页面；重新挂载回到它原来那一格——
  `EB_PLUGIN_MOUNT` 的 `5-rescan-back` 断言的就是这个索引不变。
* 没有面板时 `Route::Workbench(id)` 退化到欢迎页（既有行为），所以下面这条不变。
* 禁用或卸载之后，插件页面的 `/action` 一起 404：`action_response` 与页面同源地问一次
  `resolve_web_root()`，入口没了就没有对宿主说话的资格，不存在“看不见的插件仍在
  往对话里塞草稿”。

复现上面每一条的命令（GTK 真机，非单测）：

```bash
EVOBUDDY_PLUGIN_DIRS=<插件根> EB_PLUGIN_FLOW=<截图目录> cargo run
# Step 2 新增：宿主已经在跑、插件此刻还不存在，腿自己把它装进去
EB_PLUGIN_MOUNT=<插件目录> EB_PLUGIN_SHOTS=<截图目录> cargo run
# debug 构建想把安装位置挪出 ~/.evobuddy/plugins 时，两个变量得指同一处：
EB_PLUGIN_TARGET=<临时根> EVOBUDDY_PLUGIN_DIRS=<临时根> EB_PLUGIN_MOUNT=<插件目录> cargo run
```

它依次打开 Settings → Plugins、拉起后端、关掉开关、重新扫描、打开开关、再拉起、卸载、再扫描，
最后**点开插件自己的工作台行**（`9-workbench`）——前八步都在 Settings 的 Plugins 管理页里，
不再是主窗口的 stack 路由（`route=` 恒为 `welcome`），它的 `route=` 证明不了页面宿主；只有第九步能看到 stack 子页是否变成
`workbench:<id>`。每一步打印 loader 的登记、侧边栏行的可见性、页面上的提示，以及 **`ps` 看到的宿主子
进程**，并把窗口拍进 `<截图目录>/<步骤>.png`。子进程是否回收以 `ps` 为准，而不是以
loader 自己的记账为准。第九步额外打印 `host_expected=`（Linux 上是否本该有 XEmbed 宿主）与
`helper_children=`（helper 进程是否在跑）；一个插件都没登记时打印 `plugin_absent=true` 并跳过断言，
所以干净安装那条腿也能跑。加 `EB_ASSERT=1` 时，登记了插件却没能切到工作台路由就是退出码 1。
**别用这些 PNG 判断页面有没有渲染**：它们是宿主侧的 GTK 快照，拍不到外来的 XEmbed 子窗口；
要像素证据得抓 X11 根窗口（`import -window root`）。

挂载腿的每一步打印 `row=`（侧栏行的索引）、`visible=`、`surface=`（面板是否已注册）、
`pane_shown=`、`stack=`（当前可见的 stack 子页）、`on_disk=`，外加两个**分开数**的子进程计数：
`helper_children=` 只数 `eb-preview-helper`（Linux 的 XEmbed 页面宿主，macOS 走进程内
WKWebView 所以恒为 0），`backend_children=` 只数插件自己的 stdio 后端，并把它读到的命令行原样
打在 `backend_cmds=` 里。后端不是靠二进制名认的——名字来自各插件 `plugin.json` 的
`backend.command`，写死成示例插件的名字会对任何别的插件恒报 0，而那和“后端没起来”长得一模一样。
规则用的是 loader 自己的保证：`backend.command` 一定规范化在该插件的安装根之内，所以
「argv[0] 落在某个已登记插件根目录下」才是诚实的判据（`ps` 因此带 `-ww`，否则长路径会被截断）。
把 helper 与 backend 混成一个计数会在麒麟上读出“两个 helper”的假象——多的那个其实是后端。
`pane_shown=` 是宿主自己就能报的第三态（`Views::surface_shown()` 读 `pane.surface.is_visible()`，
即“自身和所有祖先都可见”）：**挂上面板、页面装上了，都还不等于面板画出来了**。窗口的
`show_all()` 跑在挂载之前，之后新建的子树不继承任何可见性，于是 `stack=workbench:…`、
`helper_children=1`、`page=200/…` 能同时成立而画面整块全白——`3-workbench` 与流程腿第 9 步
现在都断言 `pane_shown=`，`EB_ASSERT=1` 下不成立即退出 1。
`3-workbench` 还打印 `page={status}/{字节数}`：宿主自己按工作台 URL 向本机插件服务发一次 GET
（`fetch_workbench_page`，字节数是含响应头的整条响应）。**面板挂上不等于页面装上了**——URL 里的
token 是按插件 id 派生的（§3），派生错了页面就是 404，而 `surface=`/`stack=` 与 GTK 快照都看不出来，
所以这条断言只在这里成立：非 200 或响应体里没有 `<html` 即 `EB_ASSERT` 退出 1。

挂载腿现在是**九步**：`3-workbench` 之后插入 `4-drawer-on` 与 `5-drawer-off`，走
`Views::set_chat_drawer()`——即面板上那颗聊天抽屉切换钮改的同一份状态（原本是 Chat 文本钮，
现为 ◫ 图标钮，样式沿用 `eb-icon` 幽灵态；合成点击不可靠，要证的
是点完之后的布局），然后才卸载、再扫描、清理。每一步多打印四列**分配到的像素**而不是请求值：
`pane_w=`、`surface_w=`、`drawer_w=`、`drawer_shown=`。它们不是装饰：GTK3 的
`set_size_request` 只是下限、没有 max-width，而抽屉里装的是整个会话视图，它会按自己的自然宽度
把插槽撑开、把插件挤成一条，同时 `stack=`、`surface=`、`pane_shown=` 和两个进程计数全都绿。
`4-drawer-on` 因此断言 `drawer_w>0` 且 `surface_w>=drawer_w`；`5-drawer-off` 断言的是
`drawer_shown=false`——藏起来的控件仍保留上一次的分配，`drawer_w=` 会停在一个旧值上，拿它判
“抽屉关了”是假的。

**抽屉宽度的规则**（Step 2 修）：`chat_drawer_width(pane) = min(CHAT_DRAWER_WIDTH_MAX,
pane/2 - SASH)`，抽屉最多拿面板的一半。这两个常量不是一条区间：`CHAT_DRAWER_WIDTH_MAX` 是挂载时
的上限，`CHAT_DRAWER_REST_WIDTH`（420）只是抽屉空着时的请求值——窄面板下挂载宽度会低于它，
`chat_drawer_never_takes_more_than_half_the_pane` 里钉住了这一点，免得日后再把它当最小宽度改名回去。
会话视图进抽屉时 `Composer::set_compact(true)` 把三个
pill 标签省略号化（用 `max_width_chars`，**不是** `width_chars`——后者把最小宽度一起抬上去，
抽屉反而更宽），并让 AI 提示换行。1440 窗口实测：修前 `drawer_w=1005 surface_w=154` 且腿退出 1，
修后 `drawer_w=560 surface_w=599` 且 `plugin: assertions passed (9 steps)`。
`eb-workbench-chat` / `eb-workbench-title` 此前在仓库里**没有任何 CSS 规则**，继承主题默认按钮，
所以那颗 Chat 比插件自己的标题还显眼；现在按 `button.eb-icon` 的 ghost 样式收紧成 12px 药丸，
抽屉打开时再叠一个 `eb-workbench-chat-on`（状态类由 `refresh` 依据 `drawer_owner` 上，而不是
依据点击——草稿也能自己把抽屉拉开）。

**启动路径的同类坑**（`6bf06c8` 之后一次真机点击才暴露）：`window.show_all()` 在面板构建
**之后**跑，会把启动期就登记的插件面板的空抽屉重新显示出来（`show_all` 强制显示一切，除非
`no_show_all`），于是首次点开插件时右侧是一条 ~420px 的死空白、表面只有一半；挂载腿测不到它，
因为腿走的是运行时安装路径，`mount_plugin` 在 `show_all` 后显式把抽屉藏了回去。修法：抽屉在
构建时 `hide_from_show_all`（即 `no_show_all`），`refresh` 再按 `drawer_owner` 重申一次
可见性——只有 owner 的抽屉可见，且永远不显示一条空抽屉。


---

## 3. 页面协议：capability URL + HTTP + SSE

工作台 WebView 加载 `http://127.0.0.1:{port}/t/{token}/plugins/{id}/{entry_html}`，
`token` 为**每插件一个**的 32 位十六进制（16 字节）：服务启动时随机取一个 16 字节
`server_secret`，某插件的 token = `SHA-256(server_secret ‖ plugin_id)` 的前 16 字节（`derive_token`），
按常量时间比较。**token 在路径前缀里**，
因此 Vite 多文件产物的 `./assets/*` 子资源天然带鉴权（清单侧要求 `base: "./"`）。
身份编码在 token 里意味着校验必须**先解析路径中的 `{id}` 再比对 token**：拿 A 的 token 把路径改成
`/plugins/B/…` 与改成一个乱码 token 得到同一个 404，因此探测既越不过去，也枚举不出装了哪些插件。

### 3.1 路由

| 方法 + 尾路径 | 行为 |
| :-- | :-- |
| `GET events` | SSE：`Content-Type: text/event-stream`，先写 `: ok\n\n`，之后每帧 `event: {topic}\ndata: {payload}\n\n`，15s 无帧写 `: ping\n\n` |
| `POST rpc` | 需 `Content-Type: application/json`，body `{cmd,args}`；**成功与失败都是 HTTP 200**，失败体为 `{"error":{"code","message"}}` |
| `POST action` | body `{type,…}`：`draft_chat_prompt` 入队草稿、`open_eb_action` 入队 `eb-action:` URI（宿主校验 workbench id 后切路由并发 `host.context_open`）；返回 204 |
| `GET __eb_bridge.js` | 桥接脚本（见 §3.3） |
| `GET …` | 静态资源或 SPA fallback |

状态码：`400 bad host` / `403 bad origin`、`403 cross-site`（`Sec-Fetch-Site`）、
`403 forbidden`（两种：百分号解码后含 `..`、以 `/` 开头或含 `\` 的**形状**检查，以及命中文件后
canonicalize 发现逃出 `web_dir`）、`404 not found`、`405 method not allowed`、
`413 body too large`（请求体超过 8 MiB）、`415 expected application/json`、`400 bad json` /
`missing cmd`、`500 read failed`、`503 too many connections`（带 `Retry-After: 1`）。所有响应带
`Cache-Control: no-store` 与 `X-Content-Type-Options: nosniff`。token 段先按**字节**校验
（须为 32 个 ASCII 十六进制字符），随后才做常量时间比较——非 ASCII 的路径段是 404，不会在任何
鉴权之前解析失败。插件 id 段同理：字符集不合法（§1 的 manifest 规则）与 token 不匹配都是 404，
`PluginServer::token_for` 对不合法的 id 直接返回 `None`，所以调用方构造不出服务端不认的 URL。

静态路径先百分号解码，含 `..`、以 `/` 开头或含 `\` 一律 403；命中文件后仍要 canonicalize
校验，逃逸同样返回 403。目录形式（含裸 entry URL 与结尾 `/`）先尝试该目录下的 `index.html`：
存在即按普通文件服务，**不是** SPA fallback；只有该文件不存在时才继续走 fallback。缺失资源按
扩展名区分：已知静态扩展名（js/mjs/css/map/json/图片/字体/wasm/媒体/txt/xml）返回 404，其余
（无扩展名、`.html`）走 SPA fallback 返回 `entry_html`。

### 3.2 预算

请求头 16 KiB、请求体 8 MiB、读超时 5s、**短连接 32**、**SSE 总流 32**、**每插件 SSE 2 条**。
SSE 连接在进入流池时**主动归还短连接名额**，因此长连接不会占满 32 个短连接槽；每个连接的名额由
一个 `Slot` 独占，**恰好归还一次**（写流失败不会二次归还——计数器是 `usize`，二次归还会回绕并让
服务器从此拒绝所有连接）。流池侧则有 64 帧队列上限、`try_send` 淘汰与 5s 写超时，慢客户端会被结束而不是积压，见 §4。

### 3.3 桥接层 `window.__EVOBUDDY_BRIDGE__`

宿主对任何 `text/html` 的 200 响应注入
`<script src="/t/{token}/plugins/{id}/__eb_bridge.js"></script>`：插在 `<head>` 开标签之后
（无 `<head>` 时退到 `<html>` 之后，再无则置于最前），且**文档已引用 `__eb_bridge.js` 时不重复注入**。
注入用的 token 就是该 `{id}` 自己的 token（`route()` 现场派生，不共享），否则页面加载后立刻发现
桥接子资源是自己的 404。脚本/样式响应保持字节级原样。

| 方法 | 语义 |
| :-- | :-- |
| `invoke(cmd, args)` | `POST ./rpc`，返回 `result`；`error` 成员抛成带 `code` 的 `Error` |
| `subscribe(topic, cb)` | 在**同一条** `EventSource("./events")` 上按 topic 复用监听，返回退订函数 |
| `onContextOpen(cb)` | `subscribe("host.context_open", cb)` 的语法糖 |
| `draftChatPrompt(prompt)` | `POST ./action {type:"draft_chat_prompt"}` |
| `openWorkbench(id, params)` | `POST ./action {type:"open_eb_action", uri:"eb-action://workbench/<id>?…"}` |

脚本还全局拦截 `eb-action:` 链接点击并转为 `open_eb_action`，页面自身不会跳到外部 scheme。
`./rpc`、`./events`、`./action` 之所以用相对路径，是因为文档 URL 恒为
`/t/{token}/plugins/{id}/{entry_html}`。

### 3.4 跨面板跳转与草稿注入（`eb-action:`）

| 项 | 规则 |
| :-- | :-- |
| URI 语法 | `eb-action://workbench/<id>?k=v&…`（`parse_eb_action_uri`）：`<id>` 非空且不含 `/`、`?`；query 逐对百分号解码（`+` 当空格）成字符串 map，无值的键取空串；其他 scheme 或形状不路由 |
| 目标必须已注册 | 只有当前 workbench 集合里的 id 会被切换；未注册目标直接忽略，不改路由 |
| 落地 | 切到该工作台后，宿主向**目标插件**的 SSE 流发 `host.context_open`，payload 就是解码后的 query map；页面用 `bridge.onContextOpen` 接收 |
| 来源等价 | 页面 `/action`（`openWorkbench`、被拦截的 `eb-action:` 链接）与后端 `host.action` 帧入**同一个** `PENDING_NAV` 队列，shell 无法区分来源；入队前还有形状约束：非 `eb-action:` 前缀在 loader 侧即拒（§2.6），空串或超过 4096 字节不入队 |
| 线程边界 | Web/插件线程只负责入队并唤醒主循环（notifier 里的 idle hop 自带去重）；路由切换与 `host.context_open` 的 emit 都发生在 GTK 主线程 |
| 反方向 | 对话回答里的 `eb-action:` URI 由 shell 交给同一个 `route_eb_action_uri`，因此"聊天 → 工作台"与"工作台 → 工作台"共用一条路径 |
| 草稿队列 | `draft_chat_prompt` 入 `PENDING_DRAFTS`，主线程排空后拼接填入对话输入框——**只预填、不发送**，同时请求刷新以展开抽屉；`DRAFTS_PENDING` 这个独立信号保证"该不该展开抽屉"的判断不会被排空动作先一步吃掉 |

### 3.5 导出落点：`web_dir/exports` 这条试点约定（Step 2.4）

协议里**没有**"页面下载插件产出的文件"这条通道：静态服务只解析 `workbench.web_dir`（§3.1），
`data_dir` 与 `spool_dir` 都没有任何 HTTP 路由；file-ref（§2.5）也只是 RPC 帧里的引用，换不成字节。
EvoQA 试点要在页面里点一下就拿到一份标准 Git/Gerrit 仓库结构的导出，而 Step 2.4 明确不改宿主，
于是约定：**后端把批次写进 `<插件根>/web-dist/exports/export-<ts>-<asset>/`，RPC 结果里返回相对 URL，
页面按相对路径下载**——用的就是 §3.1 那条带 token 的静态路由。

这是取舍，不是推荐做法，三条代价都得知道：

| 代价 | 说明 |
| :-- | :-- |
| 违反 §2 的写入纪律 | 导出写在插件根里，插件升级/重装会覆盖它，历史批次不保证还在。真正该放的地方是 `data_dir`。 |
| 扩大读取面 | `web_dir` 整棵子树（含点文件）对**任何持有该插件 token 的页面**可读（§4）。导出内容因此从"本机用户的数据文件"变成"该插件页面可枚举的资源"。目录列表没有开，但文件名带时间戳，而同一次 RPC 结果里就有这些名字。 |
| 打包纪律 | 安装包里的 `web-dist/exports` 必须是空的，否则上一轮的批次会跟着版本走。试点的 `plugin/build.sh bundle()` 显式清空该目录。 |

协议层的正解（留给后续里程碑）：给 `data_dir` 加一条宿主签发、一次性、绑定单个文件的下载路由，
或把 §2.5 的 file-ref 扩展成可直接换字节的 HTTP 引用；两条都要保持"路由只认本插件的数据目录"。

---

## 4. 安全模型

* Host 头白名单（仅 `127.0.0.1:{port}` 与 `[::1]:{port}`）、Origin 白名单同源、
  `Sec-Fetch-Site: cross-site` 拒绝。
* 清单侧 `backend.command` 与 `workbench.web_dir` 必须 canonicalize 后位于插件根内；
  静态服务再校验一次，符号链接逃逸返回 403。
* file-ref 的路径必须 canonicalize 后位于本插件的 `spool_dir` 内，符号链接逃逸与跨插件
  引用都被拒绝（§2.5）。
* `host.action` 的能力面刻意收窄为 §2.6 的两个 type（预填草稿、跳转工作台），不允许插件静默
  触发高权限本地工具；跳转目标还要经 shell 的 workbench 注册表校验（§3.4）。
* 开发挂载 `EVOBUDDY_PLUGIN_DIRS` 仅 debug 构建读取。
* **已知回归（Step 2.4 试点，非放宽）**：EvoQA 试点把导出批次写进 `web_dir/exports` 而不是
  `data_dir`，于是这些文件落在上一条里"整棵 web 根对该插件 token 可读"的范围内，并且会随升级被覆盖。
  宿主侧没有为它放宽任何检查——让步发生在插件自己的落盘位置，代价清单见 §3.5。
* 已知边界：macOS 没有 `PR_SET_PDEATHSIG`，宿主被 `SIGKILL` 时无法级联回收；正常退出、
  SIGTERM、Ctrl+C 都经 `killpg` 回收。
* **插件身份编在 capability token 里（Step 2.2，`derive_token`）。** 每个插件的 token 是
  `SHA-256(server_secret ‖ plugin_id)` 的前 16 字节，`capability_path` 用**路径里的 id 现场重算**再常量时间比对，
  不匹配即 404（形状与坏 token 一致，不泄露装了哪些 id）。因此插件 A 的页面虽然与 B 同源，也只能
  访问自己的前缀：读 B 的静态文件、以 B 的 id `POST rpc`/`POST action`、订阅 B 的事件总线全部失败
  （用例 `a_plugin_token_only_reaches_its_own_plugin` 逐条断言四类越权 + 反向 B-token-on-A-id，
  `tokens_are_derived_from_the_secret_and_the_id` 断言"换服务器即换 token"）。
  仍**没有**的隔离：所有插件共享一个 origin 与同一份连接/流预算（§3.2），所以 A 能对 B 做拒绝服务式
  的流量压力，而 `server_secret` 一旦泄露给某页面就等于全插件泄露——但页面从来拿不到它，URL 里只有
  派生值。彻底独立 origin 需要每插件一个端口，仍未做。
  运行中的宿主另有一条端到端断言兜住"派生错了页面就装不上"：§2.7 挂载腿的 `page=200/…`。
* **仍然成立的边界：token 不区分插件后端。** 后端进程能以宿主权限执行任意代码（§1 的 `backend.command`），
  本节能挡的是"页面越权读别家 `web_dir`"，挡不住"后端读别家目录"——那需要 OS 级沙箱，超出本项目范围。
  另外**不要把敏感数据放进插件的 `web_dir`**：静态服务对持有该插件 token 的页面开放整个根，dotfile 也会服务。
* 表变更（`rescan`/`enable`/`disable`/`unload`）只**交接**要收尾的 runtime，不在
  `registry()` 全局锁内等它退：调用方放锁后才逐个 `shutdown`（最坏 2s 宽限 + `killpg`）。
  一个赖着不退的插件因此只拖累自己的收尾时间，不会把 `invoke`/`list`/`web_root` 全量卡住，
  也不会把 GTK 主线程的禁用开关冻成 N×5s。
  1. **回收是被动的。** `phase()` 只读存储的状态，子进程的 `waitpid` 只在 `list_managed()` 与
     `shutdown()` 里做，所以一个自己退出的插件会先以僵尸留在登记表里，等下一次扫描或宿主退出才被收。
     `killpg` 不会漏（卸载与 `shutdown_all` 都会自己发），滞后的只是显示与 reap。缺一个周期性 reaper。
* **SSE 的槽位与队列都有上限。** 每个订阅者一把 `sync_channel(SSE_QUEUE)`
  （`plugin_web_server.rs` 的 `SseSub.tx`，64 帧），`emit()` 用 `try_send`：`Full`
  表示页面不再读，`Disconnected` 表示已关闭，两种情况都当场把订阅者从总线里淘汰，
  因此停读的客户端积压的是**一条会自己结束的流**，而不是宿主内存，`emit()` 也不会
  反过来卡住 ext-loader 的事件线程。`serve_sse` 另有 5s `set_write_timeout`
  （`set_read_timeout` 管不到写），写不进就断流并归还 §3.2 的槽位。
* **回收有两条路，不靠下一次扫描。** 快路径是 `read_loop` 读到 stdout EOF；慢路径是每个在册插件一条
  500 ms 的存活轮询（§2.3），它问的是进程而不是管道，所以"后端 fork 出继承 stdout 的子进程后自己退出"
  这种 EOF 永不到达的情形也会在半秒内变成 `Dead`。`waitpid` 由轮询者经 `poll_managed` 顺手做掉，条目随即
  从登记表摘除，因此既不留僵尸也不再算在册进程。`killpg` 本来就不会漏（卸载与 `shutdown_all` 都会自己发）。
  仍然存在的边界是：supervisor 答不上来时（`poll_managed` 的默认实现返回 `None`）轮询线程只是结束，
  不会替它判死；`list_managed` 目前也只有测试在用。

---

## 5. 参考实现与调试

* 参考实例：`evobuddy-ext-workbench-example`（独立仓库，仅依赖 `serde_json`）。
  除 `job.start` 外还带四个演示命令，覆盖 §2.5/§2.6 的可观察行为：`blob.echo`（收 args 并回报
  字节数与是否经引用送达）、`blob.generate`（回传超过帧上限的结果）、`action.jump`（后端发
  `open_eb_action`）、`action.unknown`（发一个未声明的 type，页面应看到
  `plugin.action_rejected`）。后端在 `system.init` 里显式声明 `capabilities`。
* 挂载调试：`EVOBUDDY_PLUGIN_DIRS=<插件根> cargo run`（**debug 构建**）。
* 管理链路点验：再加 `EB_PLUGIN_FLOW=<截图目录>`，宿主自己走完「打开插件页 → 拉起后端
  → 禁用 → 重扫 → 启用 → 再拉起 → 卸载 → 再重扫 → 点开插件自己的工作台行」，每步打印 loader
  登记、侧边栏行可见性
  和 `ps` 看到的宿主子进程，并落一张 PNG。与 `EB_SHOT` 同一套 harness（`selftest.rs`），
  §2.7 的边界靠它复现。
* 纯浏览器调试：实例仓库 `web/dev-bridge.js` 在 `vite dev` 下重放宿主这一侧
  （spawn 后端、握手与**能力求交/降级**、注入桥接、`/rpc` `/events` `/action`，以及 file-ref 的
  溢写、认领与能力裁剪、`host.action` 的同一套 type 校验与拒绝事件），
  `vite build` 产物不含它。
* 纯协议调试：向 `bin/<backend> --stdio` 管道喂 NDJSON；后端读到 stdin EOF 后 join 工作线程再退出。
* 页面宿主 `eb-preview-helper` 的归属：它只属于那条 stdin 管道——管道一关就退出 GTK 主循环，并且自己
  武装 `PR_SET_PDEATHSIG`，所以宿主被硬杀（没有任何收尾路径）时窗口跟着消失。宿主把该二进制解到
  `/tmp/evobuddy-preview-$(id -u)/`，手工喂它一行 `PLUG_URL <url>` 是区分“系统 WebKit 坏了”与
  “我们的嵌入坏了”最省事的办法；`packaging/linux/kylin/kylin-run.sh` 末尾的 `helper lifecycle`
  段把这两条各做成一个探针，在容器与真机上都跑得到。

---

## 6. Step 1 补充里程碑（本规范随 Step 1 一并收口）

以下五项纳入 Step 1，落地后同步更新本文对应章节：

| 里程碑 | 内容 | 门禁 |
| :-- | :-- | :-- |
| **M1.5 协议规范入仓** | 本文 | 规范与实现逐条可对照，示例仓库不再需要引用 EvoQA 侧文档 |
| **M1.6 大载荷 file-ref** | 超过阈值的载荷改走 `data_dir` 下临时文件引用，不内联进 NDJSON 帧 | 8 MiB 帧上限下仍能传大载荷；引用路径校验、清理与并发读写有测试 |
| **M1.7 桥接层去重** | `__eb_bridge.js` 从 Rust 字符串常量抽为独立文件，示例侧 vendored 同一份 | 宿主与示例的桥接脚本一致；生产产物不含 dev 代码 |
| **M1.8 插件管理** | 启用/禁用（持久）、热重扫、运行中卸载、侧边栏「插件」页的状态徽标 | 不重启宿主即可启停与卸载已有插件；卸载后子进程 100% 回收；新装插件的入口需下次启动（§2.7 边界） |
| **M1.9 协议兼容与动作集** | `supported_protocol` 错配的显式降级路径；`host.action` 的 type 集合成文并落地 | 错配时插件仍能以受限能力运行或给出明确错误，而非静默 `Dead` |
| **M1.10 子进程工作目录** | `SidecarSpec` 增加 cwd 并由 loader 设为插件根（与 `backend.command` 的相对语义一致） | 后端在 cwd = 插件根下运行，相对路径可预期；有测试断言 cwd |

### 落地位置与门禁状态（2026-12-12）

| 里程碑 | 落点 | 门禁证据 |
| :-- | :-- | :-- |
| M1.5 | 本文 | 与 `runtime.rs` / `spool.rs` / `plugin_web_server.rs` 逐条对照；示例只读本文与本仓库 |
| M1.6 | §2.5 + `crates/plugins/eb-plugin-ext-loader/src/spool.rs` | ext-loader 51/0：12 MiB 参数、3 MiB 结果、2 MiB 事件均经引用送达；逃逸、符号链接、半写、超限、畸形、TTL 清扫、并发溢写各有用例；浏览器实测 spool 事后为空 |
| M1.7 | `crates/eb/assets/eb-bridge.js` ↔ 示例 `web/eb-bridge.js` | 同一份字节；`vite build` 产物不含 dev 代码（grep `dev-bridge` / `child_process` 为 0） |
| M1.8 | §2.7 + `eb-plugin-ext-loader/src/{lib,state}.rs`、`crates/eb/src/{shell,sidebar,plugin_web_server}.rs`、`eb-plugin-nav`、`selftest.rs` 的 `EB_PLUGIN_FLOW` | 启停/重扫/卸载成为 loader 出口并有表级用例：卸载与禁用都真正回收子进程（`a_vanished_plugin_is_unloaded_and_its_child_reaped`、`disabling_ends_the_child_and_hides_every_surface` 用真实 fork+`stop_managed` 计数断言无残留）；重扫只认 `root`/`version` 变化，同名同版本不动；禁用记录在重扫后仍然生效、插件消失后自动清除；状态文件原子写、损坏时退回“全部启用”并显示原因；`/action` 随页面可达性一起失效。**GTK 真机点验已过**（macOS，九步链路见 §2.7）：`ps` 只在 `warm` 之后看到 `bin/evobuddy-ext-workbench-example --stdio`，禁用与卸载后宿主子进程为 0；「插件」页的开关即时隐藏/恢复 Hello台 行，重扫保持禁用状态，卸载后重扫回“扫描：新增 hello-workbench”；预置 `disabled` 再启动则页面为关、后端拒绝拉起、且没有侧边栏行（§2.7 边界）。Kylin 桌面容器里已过九步并看到页面渲染（见下），真机与 Win10 仍未点验；Step 2.1 起同一容器还多跑一条七步挂载腿（见 M2.1） |
| M1.9 | §2.6 + §3.4 | `Phase::Degraded` 取代判死；能力交集**真正生效**（file.ref、host.action 在 runtime 内被裁剪，非装饰）；`host.action` 两个 type + `plugin.action_rejected` / `plugin.degraded` 事件；宿主侧页面动作与后端动作合并进同一条 `apply_action` 路由。测试：ext-loader 51/0（含降级 not-dead、降级拒引用、降级拒动作、动作集送达）、evobuddy 143/0（`a_backend_action_and_a_page_action_queue_the_same_way`） |
| M1.10 | `SidecarSpec.cwd` = 插件根 | loader 用例断言子进程 cwd；示例后端用相对路径自检 |
| M2.1 | §2.7 的“面板要等下次启动”边界被移除 + `crates/eb/src/{shell,sidebar,selftest}.rs`、`packaging/linux/kylin/kylin-run.sh` | 宿主运行中装插件：一次重新扫描就得到 `row=Some(5) visible=true surface=true`，点开是 `stack=workbench:hello-workbench`；卸载收回行与面板（`surface=false`、`helper_children=0 backend_children=0`）且**不重启宿主**；再扫描行回到**同一索引**。macOS debug 构建与麒麟桌面 V10 SP1 容器各自 `plugin: assertions passed (7 steps)`（`EB_ASSERT=1`、腿退出 0），九步 `EB_PLUGIN_FLOW` 无退化，Linux 产物符号上限仍 `GLIBC_2.28`。真机、纯 Wayland、Win10 未点验 |
| M2.2 | §4「token 认证的是服务器」这条边界移除 + `crates/eb/src/plugin_web_server.rs`、`crates/eb/Cargo.toml`（`sha2`）、`selftest.rs` 挂载腿的 `page=` | token 变成 `SHA-256(server_secret ‖ plugin_id)` 前 16 字节，`capability_path` 用路径里的 id 现场重算再常量时间比对，不匹配即 404（与坏 token 同形状，枚举不出装了哪些插件）。用例 `a_plugin_token_only_reaches_its_own_plugin` 逐条打 A-token→B 的静态/桥接/深链/`rpc`/`action`/`events` 与反向，`tokens_are_derived_from_the_secret_and_the_id` 管派生本身；macOS 与 glibc-2.28 aarch64（release）各 13/13，workspace 262/0，合规清单无变化。挂载腿新增 `page=200/689B`，麒麟桌面容器与发布 tarball 两种形态都过，符号上限仍 `GLIBC_2.28`。**未做**：每插件独立端口（真 origin 隔离）、后端侧越权、真机点验 |

| M2.3 | §2.3 的“退出只靠管道 EOF”边界移除 + `crates/eb-api/src/process.rs`（`poll_managed`）、`crates/eb/src/process_supervisor.rs`、`crates/plugins/eb-plugin-ext-loader/src/runtime.rs`、`crates/eb/src/preview_helper_linux.c`、`packaging/linux/kylin/kylin-run.sh` | 后端 fork 出继承 stdout 的子进程后自杀，宿主仍能在 **500 ms 轮询**里按进程本身判定 `Dead("plugin process exited")`，徽标从「就绪」变「已退出」，不再让每次调用等满 60 s；supervisor 顺手 `waitpid` 回收并摘掉在册条目。helper 侧：管道关闭即 `gtk_main_quit()`，并自武装 `PR_SET_PDEATHSIG`（含 `getppid()==1` 的接管兜底）。用例 `poll_managed_reaps_a_self_exited_child_and_forgets_it`、`a_child_that_exits_with_open_pipes_is_reaped_without_a_rescan`；麒麟桌面容器新增两段 helper 探针（改前字节 FAIL/SURVIVED，改后 ok），真机与 Win10 未点验 |

Step 1 整体仍有一处**本机不可验证**：M1.4 的验收口径要求参考实例跑在 Kylin（glibc 2.28 /
Wayland）与 Win10 上；R12 的 Win10 CI 腿也未证明（Windows job 不编译该路径）。这两项应记为
"未验证"，不是"通过"。

**2026-12-13 补记（Kylin aarch64）**：已在飞腾/鲲鹏 aarch64 上按 0.7.39 打出 glibc ≤2.28 的包
（宿主与示例后端的符号版本上限均为 `GLIBC_2.28`，无 2.29+），并在麒麟服务器 V10 SP3（2.28，无 X）
与麒麟桌面 V10 SP1（2.31，Xvfb）两种 userland、外加裸 Debian 10 最小环境里跑过：依赖闭包无缺失、
后端 NDJSON 握手与 `event.emit` 正常、`EB_PLUGIN_FLOW` 在桌面麒麟里全部产出且树版与 AppImage
逐字节相同（合并 #46/#47 后是九步，末步点开工作台页面）。复现脚本与证据见 `packaging/linux/kylin/`。

同一轮还记了一个**平台缺口**，但当时那条只适用于 0.7.39：Linux 侧没有插件网页面板宿主
（`theme_view` 为 macOS-only，`wry`/WebView2 在 Windows 依赖表内，bundle 不含 webkit2gtk），
§3 的页面协议在 Linux/Kylin 上停在 `route=unbuilt`。同期观测到的 `Dead("plugin closed stdout")`
**不是**插件自己退出，而是 §2 修的 C1：`PR_SET_PDEATHSIG` 绑在发起 `clone()` 的那条短命启动线程上，
线程一返回宿主就把自己的后端 SIGKILL 了（`cce37b8` 起所有 fork 走长命 `evobuddy-spawner` 线程）。

**合并 #46（main `b3b7c5c`）之后本条改写**：Linux 有了 XEmbed 页面宿主——工作台面板在
`preview_defaults_to_webview() && preview_linux::x11_display()` 为真时挂 `gtk::Socket`，由内嵌的
WebKitGTK helper 收养（XEmbed 的同源/会话约束见 `docs/codemirror-preview-design.md` §1.2）。#46 把 Linux 的网页预览从 `EB_PREVIEW=webview` 显式开启
改成默认开启，所以 X11/XWayland 会话下的 Linux 工作台页面现在按默认路径就能出宿主；纯 Wayland 会话与
`EB_PREVIEW=native` 仍然给出明确提示而不是死面板。helper 接受 **2.28 及以上**（2.28 是麒麟下限，
2.26 及以下仍拒绝）。**页面渲染本身已在麒麟桌面 V10 SP1（aarch64，glibc 2.31，WebKitGTK 2.38.6）容器里验到**：
`EB_PLUGIN_FLOW` 的第九步点开插件自己的工作台行，日志是
`route=workbench:hello-workbench want=workbench:hello-workbench host_expected=true helper_children=1`
并以 `plugin: assertions passed (9 steps)` 结束（`EB_ASSERT=1`），X11 根窗口截图里能看到页面正文。
注意宿主侧的 GTK 快照拍不到外来 XEmbed 子窗口，判断"有没有画出来"要用根窗口抓取。
**仍未验证**的是：真机（UKUI 的 GTK 模块、fcitx、显卡字体路径）与页面内部的桥接点击——
宿主无法向外来的 XEmbed 子窗口合成事件，按钮只能人手点。§1/§2/§2.7 的发现、管理、协议、回收路径不受影响，均已验证。

**真机第一轮（麒麟桌面 V10 SP1，aarch64，WebKitGTK 2.38.6，2026-12-13）暴露的页面缺口**：工作台面板只有标题、
正文空白，stderr 是 `[evobuddy] preview web process crashed. Showing the native view`。容器腿看不到这条——
Xvfb 给的是 llvmpipe 软件渲染，压根不走硬件合成路径。同机 A/B 定到根因是**加速合成**：直接对 helper 单独设
`WEBKIT_DISABLE_COMPOSITING_MODE=1` 存活、单独设 `WEBKIT_DISABLE_DMABUF_RENDERER=1` 仍 `CRASHED`；而在宿主进程环境里
设这个变量无效，因为 helper 由 `env_clear()` + `forward_helper_env` 白名单起进程，白名单里当时没有任何 `WEBKIT_` 名字。
SELinux 为 Disabled、`/dev/shm` 7.7G，排除这两项。修法在内嵌 helper 里：GTK 启动前非覆盖式设默认 `1`，并把该名字
放进白名单，使显式 `0` 还能恢复硬件合成。**根因由真机数据确立；修好后的包在同一台机器上的复核仍是这一轮要做的动作**。

**Step 2.1（head `d7277d2`，2026-12-13）的 Linux 腿**：面板可增删之后，同一条 kit 流程重跑了
glibc-2.28 编译、麒麟服务器 V10（无 X）与麒麟桌面 V10 SP1（Xvfb）两条容器腿。

* 编译：`kitbuild`（debian:10，aarch64）里 `cargo build --release --bin evobuddy` 出
  `2442a775eb3bc9b4508cf76ac17e1b00`，`objdump -T` 上限仍是 `GLIBC_2.28`。`bundle.sh` 会
  `strip --strip-unneeded`，所以**包内** `app/bin/evobuddy` 是 `2926ccc5fecd394ed6905f260c448539`
  ——桌面腿与服务器腿跑的都是这一份（容器内 md5 复核一致），符号上限 `2.17×137 / 2.18 / 2.25 /
  2.27 / 2.28`，无 ≥2.29。包内二进制 `strings` 命中 `EB_PLUGIN_MOUNT=1`、`EB_PLUGIN_SHOTS=1`、
  `backend_children=1`，即新腿在 Linux 产物里而不是只在 macOS 的 debug 构建里。
* 服务器 V10（glibc 2.28，无 X 无 GTK）：`unresolved: 0`，只从宿主取 6 个 glibc 家族库，启动走到
  `cannot open display` 而没有 `GLIBC_2.xx not found`，示例后端握手 + 4 条 `event.emit` 正常
  → 这一轮改动没有抬高符号下限。
* 桌面 V10 SP1（glibc 2.31，WebKitGTK 2.38.6）：`EB_PLUGIN_MOUNT` 腿 `leg exit: 0` 且
  `plugin: assertions passed (7 steps)`——`2-rescan` 拿到 `row=Some(5) visible=true surface=true`，
  `3-workbench` 变 `stack=workbench:hello-workbench helper_children=1 backend_children=1`，
  `4-unload` 回到 `visible=false surface=false stack=welcome` 且两个子进程计数归零，`5-rescan-back`
  的行落回**同一个索引 5**；九步 `EB_PLUGIN_FLOW` 同时通过（末步 `helper_children=1`），腿结束后
  插件根为空。
* 像素侧：腿跑在脚本自持的 `Xvfb :99` 上，`import -window root` 连拍 19 帧、7 种不同渲染；对侧栏
  那一格取原始像素带哈希（`-crop 190x44+0+232` → raw RGB，避开 ImageMagick 写进 PNG 的时间戳）
  得到的时间线是「无行 → 有行 → 无行 → 有行 → 无行」，与断言一致。宿主自己的 GTK 快照依旧拍不到
  外来的 XEmbed 子窗口。
* 这两条腿各暴露一个问题。一是腿原先把输出接给 `sed`：孤儿 `eb-preview-helper` 继承管道写端，
  `sed` 永远等不到 EOF，整条脚本卡住——这正是 §2.3 那个缺口的现场复现，已改为落文件 + `timeout`。
  二是树版与 AppImage 的十张 PNG 这轮有一张不再逐字节相同，但**同一份二进制连跑两次也是同样 46 个
  像素、同样落在 `256x32+12+200`**（侧栏头部一行），所以它是同版本内的瞬时像素，不能当作
  树↔AppImage 的行为差异；比较已改成报像素数而不只是报“不同”。
* **仍未验证**：真机（UKUI 的 GTK 模块、fcitx、显卡字体路径）上跑挂载腿、页面内部的桥接点击、
  纯 Wayland、Win10。

**Step 2.2（head `0590d1c`，2026-12-14）的 token 绑定**：capability token 从"每服务器一个随机值"
改为"每插件派生值"（`SHA-256(server_secret ‖ plugin_id)[0..16]`），§4 那条"token 认证的是服务器"
的已知边界因此被移除。改的是宿主自己发 URL 与验 URL 的两端，示例插件与桥接脚本一字未动
（页面只用 `./rpc`/`./events`/`./action` 相对路径，token 跟着文档 URL 走）。

* 新增依赖只有一个 `sha2 = "0.10"`，且它早在树里（经 `wry`）：`Cargo.lock` 只多一条边，
  `generate_compliance.py` 后 `git diff --exit-code SBOM.json THIRD_PARTY_NOTICES.md` 干净；
  `kitbuild:/vendor-crates` 里 `sha2-0.10.9` 与其依赖闭包齐全，离线编译无碍。
* 越权用例是**真 socket**、两个已登记的插件根：`a_plugin_token_only_reaches_its_own_plugin` 用 A 的
  token 打 B 的 `index.html`/贴脸文件/`__eb_bridge.js`/SPA 深链/`POST rpc`/`POST action`/`GET events`
  逐条断言 404，反向 B-token-on-A-id 也 404；同一用例先用 B 自己的 token 读到那个文件（200 且响应体就是
  那张贴脸文件），所以 404 不是恒 404。`tokens_are_derived_from_the_secret_and_the_id` 断言换服务器即换 token、
  非法 id 直接拿不到 token。**本机 macOS 与 glibc-2.28 aarch64 的 release profile 各 13/13 通过**；
  workspace 门 `262 passed / 0 failed`。
* 发布产物侧：`kitbuild` 编译 `fe1c2cbab040bbcf52a739e72115a731`，strip 后包内
  `9221aab621935ebae2a933d07f771597`（桌面腿与"从发布 tarball 解出来再跑"的腿复核同一个值），
  `objdump -T` 上限仍 `GLIBC_2.28`、无 ≥2.29；服务器 V10 腿 `unresolved: 0` 且 `not found` 计数 0。
* 挂载腿新增 `page=`：面板挂上 ≠ 页面装上，所以 `3-workbench` 由宿主自己对 `workbench_url(id)` 发一次
  GET 并断言 200 且响应体含 `<html`。麒麟桌面 V10 SP1 上 `helper_children=1 backend_children=1
  page=200/689B` + `assertions passed (7 steps)`、九步无退化、树版与 AppImage 的 PNG 本轮逐字节相同；
  侧栏像素带哈希仍是同一组 `af082adc`/`7dc2d33a`/`e90504c4`（无行→有行→无行→有行）。
* **仍未验证**：真机上这条 `page=` 断言；后端侧越权（后端仍以宿主权限运行，读本插件之外的目录不受本
  节约束）；每插件独立 origin（端口仍共享，A 可对 B 做流量压力）；以及 S2.1 那份未验证清单原样保留。
  日志与像素带哈希在 `../evobuddy-kylin-kit-0590d1c/evidence-s22/PROVENANCE.md`。

**Step 2.3（二进制 head `0c6332f`，腿脚本 head `27ea2f6`，2026-12-14）的退出回收**：本轮不动协议，
只补两处生命周期——§2.3 的"进程死了但管道没断"，和 §5 的 helper 归属。

* 现状核对先推翻了一个想当然：后端自杀**本来**就能发现，`read_loop` 读到 stdout EOF 即
  `die("plugin closed stdout")`。缺口是**只依赖管道**：夹具新增 `{"cmd":"leak"}` 分支，fork 一个持有
  stdout 的 `sleep 5` 再 `exit 0`，管道永不 EOF，宿主于是把 `Ready` 挂在死进程上、每次调用等满 60 s。
  修法是给每个在册插件一条 500 ms 存活轮询，问的是进程（`poll_managed` → `try_wait`）而不是管道。
* 契约用**带默认实现的方法**扩展（`None`＝"这个 supervisor 答不上来"＝**没有证据**，轮询线程据此退出
  而不判死），所以既有实现与 mock 一字未改仍在编译。回收后 supervisor 把进程组置空并从在册表摘除条目
  （与 `list_managed` 同一条 pid 复用规则），因此自杀的后端既不留僵尸也不再算在册进程，随后的
  `stop_managed` 返回 `Err`（调用方本就忽略）。`list_managed` 目前**只有测试在用**，所以摘除条目没有
  生产侧行为可依赖——这点记下来，别把它当成已接线的能力。
* 两条用例：`poll_managed_reaps_a_self_exited_child_and_forgets_it`（活的 `sleep 30` 得 `Some(true)`；
  自退的轮询到 `Some(false)` 且答案稳定、行消失、`stop_managed` 报错）和
  `a_child_that_exits_with_open_pipes_is_reaped_without_a_rescan`——后者**故意不走 `invoke`**（那会坐满
  60 s 超时），改用带 300 ms 的 `request`，再断言相位是 `Dead` 且理由串含 `exited`：只有轮询者会给这个
  词，管道路径满足不了它，所以用例非空洞。**macOS workspace 门 264 passed / 0 failed**（S2.2 是 262，
  多的正是这两条）；glibc-2.28 aarch64 的 release 容器里 ext-loader `60 passed / 0 failed`、
  `process_supervisor::` 单独跑 `10 passed / 0 failed`，两条新用例都按名字通过。
* helper 侧把归属写进进程自己：stdin 的 EOF/HUP/ERR 一律 `gtk_main_quit()`（只摘 watch 会让窗口永久
  mapped，还握着自己的 stdout 写端——那正是腿脚本必须落文件而不是接 `sed` 的原因），并在 `main()` 里
  自武装 `PR_SET_PDEATHSIG=SIGKILL`，加 `getppid()==1` 的接管兜底。武装点选在 helper 而不是 spawn 侧，
  因为 §5 记的排查路径是"手工喂它一行 `PLUG_URL`"，那条路上根本没有宿主。
* A/B 是真对着两份字节做的（探针脚本 `helper-ab-probes.sh`，容器内 `Xvfb :99`）：改前的 helper
  md5 `357f65fa004f8de97b4f10fd7447a55f`，`nm -D` 里 `prctl` 与 `gtk_main_quit` 命中 **0** →
  `probe1 FAIL: the helper outlived its stdin (state Sl)`、`probe2 FAIL: the helper survived a SIGKILL
  of its parent (state Sl)`；腿解出来的那份 md5 `fb8ca7a49de075eb597369082d1f3218`（两个符号各命中 1）→
  两条都 `ok`。
* 判"死"要看进程状态而不是 `kill -0`：容器里 PID 1 不回收子进程，被杀的 helper 留成 `Z`/`<defunct>`，
  而 `kill -0` 对僵尸仍返回真——第一轮据此把**修好之后**的字节报成了 FAIL。改读 `ps -o stat=`（空或
  `Z` 前缀即已死）后同一条腿报 `ok: the helper died with its parent (left as Z here: no reaper in this
  init)`；残留计数同理只数没退出的（脚本里的 `live_helpers()`），否则我诊断期间攒下的 29 个僵尸会被
  当成泄漏。真宿主不会这样：`read_helper` 走 `child.wait()`。
* 腿（重启容器后的干净起点，`helpers before the leg: 0`）：麒麟桌面 V10 SP1 的 `desktop-leg.log` 是
  `leg exit: 0` + `plugin: assertions passed (7 steps)`，`3-workbench` 读到 `helper_children=1
  backend_children=1 page=200/689B`，四条 selftest 与九步 `EB_PLUGIN_FLOW` 同过，两条 helper 探针 `ok`，
  `helpers this host left behind: 0` 与 `helpers after both probes: 0`，根窗口连拍 19 帧 / 7 种整帧渲染；
  树版与 AppImage 的十张 PNG 本轮逐字节相同。发布 tarball 解出来再跑（`published-tarball-mount-leg.log`）：
  `bin/evobuddy` md5 与包内一致 `2a257bd85ddfcad500b52929c3b54afb`、上限 `GLIBC_2.28`、`leg exit: 0` +
  七步 + `page=200/689B`，腿后 `helpers still live: 0` 且插件根为空。macOS debug 构建同样七步
  `page=200/689B`，`helper_children=0` 是这条路径本来就不经 XEmbed helper。
* 像素侧没退化：侧栏那一格的原始 RGB 带哈希仍是同一组稳定值——`af082adc`（无行）→ `7dc2d33a`（装盘中）
  → `e90504c4`（有行）→ `7dc2d33a`（卸载后）→ `e90504c4`（重扫回同一行），边界处另有 `d7111d86`、
  `0ed6f4fc` 两个只活一两帧的过渡读数。
* 下限与供应链没动：本轮零新增依赖，`generate_compliance.py` 重跑后
  `git diff --exit-code SBOM.json THIRD_PARTY_NOTICES.md` 干净；包内与 tarball 内 `evobuddy` 上限仍
  `GLIBC_2.28`（`2.17×137 / 2.18 / 2.25 / 2.27 / 2.28`，无 ≥2.29），helper 新引用的符号在 `GLIBC_2.17`；
  麒麟服务器 V10 SP3（glibc 2.28，无 X 无 GTK）腿 `unresolved: 0`、走到 GTK 才因无显示停下且没有
  `GLIBC_2.xx not found`，握手 + 4 条 `event.emit` 正常。
* **一条与本步无关的容器缺口**：release 容器里整个 `evobuddy` bin 的 `custom_model::` 有 7 条不过
  （两条 `the turn never finished` 超时 + 五条共享 `mode_lock` 被毒化后的 `PoisonError` 级联，`--test-threads=1`
  重跑同样如此）。这些用例用 `python3` 起 mock HTTP 服务（容器是 3.7.3，且整轮跑在模拟层上），而自
  `888ba29..0c6332f` 只改了六个文件，其中没有 `custom_model.rs`；同一组
  用例在 macOS 原生 158/0。容器侧这 7 条记为**未通过**，不当作被本轮覆盖。
* **仍未验证 / 未做**：真机（UKUI 的 GTK 模块、fcitx、显卡字体路径）上跑这两条 helper 探针；纯 Wayland
  （XEmbed 不适用）；Win10；页面内部的桥接点击；以及 **S2.3c**——X11 下 `gtk::Switch` 在合成点击里从不
  翻转（`selftest.rs` 的 `click()` 把坐标写死成 `x=1, y=1`），本轮没修，§2.7 的开关点验仍按未证明对待。
  日志、改前/改后两份 helper 字节、七张挂载腿 PNG 加根窗口连拍与带哈希清单在
  `../evobuddy-kylin-kit-0c6332f/evidence-s23/PROVENANCE.md`。
