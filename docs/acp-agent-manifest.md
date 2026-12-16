# ACP Agent 清单：设计规划与分期实现

> 状态：设计已定，未实现（2026-12-14）。本文只描述方案，不含代码改动。
> 相关：[`docs/acp-agent.md`](acp-agent.md)（现有 ACP 插件与槽位）、[`docs/local-verification.md`](local-verification.md)（验证配方）。

## 1. 目标与非目标

**目标**

1. 把 `crates/eb/src/agents.rs` 里硬编码的 4 槽位枚举换成数据驱动的清单。
2. 扫描本机（PATH + 已知目录）列出认识的 agent，Settings 可随时重扫。
3. 首次启动自动扫一次（纯 stat，零 spawn）。
4. 每条可**手动**握手验证。
5. 提供用户自建条目目录 `~/.evobuddy/agents.d`，让第三方 agent 不升级宿主也能接入。

**非目标**

- **不代替用户安装任何东西**（见 §2.1）。
- 不做 agent 安装器；官方 ACP registry 的 `distribution`（binary / npx / uvx 配方）只用于 CI 对齐。
- 不做会话浏览 / 恢复；不引入 Verre 代码；运行时零网络。
- 不在 `plugin.json` 里加 `agent` 贡献（那是插件契约级改动，见 §14）。

## 2. 已定决策

### 2.1 不代替用户安装

EvoBuddy 只**发现**和**驱动**已安装的 agent，绝不下载、安装或升级任何东西。

直接后果：

- **删除 pi 槽位的 `npx --yes pi-acp@0.0.34` 兜底**（`crates/eb/src/agents.rs:15` 的 `PI_ADAPTER_VERSION`、`:129-138` 的 `pi_adapter()`、`:239-244` 的 `the_pi_slot_names_the_pinned_adapter` 测试一并移除）。pi 槽位只在 PATH 上存在 `pi-acp` 时可用；否则 `installed()` 为假，Settings 显示提示文案（"未安装 pi-acp 适配器，请自行安装"），**不执行任何安装命令**。
- 清单里的 `min_version`（如 qodercli ≥1.1.111）只用于**提示**"需要升级"，升级由用户自己完成。**P0 落地时没有任何条目使用它**：qoder 的 1.1.111 是官方 registry 的当前发布版，不是实测下限——本机 qodercli 1.1.106 的 `--acp` 握手通过（2026-12-14），写死下限会把能用的安装判成不可用。真正的下限等 P3 握手验证攒到证据再填。
- 扫描器、首次启动、握手验证都不得触发下载。

### 2.2 移除写死的 per-slot 环境变量

删除 `EVOBUDDY_OPENCODE_BIN` / `EVOBUDDY_GROK_BIN` / `EVOBUDDY_JCODE_BIN` / `EVOBUDDY_PI_ACP_BIN`（`crates/eb/src/agents.rs:63-64` 的文档注释、`:86-98` 的 `program()` env 分支）。清单**没有** `env_override` 字段：程序路径只能来自清单条目本身（见 §3.3 的解析规则）。

这四个变量目前是本地验证配方把 fake ACP wrapper 塞进槽位的唯一注入点：

| 落点 | 内容 |
|---|---|
| `docs/local-verification.md:101`、`:116`、`:200` | 三条 fake ACP wrapper 配方（`/tmp/fake-acp-wrapper.sh`、`fake-acp-tailbusy.sh`、`fake-acp-tail-wrapper.sh`） |
| `docs/local-verification.md:406` | 探针配方对 pi 行的期望（`npx --yes pi-acp@0.0.34` / `EVOBUDDY_PI_ACP_BIN`） |
| `docs/acp-agent.md:32` | "任意 ACP agent"逃生口（`EVOBUDDY_OPENCODE_BIN=/path/to/acp-agent` + wrapper 脚本） |
| `docs/acp-agent.md:131` | 环境变量表里那一行 |
| `docs/acp-agent.md:296` | pi 的 npx / `EVOBUDDY_PI_ACP_BIN` 说明 |
| `docs/acp-agent.md:311` | fake wrapper 截图配方 |
| `docs/model-settings.md:20-27` | 示例 |
| `docs/status-and-roadmap.md:216` | 现状描述 |

**因此 `agents.d`（§5）从原计划的 P4 提前到 P0**：没有它，移除环境变量会让上面 4 条配方失去注入点。配方改写方式见 §12。

### 2.3 保留 `EVOBUDDY_ACP_AGENT`

它不是"写死到某个 agent"的变量，而是**一次性选择覆盖**（值为清单 id），并且是验证配方的承重件：

- `crates/eb/src/router.rs:64`（`RouterConfig::default()`）与 `:136-140`（设置后强制走 ACP 路由，压过 harness 的 Demo 强制）。
- `crates/eb/src/agents.rs:175`（`selected()` 优先读它）与 `:208`（`save()` 写入它）。
- 所有 `EB_ACP_PROBE` 配方与截图配方都依赖它。

若将来也要移除，需要另设计"选择哪个 agent"的机制（当前 `~/.evobuddy/acp.json` 的 `{"agent": id}` 与 Settings 单选已经是持久化选择，env 只是覆盖层）。**本设计不动它。**

同理保留：`EVOBUDDY_HOST_LD_LIBRARY_PATH`（`agents::external_env()`，AppImage 的 `LD_LIBRARY_PATH` 卫生，与 agent 无关）、以及插件级行为旋钮 `EVOBUDDY_ACP_AUTO_APPROVE` / `_DEBUG` / `_LOG` / `_AUTH_METHOD` / `_TIMEOUT_SECS` / `_TAIL_*`。

## 3. 数据模型

### 3.1 载体

`crates/eb/data/agents.json`，在 `crates/eb/src/agents.rs` 里用 `include_str!("../data/agents.json")` 载入，`OnceLock` 解析一次（`include_str!` 先例：`crates/eb/src/main.rs:89`）。表文件缺失会在编译期报错——这是有意的，不存在"静默退化成空清单"的运行时路径。

