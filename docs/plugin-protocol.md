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
| `id` | 是 | 1–64 字符，`[A-Za-z0-9_-]`，首字符必须字母数字；同 id 只取第一个发现者 |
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
* 扫描只发生在宿主启动挂载时一次；当前**没有**启用/禁用、安装/卸载或热重扫。

---

## 2. 进程协议：stdio NDJSON + JSON-RPC 2.0

宿主以子进程方式拉起 `backend.command`，stdin/stdout 各承载一个
NDJSON 流：**一行一帧，UTF-8，单帧上限 8 MiB**（`MAX_FRAME`，超限即判定协议破损并置
`Dead`；stdout 上的非 JSON 噪声行被忽略，不致命）。stderr
由独立线程异步排空并追加到 `~/.evobuddy/logs/plugin-<id>.log`，插件可以放心往 stderr 打日志。

子进程的**工作目录是插件根**（`SidecarSpec.cwd` 由 loader 传入，与 `backend.command` 的
相对语义一致），环境变量继承宿主（`env` 目前为空）。后端因此可以用相对路径定位自身资源；
需要写入的数据请放 `system.init` 的 `data_dir`，不要写插件根（升级会被覆盖）。

请求 id 由宿主自增、**多路复用**：并发 RPC 各持独立 id 与等待者，慢请求不会阻塞其他请求；
写端经同一把锁串行化。进程组独立（`setpgid`），Linux 额外 `PR_SET_PDEATHSIG`、Windows 用
Job Object，宿主退出时整组回收。

### 2.1 宿主 → 插件

| 方法 | params | 预算 | 语义 |
| :-- | :-- | :-- | :-- |
| `system.init` | `{data_dir, host_version, protocol_version, capabilities}` | 15s | 握手。`data_dir` = `~/.evobuddy/plugin-data/<id>`（已创建）；`capabilities` = `["rpc.invoke","event.emit","host.action","sse.events"]` |
| `rpc.invoke` | `{cmd, args}` | 60s | 页面经 `POST /rpc` 触发的业务调用 |
| `system.shutdown` | — | 2s 宽限 | 礼貌关闭；超时则 `killpg(SIGKILL)` |

`system.init` 的 result 若含 `supported_protocol` 且不等于 `1`，宿主**直接判定不兼容并置
`Dead`**（当前没有降级路径，见 §6）。

### 2.2 插件 → 宿主

| 帧 | 形状 | 语义 |
| :-- | :-- | :-- |
| 响应 | `{"jsonrpc":"2.0","id":N,"result":{…}}` 或 `{"…","error":{"code","message"}}` | 与请求 id 对应；`error.code/message` 原样透传给页面 |
| `event.emit` | `{"jsonrpc":"2.0","method":"event.emit","params":{"topic","payload"}}` | 通知（无 id），宿主转发为该插件的 SSE 事件 |
| `host.action` | `{"jsonrpc":"2.0","method":"host.action","params":{"type", …}}` | 目前**只有 `draft_chat_prompt`**（取 `params.prompt`）；其他 type 被静默丢弃 |

### 2.3 生命周期

`Stopped → Starting → Ready → Dead(原因)`。`activation: "on_open"`：选中工作台路由时宿主
调用 `warm()` 异步拉起并握手；即便没有 warm，第一次 `rpc.invoke` 也会 `ensure_started()`
兜底自启。进程退出后相位转 `Dead`，后续 invoke 立即失败。宿主退出时对所有运行时
`shutdown_all()`。

### 2.4 错误码

| code | 来源 | 含义 |
| :-- | :-- | :-- |
| `-32700 / -32600 / -32601 / -32602 / -32603` | 插件 | 标准 JSON-RPC；插件自报的错误原样透传（例：未知 cmd 用 `-32601`） |
| `-32000` | 宿主 | 启动失败、握手/调用超时、相位为 `Dead`、帧超限或协议破损 |
| `-32603` | 宿主 | 兜底内部错误（插件未给 code 时） |

---

## 3. 页面协议：capability URL + HTTP + SSE

工作台 WebView 加载 `http://127.0.0.1:{port}/t/{token}/plugins/{id}/{entry_html}`，
`token` 为每次启动随机生成的 32 位十六进制（16 字节），按常量时间比较。**token 在路径前缀里**，
因此 Vite 多文件产物的 `./assets/*` 子资源天然带鉴权（清单侧要求 `base: "./"`）。

### 3.1 路由

| 方法 + 尾路径 | 行为 |
| :-- | :-- |
| `GET events` | SSE：`Content-Type: text/event-stream`，先写 `: ok\n\n`，之后每帧 `event: {topic}\ndata: {payload}\n\n`，15s 无帧写 `: ping\n\n` |
| `POST rpc` | 需 `Content-Type: application/json`，body `{cmd,args}`；**成功与失败都是 HTTP 200**，失败体为 `{"error":{"code","message"}}` |
| `POST action` | body `{type,…}`：`draft_chat_prompt` 入队草稿、`open_eb_action` 入队 `eb-action:` URI（宿主校验 workbench id 后切路由并发 `host.context_open`）；返回 204 |
| `GET __eb_bridge.js` | 桥接脚本（见 §3.3） |
| `GET …` | 静态资源或 SPA fallback |