### 3.2 两档

- `agents`：进 Settings 单选与路由菜单（`acp:<id>`）。
- `candidates`：默认只在扫描结果里提示"已安装·未验证"，**默认不进菜单**。Verre 的 20 条预设先放这里，不必逐条真机实测。
  **2026-12-14 起有晋升**：`installed()` 为真的 candidate 会被追加进 `all()`（可路由、进菜单），`candidates()` 只返回没晋升的——详见 §6.1。

### 3.3 字段

| 字段 | 必填 | 说明 |
|---|---|---|
| `id` | ✓ | 稳定 id。`acp:<id>` 持久化在任务的 `agent_route` 里，**永不重命名** |
| `label` / `description` | ✓ | 菜单与 Settings 显示 |
| `commands` | ✓ ≥1 | **有序**候选：裸名走 PATH；含分隔符或绝对路径按原样；`~` 展开。第一个存在的胜出 |
| `args` | ✓ | 参数数组，可空 |
| `env` | ✗ | 额外环境变量（叠加 `agents::external_env()`）。P0 全留空，字段先占位 |
| `requires` | ✗ | `installed()` 额外要求可解析的命令（pi 槽要求 `pi` 在 PATH） |
| `home` | ✗ | 该 agent 在 `$HOME` 下的状态目录（`~/` 或绝对路径，**精确匹配、任一命中即可**）。声明了就必须有一个存在，否则条目**不可选中**（§3.6） |
| `min_version` | ✗ | 版本下限。**仅验证阶段使用**，检测阶段不 spawn |
| `hint` | ✗ | 纯展示文案（需要登录 / 需要升级 / 需要自行安装适配器）。**永不执行** |
| `source` | ✓ | `{kind: builtin\|registry\|user, id?}`；`registry` 带官方 registry id，供 CI 对齐 |

**没有** `env_override`（§2.2）、**没有** `fallback`（§2.1）。

解析规则（替代现有 `program()` + `resolve_command()`）：

```
resolve(entry):
  for candidate in entry.commands:
     path = expand_tilde(candidate)
     if path.is_absolute() || path.components().count() > 1:
         if path.is_file(): return path
     else:
         for dir in PATH: if (dir/path).is_file(): return dir/path
  return None            # 未安装
installed(entry) = resolve(entry).is_some() && all(resolve_name(r).is_some() for r in entry.requires)
```

与现有 `resolve_command()`（`crates/eb/src/agents.rs:151-165`）语义一致，只是把"env → home → PATH"换成"清单里的有序列表"，并保留"绝对路径 / 含分隔符按原样"这一条。现有三条 home 默认位置因此变成 `commands` 的第一项，行为不变。

**有意收紧的一处**：裸名字只查 `PATH`，**不查当前目录**——agent 的 cwd 是任务 workspace，workspace 里丢一个同名可执行文件就能顶替真正的 agent（现有 `resolve_command()` 有这个口子）。实测：只在 cwd 里存在的条目报未安装（探针 rc=1），把同一个目录放上 `PATH` 后握手通过（rc=0）。可执行位仍然不查（`is_file()` 口径），留给 P1 的 `usable()`（§6）。

### 3.4 示例

```json
{
  "schema_version": 1,
  "agents": [
    { "id": "opencode", "label": "opencode", "description": "opencode acp — local coding agent",
      "commands": ["~/.opencode/bin/opencode", "opencode"], "args": ["acp"],
      "source": { "kind": "registry", "id": "opencode" } },
    { "id": "grok", "label": "Grok Build", "description": "Grok Build — agent stdio",
      "commands": ["~/.grok/bin/grok", "grok"], "args": ["agent", "stdio"],
      "hint": "需要 Grok 登录", "source": { "kind": "registry", "id": "grok-build" } },
    { "id": "jcode", "label": "jcode", "description": "jcode acp — native ACP on the jcode daemon",
      "commands": ["~/.local/bin/jcode", "jcode"], "args": ["acp"],
      "source": { "kind": "builtin" } },
    { "id": "pi", "label": "pi", "description": "pi through the pi-acp adapter (pi has no ACP entry point)",
      "commands": ["pi-acp"], "args": [], "requires": ["pi"],
      "hint": "需要自行安装 pi-acp 适配器（EvoBuddy 不会代为安装）",
      "source": { "kind": "registry", "id": "pi-acp" } },
    { "id": "minimax-code", "label": "MiniMax Code", "description": "mcode acp — native ACP over stdio",
      "commands": ["~/.minimax-code/bin/mcode", "mcode"], "args": ["acp"],
      "source": { "kind": "registry", "id": "minimax-code" } },
    { "id": "qoder", "label": "Qoder CLI", "description": "qodercli --acp",
      "commands": ["~/.local/bin/qodercli", "qodercli"], "args": ["--acp"],
      "hint": "需要带 --acp 的 qodercli（本机 1.1.106 握手通过）；EvoBuddy 不代为安装或升级",
      "source": { "kind": "registry", "id": "qoder" } }
  ],
  "candidates": [
    { "id": "gemini", "commands": ["gemini"], "args": ["--acp"], "source": { "kind": "registry", "id": "gemini" } },
    { "id": "kiro", "commands": ["kiro-cli"], "args": ["acp"], "source": { "kind": "registry", "id": "kiro" } }
  ]
}
```

落地的 `crates/eb/data/agents.json` 与上例的 `agents` 一致（外加 2026-12-14 追加的
`github-copilot-cli` 与 2026-12-15 追加的 `codebuddy`、`devin`、`lingma`、`deepseek`、`antigravity`，见 §6.1），`candidates` 是 **10 条只作扫描提示的条目**
（claude-acp / codex-acp / gemini / cursor / kiro / goose / qwen-code / amp-acp /
cline / auggie），`min_version` 没有条目使用（见 §2.1 的说明）。其中
`claude-acp` / `codex-acp` 带 `requires`（宿主 CLI）与 `hint`（"EvoBuddy never
installs it for you"）；装好适配器后它们按 §6.1 的晋升规则自动变成可路由条目。

### 3.5 合并优先级

内置表 < `~/.evobuddy/agents.d`（同 id 覆盖，Settings 标注"被覆盖"）。`candidates`
默认不进菜单，但 `verified()` 为真的会被晋升（§6.1）。

### 3.6 `$HOME` 状态目录校验（2026-12-14，用户要求）

**问题**：裸名字只查 `PATH`，而 `PATH` 上任何同名程序都算命中——`grok`、`copilot`、
`gemini` 这类条目没有绝对路径兜底，重名可执行文件会被误判成"已安装"。

**做法**：条目可声明 `home`（该 agent 在 `$HOME` 下的状态目录），判定链变成：

```
installed(entry) = resolve(entry).is_some() && all(resolve_name(r) for r in requires)   # 能不能启动（不变）
home_ok(entry)   = entry.home.is_empty() || any(exists(expand_tilde(p)) for p in entry.home)
verified(entry)  = installed(entry) && home_ok(entry)                                    # 能不能确认就是它
```

- **精确路径，不做前缀/通配**：本机同时存在 `~/.opencodereview`、`~/.qodersec`、
  `~/.jcode-scratch-crosslink`、`~/.minimax-code-install-logs`，前缀匹配会把它们当成
  `~/.opencode` / `~/.qoder` / `~/.jcode` / `~/.minimax-code`。
- **只 `stat`，不 spawn、不写文件**，与扫描器同口径。
- `verified()` 门控两处：**Settings 的 radio**（未通过写 `home not found`）与
  **candidates 的晋升**。`launch()` / `find()` / `selected()` **不变**——已经选中的
  路由不会因为状态目录被删而失效，探针也仍可对未晋升条目握手（`agents::lookup`）。
- **未声明 `home` 的条目不做校验**（表格里写 `home: not declared`）。`agents.d` 的
  用户条目默认不声明，所以现有 fake-ACP 验证配方不受影响。
- **逃生口**：把该 id 在 `~/.evobuddy/agents.d` 里覆盖成不带 `home` 的条目即可跳过校验
  （表格会提示这一句）。
- **本机实测存在的声明**（11 条可路由 + 3 条候选；`antigravity` 声明了
  `~/.gemini/antigravity-cli`，但本机只装了 App 没装 CLI，故不计入，见 §6.1）：
  `~/.opencode`(+`~/.config/opencode`、
  `~/.local/share/opencode`)、`~/.grok`、`~/.jcode`(+App Support)、`~/.pi`、
  `~/.minimax-code`、`~/.qoder`(+App Support)、`~/.copilot`、`~/.codebuddy`、
  `~/.config/devin`、`~/.local/share/devin`、`~/.dsh`、
  `~/Library/Application Support/Lingma`、`~/.claude`(+`~/.local/share/claude`)、
  `~/.codex`(+App Support)、`~/.gemini`。**cursor / kiro / goose / qwen-code / amp-acp /
  cline / auggie 本机都没装，无证据故不声明**——写错路径会把真 agent 硬屏蔽，宁缺勿滥。
- 证据：临时 `HOME` + `PATH` 上放同名 `opencode` → 探针打印
  `home=missing (~/.opencode, ~/.config/opencode, ~/.local/share/opencode)`，Settings 该行
  `Installed yes / ACP support yes / Select: home not found`；在同一个 `HOME` 里建出
  `~/.opencode` 后变 `home=~/.opencode` 且 radio 出现。

## 4. P0：运行时表驱动化

### 4.1 `agents.rs` 新 API

```rust
pub struct AgentEntry { /* 反序列化自 JSON，Clone */ }
impl AgentEntry {
    pub fn id(&self) -> &str;
    pub fn label(&self) -> &str;
    pub fn description(&self) -> &str;
    pub fn launch(&self) -> Option<(PathBuf, Vec<String>)>;  // None = 未安装
    pub fn command(&self) -> String;                        // Settings 显示用
    pub fn installed(&self) -> bool;                        // 能不能启动
    pub fn home(&self) -> &[String];                        // 声明的 $HOME 状态目录
    pub fn home_found(&self) -> Vec<PathBuf>;               // 其中存在的
    pub fn home_ok(&self) -> bool;                          // 没声明 = 不校验
    pub fn verified(&self) -> bool;                         // installed() && home_ok()（§3.6）
}
pub fn all() -> &'static [AgentEntry];          // agents 档（含 agents.d 覆盖）+ 已晋升的 candidates
pub fn candidates() -> &'static [AgentEntry];   // candidates 档中**没晋升**的（§6.1）
pub fn find(id: &str) -> Option<&'static AgentEntry>;
pub fn lookup(id: &str) -> Option<&'static AgentEntry>;    // all() 再 candidates()，探针用
pub fn selected() -> &'static AgentEntry;       // EVOBUDDY_ACP_AGENT → acp.json → 表首项
pub fn save(entry: &AgentEntry) -> Result<(), String>;  // 仍写 {"agent": id} 并 set EVOBUDDY_ACP_AGENT
pub fn external_env() -> Vec<(String, String)>;         // 不变
pub fn reload_user_entries();                            // agents.d 重载（§5）
```

### 4.2 `router.rs`