状态码：`400 bad host` / `403 bad origin`、`403 cross-site`（`Sec-Fetch-Site`）、`403 forbidden`
（canonicalize 后逃出 `web_dir`）、`404 not found`、`405 method not allowed`、
`415 expected application/json`、`400 bad json` / `missing cmd`、`500 read failed`、
`503 too many connections`（带 `Retry-After: 1`）。所有响应带 `Cache-Control: no-store` 与
`X-Content-Type-Options: nosniff`。

静态路径先百分号解码，含 `..`、以 `/` 开头或含 `\` 一律 404；命中文件后仍要 canonicalize
校验，逃逸返回 403。缺失资源按扩展名区分：已知静态扩展名（js/mjs/css/map/json/图片/字体/
wasm/媒体/txt/xml）返回 404，其余（无扩展名、`.html`、目录形式）走 SPA fallback 返回
`entry_html`。

### 3.2 预算

请求头 16 KiB、请求体 8 MiB、读超时 5s、**短连接 32**、**SSE 总流 32**、**每插件 SSE 2 条**。
SSE 连接在进入流池时**主动归还短连接名额**，因此长连接不会占满 32 个短连接槽。

### 3.3 桥接层 `window.__EVOBUDDY_BRIDGE__`

宿主对任何 `text/html` 的 200 响应注入
`<script src="/t/{token}/plugins/{id}/__eb_bridge.js"></script>`：插在 `<head>` 开标签之后
（无 `<head>` 时退到 `<html>` 之后，再无则置于最前），且**文档已引用 `__eb_bridge.js` 时不重复注入**。
脚本/样式响应保持字节级原样。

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

---

## 4. 安全模型

* Host 头白名单（仅 `127.0.0.1:{port}` 与 `[::1]:{port}`）、Origin 白名单同源、
  `Sec-Fetch-Site: cross-site` 拒绝。
* 清单侧 `backend.command` 与 `workbench.web_dir` 必须 canonicalize 后位于插件根内；
  静态服务再校验一次，符号链接逃逸返回 403。
* `host.action` 的能力面刻意收窄为"仅预填草稿"，不允许插件静默触发高权限本地工具。
* 开发挂载 `EVOBUDDY_PLUGIN_DIRS` 仅 debug 构建读取。
* 已知边界：macOS 没有 `PR_SET_PDEATHSIG`，宿主被 `SIGKILL` 时无法级联回收；正常退出、
  SIGTERM、Ctrl+C 都经 `killpg` 回收。

---

## 5. 参考实现与调试

* 参考实例：`evobuddy-ext-workbench-example`（独立仓库，仅依赖 `serde_json`）。
* 挂载调试：`EVOBUDDY_PLUGIN_DIRS=<插件根> cargo run`（**debug 构建**）。
* 纯浏览器调试：实例仓库 `web/dev-bridge.js` 在 `vite dev` 下重放宿主这一侧
  （spawn 后端、握手、注入桥接、`/rpc` `/events` `/action`），`vite build` 产物不含它。
* 纯协议调试：向 `bin/<backend> --stdio` 管道喂 NDJSON；后端读到 stdin EOF 后 join 工作线程再退出。

---

## 6. Step 1 补充里程碑（本规范随 Step 1 一并收口）

以下五项纳入 Step 1，落地后同步更新本文对应章节：

| 里程碑 | 内容 | 门禁 |
| :-- | :-- | :-- |
| **M1.5 协议规范入仓** | 本文 | 规范与实现逐条可对照，示例仓库不再需要引用 EvoQA 侧文档 |
| **M1.6 大载荷 file-ref** | 超过阈值的载荷改走 `data_dir` 下临时文件引用，不内联进 NDJSON 帧 | 8 MiB 帧上限下仍能传大载荷；引用路径校验、清理与并发读写有测试 |
| **M1.7 桥接层去重** | `__eb_bridge.js` 从 Rust 字符串常量抽为独立文件，示例侧 vendored 同一份 | 宿主与示例的桥接脚本一致；生产产物不含 dev 代码 |
| **M1.8 插件管理** | 启用/禁用、热重扫、运行中卸载、状态徽标（`status()` 已有数据，UI 未接） | 不重启宿主即可启停与增删插件；卸载后子进程 100% 回收 |
| **M1.9 协议兼容与动作集** | `supported_protocol` 错配的显式降级路径；`host.action` 的 type 集合成文并落地 | 错配时插件仍能以受限能力运行或给出明确错误，而非静默 `Dead` |
| **M1.10 子进程工作目录** | `SidecarSpec` 增加 cwd 并由 loader 设为插件根（与 `backend.command` 的相对语义一致） | 后端在 cwd = 插件根下运行，相对路径可预期；有测试断言 cwd |

进度（2026-12-12）：M1.5、M1.7、M1.10 已落地；M1.6、M1.8、M1.9 待落地。