- `use crate::agents::AcpAgent as AcpChoice` 改为 `AgentEntry`；`RouterConfig.acp: AcpChoice` → `String`（id）。`router.json` 本来就存 `config.acp.id()` 字符串（`crates/eb/src/router.rs:179`），**线上格式天然兼容**；`load()`（`:113`）遇到表里没有的 id 保持现状（回落默认）。
- 删除 `ACP_MENU` 常量（`:519-524`），菜单由 `agents::all()` 生成。索引布局不变：`["Default", acp×N, "dsh", "Custom Model"]`，`DSH_MENU_INDEX = N + 1`（`:525`）。
- `acp_config()`（`:213`）/ `acp_source()`（`:231`）收 entry；缓存键 `HashMap<AcpChoice, …>` → `HashMap<String, …>`（`:237`）；`start_in_route` / `start_in_context` 的 `route.strip_prefix("acp:")` 改为 `agents::find(id)`（`:333`、`:353`）。
- **`&'static str` 怎么保**：`Contribs.menus` 是 `Vec<(&'static str, Vec<&'static str>)>`（`crates/eb-api/src/contrib.rs:102`），宿主在 mount 后用 `router::menu_labels()` 覆盖 model 菜单（`crates/eb/src/host.rs:147-149`）。做法：表加载时把 route id / label 一次性 `Box::leak`（先例：`crates/plugins/eb-plugin-ext-loader/src/lib.rs:424`），`menu_labels()` / `route_for_menu()` 签名不变 → `agent.rs:562`、`composer.rs:465`、`host.rs:148`、`main.rs:600`、`shell.rs:659/706/4476` 六个调用点**零改动**。代价：`agents.d` 重载会再 leak 一次（每次 rescan 几百字节，有界）。若不接受，另开一个小 PR 把 `Contribs.menus` 改成 owned `String`（触及 eb-api、composer 插件、host、`composer.rs:283/669/713/722/773`、`sidebar.rs:450`，约 7 处）。
- 测试 `the_route_menu_lists_every_acp_slot`（`:498-512`）改为对 `agents::all()` 断言，保留 round-trip 与 `menu_index(Some("acp:gone")) == 0`。

### 4.3 `host.rs`

删除两处死代码：`acp_enabled()`（`:19`）与 `default_acp_agent()`（`:50`）——全仓库无引用（`--include=*.rs` grep 确认）。mount 顺序不变。

### 4.4 `main.rs`

`acp_probe()`（`:281`）改用 `agents::find`，未知 id 仍退出 2。

### 4.5 `settings.rs`

`acp_page()`（`:685`）拆成容器 + `fill_acp_rows(page, list)`，复用 `clear_children`（`:536`）+ `fill_model_rows` 模式；行内容不变（label / description / command / installed），新增 `hint` 文案与来源标记。

## 5. `~/.evobuddy/agents.d`（P0 的一部分）

**为什么在 P0**：见 §2.2——移除四个 `*_BIN` 后，它是验证配方与"任意 ACP agent"唯一的注入点。

- 目录 `~/.evobuddy/agents.d/*.json`，每文件一个条目（或 `{"schema_version":1,"agents":[...]}`）。
- 校验：id 字符集照 `crates/plugins/eb-plugin-ext-loader/src/manifest.rs:186` 的 `valid_id`；字段类型；未知字段忽略；**坏文件忽略并 eprintln**（照 `discover()` 的做法，`manifest.rs:293`）。
- **允许绝对路径**（`commands: ["/tmp/fake-acp-wrapper.sh"]`）：它与 `acp.json` / `router.json` / `credentials.json` 同级，属用户自有配置，**不需要** `inside_root` 那套包内包含校验（那是给第三方包的）。**不提供 env 覆盖目录**（`EVOBUDDY_PLUGIN_DIRS` 只在 debug 生效是安全先例，这里干脆不做）。
- 合并：内置表 < agents.d（同 id 覆盖）。读取时机 = 启动 + Settings 的"扫描"按钮顺带重载；重载时清 router 的 ACP 缓存（形状同 `set_acp` / `set_default` 的 retain/clear，`router.rs:263/273`）。
- 不动 manifest schema、能力协商、mount 顺序、supervisor、插件 enable/disable 语义。

## 6. P1：扫描器 + Settings 入口

新模块 `crates/eb/src/agent_scan.rs`：`pub fn scan() -> ScanReport`，**纯 stat、零 spawn**。

- **搜索目录**：PATH（仅绝对项）+ `~/.local/bin`、`/opt/homebrew/bin`、`/usr/local/bin`、`~/.npm-global/bin`、`~/.bun/bin`、`~/.cargo/bin`、`~/.local/share/pnpm`、`~/Library/pnpm`；env 驱动的 `NVM_BIN` / `FNM_MULTISHELL_PATH` / `BUN_INSTALL` / `CARGO_HOME` / `NPM_CONFIG_PREFIX` / `PNPM_HOME`；nvm `current/bin` + `alias/default` 解析、fnm `aliases/default/{bin,installation/bin}`、volta `bin` + `tools/user/platform.json`；Windows `%APPDATA%/npm`、`%LOCALAPPDATA%/pnpm`、注册表 PATH；**外加** `~/.minimax-code/bin`（本机实测，mcode 不在标准目录）。
- **`usable()`**：`!launcher(path) && is_file() && (unix: mode & 0o111 != 0)`。注意现有 `resolve_command()` 只查 `is_file()`、不查可执行位（`agents.rs:151-165`），检测口径会收紧——P1 验收要确认本机 6 条判定不变。
- **`launcher()` 黑名单**：`qoder`（bash 分发脚本，会 exec `qodercli` 或拉起 IDE）、VS Code 的 `copilot-shim`。qoder 条目本身用 `qodercli`，不依赖黑名单；黑名单防止扫描把分发脚本误报成 agent。
- **`ScanReport`**：`found: Vec<Found{id, tier: Agent|Candidate, origin}>`、`missing: Vec<String>`。**不 spawn `--version`**，版本门控留到 P3。
- **持久化**：`~/.evobuddy/acp.json` 新增 `"discovered": [{id, origin, at}]`，**不写可执行路径**（启动仍按清单解析，避免 acp.json 变成可篡改的启动命令源）。`"agent"` 键保持原样。
- **Settings UI**：ACP 页加"扫描 Agent"按钮 + 一行状态，照 `crates/eb/src/shell.rs:4322` 的"重新扫描" + `plugin_notice` + refresher 模式，扫完 `fill_acp_rows` 重绘。`candidates` 命中显示"已安装·未验证"，不可选（**落地时被 §6.1 的"一张表 + 候选晋升"取代**）。

### 6.1 2026-12-14 实际落地（用户要求提前做扫描 + 重扫按钮）

`crates/eb/src/agent_scan.rs` 已实现，Settings → Agent presets 顶部有
**Rescan this machine** 按钮和一行状态。落地时对上面设计的取舍：

- **纯 `stat`、零 spawn、不写文件**：`scan()` 只做 `fs::metadata`，没有
  `--version`、没有握手、没有 `acp.json` 的 `discovered` 落盘（用户只要求"显示 +
  能重扫"，持久化没有做）。
- **目录**：PATH（只取绝对项）+ `~/.local/bin`、`~/.opencode/bin`、`~/.grok/bin`、
  `~/.minimax-code/bin`、`~/.bun/bin`、`~/.cargo/bin`、`~/.deno/bin`、
  `~/.volta/bin`、`~/.npm-global/bin`、`~/.local/share/pnpm`、`~/Library/pnpm`、
  `/opt/homebrew/bin`、`/usr/local/bin`、`/opt/local/bin`、nvm
  `versions/node/*/bin`、fnm `node-versions/*/installation/bin`、env 驱动的
  `NVM_BIN` / `FNM_MULTISHELL_PATH` / `PNPM_HOME` / `BUN_INSTALL` / `CARGO_HOME` /
  `NPM_CONFIG_PREFIX` / `VOLTA_HOME` / `APPDATA` / `LOCALAPPDATA`。volta 的
  `tools/user/platform.json` 与 Windows 注册表 PATH 没做（前者是 JSON 解析，后者要
  调 Win32）。
- **`usable()` 收紧到可执行位，但只用于显示**：`installed()` / `launch()` 仍是
  `is_file()` 口径，所以口径收紧不会改变任何启动行为；本机 7 条判定不变。
- **没做 `launcher()` 黑名单**：清单里的命令名都是具体入口（`qodercli`、
  `copilot`），黑名单在本机只会带来误杀风险；真出现分发脚本再说。
- **`candidates` 命中口径**：它自己的 ACP 入口在盘上 → "Found at …（未验证）"；只有
  `requires` 的宿主 CLI 在盘上 → "宿主已装、缺适配器"。本机实测 `claude` /
  `codex` 属于后者（两者 `--help` 里都没有 acp）。
- **候选晋升（2026-12-14 追加，推翻上面"candidates 不可选"的设计）**：
  `merged()` 会把 `verified()` 为真的 candidate 追加进 `all()`——能起得来、且状态目录
  证明就是它的 agent 才该可路由、进 composer 菜单（`verified()` = `installed()` +
  §3.6 的家目录校验）；`candidates()` 相应只返回**没晋升**的，同一条目不会
  出现在两处。实测：临时 `HOME` + 假 PATH 上放 `claude-agent-acp` 与 `claude`，
  `EB_ACP_PROBE=claude-acp` 解析到该入口（`agents::lookup` 对未晋升条目也有效），
  Settings 里该行 Installed=yes / ACP support=yes 且 radio 可选。EvoBuddy 仍然
  **不替用户安装**适配器——只是装好之后不必再改清单。
- **一张表（2026-12-14 追加）**：ACP 列表改成 `gtk::Grid`，
  `Agent | Installed | ACP support | Select` 四列，所有条目（可路由 + 候选）同表；
  排序 = 可选 → 能启动但家目录未证实 → 在盘但无 ACP 入口 → 不在盘上，档内保持清单
  顺序。只有两列都 yes **且家目录校验通过**才给 radio，否则 `Select` 列写
  `not installed` / `no ACP entry point` / `home not found`
  （当前默认那行补 ` · current default`）。Agent 列多一行 `home: …`（§3.6）。
  radio 组带一个隐藏 leader：
  默认条目不可选时没有任何 radio 显示为选中（否则 GTK 会把组首画成选中，
  看起来像"已选了一个装不上的 agent"）。
- **新增可路由条目 `github-copilot-cli`**：`copilot --acp --no-auto-update`，
  本机 1.0.78 探针 rc=0（`name=Copilot`）。加 `--no-auto-update` 是因为 copilot
  默认会自动下载更新，而"不替用户升级"是硬约束。
- **2026-12-15 追加可路由条目 `codebuddy`**：`codebuddy --acp`（Tencent CodeBuddy
  Code CLI，npm 全局包 `@tencent-ai/codebuddy-code`，`codebuddy`/`cbc` 两个 alias
  同一入口），本机 2.190.0 探针 rc=0（`name=CodeBuddy Code`，`home=~/.codebuddy`）。
  未登录时 `initialize` 通过、`session/new` 返回 `Authentication required`。
  `source` 记 `builtin`（不在官方 registry 里）。
- **2026-12-15 追加可路由条目 `devin`**：`devin acp --process-model in-process`
  （Cognition Devin CLI，本机 `~/.local/bin/devin` 3000.16.16），探针 rc=0
  （`name=Devin Agent`；`initialize` + `session/new` 在真实 HOME 与空 HOME 下都通过）。
  `--process-model in-process` 沿用 Verre 的实测参数：默认 `daemon` 会拉起共享的
  后台守护进程，`in-process` 让 agent 只活在本进程内。官方 registry 的 devin 条目
  只写 `args: ["acp"]`，未含该参数。`home` 声明 `~/.config/devin` 与
  `~/.local/share/devin`（本机两者都存在）；`source` 为 registry `devin`。
- **2026-12-15 追加可路由条目 `lingma`（老版通义灵码 IDE，无 `lingmacli`）**：老版
  Linux 通义灵码（`/usr/share/lingma`，Cosy `lingma-agent` 0.11.4 框架）没有
  `lingmacli`，但 IDE 内 `aicoding-agent` 扩展通过本机 WebSocket
  （`<ideDataPath>/SharedClientCache/.info.json` 的 `websocketPort`；mac 为
  `~/Library/Application Support/Lingma`，Linux 为 `$XDG_CONFIG_HOME`/`~/.config` +
  `/Lingma`）向 `Lingma` 进程发 ACP 风格 JSON-RPC；每个 WS 文本帧内部还要再包一层
  LSP 的 `Content-Length: N\r\n\r\n{json}`。EvoBuddy 因此不新增 bin、不加依赖：
  主程序加无界面模式 `evobuddy lingma-bridge`
  （`crates/eb/src/lingma_bridge.rs`），manifest 用 `commands: ["{self}"]`
  （`agents.rs::resolve` 解析为当前可执行文件）+ `args: ["lingma-bridge"]`。
  桥接细节：
  - ACP `initialize` 由桥接本地合成（后端共享 WS 的 `initialize` 是语言客户端
    LSP initialize），其余 `session/*` 原样转发；
  - 首次 `session/new` 前用其 `cwd` 向后端发 LSP initialize
    （`workspaceFolders`）并等待响应，否则后端 `RefreshSlashCommand` 会因缺
    `WorkspaceInfo` panic；
  - `session/prompt` 缺 `_meta["ai-coding/request-id"]` 时补一个，并补
    `ai-coding/shell-type`；`session/cancel` 带入该会话最近一次 request-id；
  - 后端发给 IDE 的 `chat/*`、`snapshot/*`、`extension/register` 请求由桥接本地回
    `null`，其余服务端请求转发时改用高段代理 id（`9_000_000+`），避免与 EvoBuddy
    自己的请求 id 冲突；
  - WebSocket 握手按 RFC 6455 完整校验（状态行必须为 `HTTP/1.1 101`，
    `Upgrade: websocket`、`Connection: Upgrade` token、以及由请求 key 派生的
    `Sec-WebSocket-Accept`），分片消息按重组后的总字节数限制上限，单帧与累计
    超限都会中止桥接；分片未结束就收到新的 `0x1`/`0x2` 数据帧按 RFC 6455 §5.4
    直接报错；`Content-Length` 头累计（包括一次性到达的整块）超过 64 KiB 也会拒绝；
  - 只附着于本地已运行的 Lingma IDE，不启动 Lingma、不安装/升级；`home` 声明
    `~/.config/Lingma`、`~/.config/lingma`、`~/.lingma`、
    `~/Library/Application Support/Lingma`；mac 上的候选数据目录现在也扫描
    `~/.config/{Lingma,lingma}`、`~/.lingma` 与
    `~/Library/Application Support/{Lingma,lingma}`，与 manifest 的 `home` 对齐；
    可用 `--work-dir <dir>` 或 `--port <port>` 覆盖发现。
  - `commands: ["{self}"]` 在每台机器都解析到 EvoBuddy 自身二进制，因此不能用来
    证明 Lingma IDE 已安装：`home` 非空时 `installed()`、扫描 hit 与 Settings 的
    Installed/Select 列都额外要求 `home_ok()`（`self_present()`），否则显示
    `not installed`、不计入扫描摘要，也不会显示 `EVOBUDDY_ACP_EXPERIMENTAL=1`
    提示。
  - 本机实测（mac 0.11.4，IDE 未登录）：`EB_ACP_PROBE=lingma` rc=0，
    `initialize` + `session/new` 通过；`session/prompt` 在未登录时后端返回
    `user not login`，已登录的完整对话、工具/权限请求、取消与断开路径均未验证。
    因此 manifest 将 `lingma` 标为 `"experimental": true`：默认不出现 radio、
    不参与 candidate 晋升、不出现在 composer 路由菜单，`agents::selected()`、
    `router::load()`、`set_acp()`/`agents::save()` 与 `acp:` 路由查找都要求
    `selectable()`；Settings 的 Select 列显示
    `experimental — set EVOBUDDY_ACP_EXPERIMENTAL=1`。只有显式设置
    `EVOBUDDY_ACP_EXPERIMENTAL=1`（或 `true`）后才可选中，`EB_ACP_PROBE=lingma`
    仍可直接握手取证。
- **2026-12-15 追加可路由条目 `deepseek`（DeepSeek Harness）**：`dsh --profile acp`，
  与 Verre 内置条目同形（`args: ["--profile", "acp"]`；Verre 的 `acp_defaults`
  也是在缺省时补 `--profile acp`）。npm 包 `@deepseek-ai/dsh`（npm registry 查到时
  版本 0.3.0-rc.2，`bin` 为 `dsh`）；`home` 声明 `~/.dsh`（本机存在；Verre 同样以
  `DSH_HOME`/`~/.dsh` 为状态目录）；`source` 记 `builtin`（官方 ACP registry 当前
  46 条里没有它）。这是标准 ACP stdio 路径，与 Models 页的历史 `Dsh` 路线
  （`EB_AGENT=dsh`，依赖 `experiments/rutis-live-bridge` 和本地 rutis/dsh 工程）
  并存、互不影响。
  Desktop 应用自带 CLI（不要求 PATH 上有 `dsh`），因此 `commands` 先列
  `/Applications/DeepSeek Harness.app/Contents/Resources/runtime/cli/bin/dsh`
  和 `~/Applications/...`，最后才回退到 `dsh`。本机（Desktop 0.2.1-rc.3）
  实测 `EB_ACP_PROBE=deepseek` rc=0：解析到应用包内启动器，
  `initialize` 报 `name=deepseek-harness-acp`，standard ACP 能力集正常；
  以后 PATH 上有独立 `dsh` 时仍可被兜底使用。
- **2026-12-15 追加可路由条目 `antigravity`（Google Antigravity）**：官方 ACP 入口是
  Antigravity CLI 的 `agy acp`（stdio JSON-RPC，官方文档
  `https://antigravity.google/docs/cli/acp/`；ACP registry 条目 `antigravity-acp`
  1.5.29 以 `acp --process-per-session` 拉起分发的 `antigravity` 二进制）。`commands`
  先列安装脚本默认位置 `~/.local/bin/agy`，再回退到 PATH 上的 `agy`；`args` 用
  `["acp"]`（EvoBuddy 每个 task 自己拉起一份进程，不依赖 registry 的
  `--process-per-session`）；`home` 声明 CLI 状态目录 `~/.gemini/antigravity-cli`
  （`settings.json` 与 `log/acp-*.log` 所在，App/IDE 的 `~/.gemini/antigravity`
  是另一套目录，且官方说明 ACP 会话列表不包含 App/IDE 保存的会话，不能拿来当
  CLI 的 `home` 佐证）；`source` 为 registry `antigravity-acp`。
  **本机现状（2026-12-15）**：`/Applications/Antigravity.app` 2.39.0 已安装
  （含 `~/.gemini/antigravity` 与包内 `Resources/bin/language_server`），但
  `agy` CLI 尚未安装（`which agy` 无、`~/.local/bin/agy` 不存在、
  `~/.gemini/antigravity-cli` 不存在），所以**尚未做 `EB_ACP_PROBE=antigravity`
  握手实测**；仅装 App 不会让该条目变为 verified。CLI 需由用户自行安装
  （`curl -fsSL https://antigravity.google/cli/install.sh | bash`），EvoBuddy
  不代装；装好并至少登录一次后再跑探针补实测记录。
- **WorkBuddy 进不了清单（2026-12-15 实测）**：`WorkBuddy.app`（5.9.3）与
  `WorkBuddy AI.app`（5.12.4）只在 `app.asar.unpacked/cli/` 里带内部 CLI
  （`@genie/agent-cli` 2.165.0 / 2.181.0），并且只发了 `dist/codebuddy-lite-wb.mjs`
  一个 bundle：`--acp` 直接跑报 `Cannot find module '../dist/codebuddy'`
  （headless / full bundle 没打包），加 `CODEBUDDY_FORCE_LITE_WB_BUNDLE=1` 后静默
  退出（rc=0）。它是给 WorkBuddy 宿主用 `CODEBUDDY_CONFIG_DIR` 等 env 拉起的
  sidecar，不是对外的 ACP stdio 入口——没有可进清单的命令。

## 7. P2：首次启动触发

- **标记**：`~/.evobuddy/acp-scan.json`（不存在 = 首次）。**不能**用 `tasks.json` 判据（本机 tasks.json 早就有，而 acp.json 从没写过）。
- **触发点**：`build_ui`（`crates/eb/src/main.rs:569`）里 `Host::mount()` 之后，GTK 主线程，纯 stat、毫秒级；写标记后不再触发。
- **UX**：静默扫描 + ACP 页顶部一行"首次扫描：发现 N 个 agent"，不弹窗。

## 8. P3：手动握手验证

- 每行"握手验证"按钮 → 复用插件侧 `AcpAgent::probe(&self, workspace)`（`crates/plugins/eb-plugin-acp-agent/src/lib.rs:241`：spawn + `initialize` + `session/new` + `DenyAll`，drop session 即杀子进程，**不发 prompt、不耗 token**）。
- **必须离开 GTK 线程**（插件侧 `REQUEST_TIMEOUT` 120s）：走 `AgentRuntime` 工作线程 + channel 回主循环刷新。
- 版本门控：`<program> --version`，5s 超时（std 无 `wait_timeout` → 看门狗线程 + `kill`），与 `min_version` 比较；不足时显示 `hint`，**不自动升级**。
- 结果缓存进 acp.json：`"verified": {id: {name, at}}`，避免每次启动 spawn。

## 9. 上游对齐（CI，非运行时）

`scripts/check-acp-registry.mjs`：读 `data/agents.json` 里 `source.kind == "registry"` 的条目，与 `https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json` 比对版本与分发方式，漂移则开/更新 issue，每周 cron。明确 registry 的 `distribution` 是**安装配方**，不是检测源；本设计**不使用**它安装任何东西。

## 10. 分期实施建议

| 期 | 内容 | 依赖 | DoD（验收） | 明确不要做 |
|---|---|---|---|---|
| **P0** | 数据表 + 表驱动化 + `agents.d` + 删四个 `*_BIN` + 删 pi npx 兜底 + 删死代码 + 改写受影响配方 | — | 4 槽行为不变（pi 槽在未装 `pi-acp` 时显示未安装）；`EB_ACP_PROBE` 配方退出码语义不变；改写后的 fake wrapper 配方能跑通；workspace 单测全绿；旧 `acp.json` / `router.json` 可读；`menu_index("acp:gone") == 0` | 不加扫描、不改 UI 结构、不动 `plugin.json`、不联网、不下载 |
| **P1** | 扫描器 + Settings 按钮 + acp.json `discovered` | P0 | 扫描全程零 spawn（`ps` / 日志佐证）；本机扫出 opencode / grok / jcode / mcode / qodercli（pi 取决于是否装了 `pi-acp`）；exec 位口径收紧后判定不变 | 不 spawn `--version`、不自动握手、不写可执行路径 |
| **P2** | 首次启动标记 + 触发 | P1 | 删标记重启只扫一次；耗时 < 100ms；标记存在时不触发 | 不弹窗、不阻塞启动 |
| **P3** | 手动握手 + 版本门控 + 缓存 | P1 | 新条目握手结果写进 `docs/acp-agent.md`；按钮在 GTK 线程外跑；qodercli 显示升级提示 | 不自动探测、不自动升级、不自动安装 |
| **P4** | CI 漂移巡检 | P0 | 脚本在 CI 跑通；人为改一个版本号能开出 issue | 运行时不联网 |

**节奏**：P0 单独一个 PR（它同时是重构 + 移除 + 配方改写，最需要独立 review）；P1+P2 一个 PR；P3 一个 PR；P4 单独。每期结束跑 workspace gate（**不要**在容器 leg 运行时跑），不要 `cargo fmt`。推送 / 开 PR 前先确认。

## 11. 测试与验证策略

- **单测**：表 schema（id 唯一、`commands` 非空、`source.kind` 枚举、每个 `agents` 条目能构造出 `AcpConfig`）；解析规则（有序列表、`~` 展开、绝对路径、PATH 命中、`requires` 语义）；`usable()` 的 exec 位与 launcher 黑名单；扫描器对临时 PATH 的 found / missing；agents.d 合并优先级与坏文件忽略；`selected()` / `save()` 对旧 `acp.json` 的兼容。
- **既有护栏必须保持绿**：`agents.rs` 现有 3 个单测（按表改写；`the_pi_slot_names_the_pinned_adapter` 随 npx 兜底一起删除）、`router.rs` 的 `the_route_menu_lists_every_acp_slot`。
- **手工 recipe**：`EB_ACP_PROBE` 对 opencode / grok / jcode 复跑（退出码 0/1/2 语义不变）；pi 槽在未装 `pi-acp` 时应报"未安装"而不是去 npx；新增 mcode / qodercli 各跑一次并把结果写进文档。
- **Kylin kit**：P0–P4 都不新增 backend 进程，`backend_children=1` / `backend_cmds=[…]` 断言不受影响，**无需重跑 kit**。

## 12. 连带文档修改清单（P0 内完成）

| 文件 | 需要的改动 |
|---|---|
| `docs/acp-agent.md:26-28` | pi 启动说明：删掉 `npx --yes pi-acp@0.0.34` 兜底，改为"需自行安装 `pi-acp`" |
| `docs/acp-agent.md:32` | "任意 ACP agent"逃生口：从 `EVOBUDDY_OPENCODE_BIN` 改为 `~/.evobuddy/agents.d` |
| `docs/acp-agent.md:131` | 环境变量表删除四个 `*_BIN` 那一行 |
| `docs/acp-agent.md:293-296` | pi 的 npx / `EVOBUDDY_PI_ACP_BIN` 段落改为"不代为安装"说明 |
| `docs/acp-agent.md:311` | fake wrapper 截图配方改用 `agents.d` |
| `docs/acp-agent.md` 探针表 | pi 行需重测（未装 `pi-acp` 时该槽位不可用） |
| `docs/local-verification.md:101/116/200` | 三条 fake wrapper 配方改为 `agents.d` 条目 + `EVOBUDDY_ACP_AGENT=<新 id>` |
| `docs/local-verification.md:406` | 探针期望：删掉 `npx --yes pi-acp@0.0.34` 与 `EVOBUDDY_PI_ACP_BIN` |
| `docs/model-settings.md:20-27` | 删除 `*_BIN` 示例 |
| `docs/status-and-roadmap.md:216` | 更新现状描述 |

配方改写模板（替换 `EVOBUDDY_ACP_AGENT=opencode EVOBUDDY_OPENCODE_BIN=/tmp/fake-acp-wrapper.sh`）：

```bash
cat > ~/.evobuddy/agents.d/fake-acp.json <<'EOF'
{ "schema_version": 1, "id": "fake-acp", "label": "fake ACP",
  "commands": ["/tmp/fake-acp-wrapper.sh"], "args": ["acp"],
  "source": { "kind": "user" } }
EOF
EVOBUDDY_ACP_AGENT=fake-acp EVOBUDDY_ACP_AUTO_APPROVE=1 EB_ACP_DEMO=1 ...
# 用完记得删掉这个文件，否则它会一直出现在菜单里。
```

## 13. 风险与回滚

| 风险 | 缓解 |
|---|---|
| 移除 `*_BIN` 让 4 条验证配方失效 | `agents.d` 同批落地（§5），配方同批改写（§12），P0 DoD 要求改写后的配方跑通 |
| 移除 pi npx 兜底让 pi 槽在未装适配器时不可用 | 这是"不代替用户安装"的直接后果；Settings 显示 `hint`，文档同步；P0 验收显式记录本机是否有 `pi-acp` |
| 表驱动化漏改调用点 | 保持 `menu_labels()` / `route_for_menu()` 签名不变；`cargo check` + 全量单测 + 探针配方 |
| 菜单索引漂移（`agent_route` 按字符串持久化，UI 按索引） | 索引布局不变；round-trip 单测覆盖全索引 |
| leak 的字符串（agents.d 反复重载） | 有界；或改 owned `String` 的独立小 PR |
| exec 位口径收紧导致误判"未安装" | P1 验收对本机条目逐一确认；必要时保留 `is_file()` 兜底并打日志 |
| 删表不是运行时回滚路径（`include_str!` 编译期报错） | 回滚靠 `git revert` 每期的独立 commit |

## 14. 未决项

1. `&'static str`：一次性 leak（建议，零调用点改动）/ 把 `Contribs.menus` 改成 owned `String`。
2. Verre 那 20 条预设：进 `candidates` 只作扫描提示（建议）/ 完全不进 / 全进 `agents`。
   → **2026-12-14 已按"进 candidates"落地**：10 条 registry 条目进 `candidates`；
   `github-copilot-cli` 因为本机握手实测通过而进 `agents`。同日追加**晋升规则**：
   `installed()` 为真的 candidate 自动进 `all()`（§6.1），所以"不可选"只针对
   还没装适配器的那些，不再是永久属性。
3. `agents.d` 是否允许覆盖内置 id：允许 + Settings 标注（建议）/ 拒绝。
4. 是否也给 `EVOBUDDY_ACP_AGENT` 找个非 env 的替代（当前保留，见 §2.3）。
5. `plugin.json` 的 `agent` 贡献（让第三方插件自带 agent）：**本设计不做**。它要动 manifest schema、能力协商、mount 顺序（router 在插件 mount 之前创建）、router 缓存失效、插件 enable/disable 与运行中回合的耦合、env 信任面与 kit 证据；而且 ext 协议里没有"答题"概念，非 ACP 的第三方 agent 需要跨进程 `AnswerSource` 桥接。留待真有需求时单独立项。
