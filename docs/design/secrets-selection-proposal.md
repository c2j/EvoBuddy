# EvoBuddy#78 阶段 A 提案：secrets 代管 keyring crate 选型与依赖预算

状态：提案（随实施波次提交评审） · 日期：2026-12-20
关联：c2j/EvoBuddy#78（P3）· 前置设计：`docs/design/secrets-custody-design.md`（owner 裁决 ee20f40 §9）
基线：`origin/main` = `f91bdd8`

---

## 0. 结论（TL;DR）

**选定 `keyring-core` 1.1.0 + 按平台 target-gated 的官方 store crate**：

| 平台 | crate | 版本 | 备注 |
| :-- | :-- | :-- | :-- |
| 全平台（seam） | `keyring-core` | 1.1.0 | Trait + Entry + 错误模型 + 内置 mock store（测试用） |
| macOS | `apple-native-keyring-store` | 1.0.3，feature `keychain` | 依赖 `security-framework` 3.7（legacy keychain，全应用可用） |
| Windows | `windows-native-keyring-store` | 1.1.0 | 依赖 `windows-sys` 0.61（**已在 lockfile**）、`regex`、`byteorder` |
| Linux | `zbus-secret-service-keyring-store` | 1.0.1，feature `crypto-rust` | 依赖 zbus 栈（纯 Rust，无系统库；session 加密走纯 Rust crypto——该 store 默认**不**启用任何 crypto 后端，不选则编译失败；openssl 变体需系统库，不取） |

辅助：`zeroize` 1.x（全平台，内存擦除；设计 §5「与任一方案一起评估」）。

**不是**旧 `keyring` 门面 crate：现行 `keyring` crate 会把全部平台 store 的依赖**不加区分地拖进
每个目标**（实测 union 118 包），而 `keyring-core` + target-gated store 与 owner 裁决 §9.3 的
「keyring 统一门面优先」同一生态、同一维护主体（open-source-cooperative/keyring-rs），只是把
门面按平台拆开——这正是裁决预设的「依赖预算控制」形态。

## 1. 候选对比

### 1.1 对比表

| 候选 | 维护活跃度 | 平台覆盖 | 依赖树体积（实测） | audit 记录 | 主要风险 |
| :-- | :-- | :-- | :-- | :-- | :-- |
| **`keyring-core` + 官方 store crate（选定）** | 活跃：keyring-rs 2025 年转入 open-source-cooperative 维护，core 1.1.0 / store 系列持续发版；crate 生态周下载量 core 约 51M、apple store 约 6.8M、windows store 约 7.0M、zbus store 约 7.5M（crates.io 反向依赖计数，2026-12-20 查询） | macOS / Windows / Linux 三平台各有官方 store；mock store 内置 | 见 §2：macOS 编译面 +6、Windows +4、Linux +41（包名 union 47） | 本 crate 无内置 audit；audit 由本设计 §4 在宿主层实现（fail-closed JSONL） | 生态 2025 年大重构（v1→core+store），文档/示例仍在迁移期 |
| `keyring` 门面（现行 1.x/4.x 包装） | 同上主体维护 | 同上 | **每目标 union 118 包**（所有 store 都进编译面） | 同上 | 依赖预算明显劣于 core + store；无额外收益 |
| `secret-service`（直用） | 维护中但活跃度低于 zbus 系 | 仅 Linux | 中（zbus） | 无 | 只覆盖一平台；另两平台需自研分支（裁决 §9.3 要退「平台自研薄层」才考虑） |
| `dbus-secret-service-keyring-store` | 维护中 | 仅 Linux | 中 | 无 | 依赖 libdbus C 库（pkg-config），构建面引入系统依赖；不如 zbus 纯 Rust |
| `linux-keyutils-keyring-store` | 维护中 | 仅 Linux | 轻 | 无 | 持久性不保证跨重启/会话（设计 §5 已否决作唯一后端） |
| `security-framework`（直用） | 活跃（gurgunp?/servo 维护） | 仅 macOS | 轻（+2） | 无 | 只覆盖一平台；keyring-core 的 apple store 底层就是它 |
| `windows` crate `Win32::Security::Credentials` 直用 | 活跃 | 仅 Windows | 轻（已在 lockfile） | 无 | 只覆盖一平台；keyring-core 的 windows store 底层就是它 |
| 加密文件自研（AEAD+KDF） | — | 全平台 | 中 | 自研 | 根密钥仍需 keyring 或口令（设计 §5 已否决单独使用；本设计默认无回落，无存在空间） |

### 1.2 维护与供应链要点

- 生态主体：open-source-cooperative/keyring-rs（原 hwchen/keyring-rs 同一批维护者承接），
  issue/PR 响应正常，2025-2026 年持续发版（core 1.0→1.1，store 系列随行）。
- 安全记录：未发现已登记的 RustSec advisory 针对 keyring-core / 三个平台 store
  （查询 rustsec.org 2026-12-20）；zbus 历史上有过 advisory（RUSTSEC-2024-XXXX 系列，
  均已修复版本），锁定最新 zbus 即规避。
- 许可证：MIT/Apache-2.0 双许可（core 与三家 store 均是），与仓库 `license = "MIT"` 分发兼容，
  无 libsecret 的 LGPL 合规负担。
- MSRV：keyring-core 1.85（= 工作区 floor）；zbus-secret-service-store 1.88。工作区无
  rust-toolchain 钉版（Cargo.toml 注明「Not a pin」），仅 Linux 目标的**实际构建**需要 ≥1.88
  工具链——macOS/Windows 不受影响。此点记入已知影响。

## 2. Cargo.lock 增量预估（已实测两轮：/tmp 探针 + 仓库内实际解析）

方法：/tmp 临时工程以与仓库同 registry 解析四个目标依赖，`cargo tree --prefix none -e no-dev`
对比当前 lockfile 319 个包名；实施后在仓库内以实际 `Cargo.lock` 复核（以仓库内数字为准）。

### 2.1 新增包名 union：64（仓库内实测；+20% lockfile 包名总量）

Cargo.lock 记录**所有目标**的依赖，故含 Linux/Windows 分支与 dev-deps；单平台编译面只含
自己那份。按归属：

| 归属 | 包名 | 明细 |
| :-- | :-- | :-- |
| 全平台 | 2 | keyring-core、zeroize |
| macOS 编译面 | 3 | apple-native-keyring-store、security-framework、security-framework-sys（core-foundation 系已在 lock） |
| Windows 编译面 | 3 | windows-native-keyring-store、byteorder、regex（windows-sys 0.61 已在 lock） |
| Linux 编译面 | ~49 | zbus-secret-service-keyring-store、zbus、zbus_macros、zbus_names、zvariant(+derive/utils)、zcheapstr、secret-service、async-*（broadcast/channel/executor/io/lock/process/recursion/signal/task/trait）、atomic-waker、blocking、concurrent-queue、endi、enumflags2(+derive)、errno、event-listener(+strategy)、hybrid-array、num(+bigint/complex/integer/iter/rational)、ordered-stream、piper、polling、rustix、serde_repr、signal-hook-registry、以及 crypto-rust 带入的 aes、cbc、cipher、cmov、block-padding、inout、hkdf、hmac、const-oid、ctutils、cpubits |
| lock 层记录（非本平台编译面） | 7 | hermit-abi、linux-raw-sys（rustix 平台分支）、uds_windows（zbus Windows 分支）、tempfile（store dev-deps，仅测试）等 |

### 2.2 与 crates/eb 现有依赖的冲突评估（已按仓库内实际解析复核）

- /tmp 探针解析零冲突；仓库内实际 `cargo update`（实施后）同样零冲突、零降级：新树与现有
  lock 共享 log/bitflags/libc/memchr/aho-corasick/windows-sys 0.61/core-foundation 等且版本
  兼容（bitflags 2.x、libc 0.2 系）。
- `regex` 门面 crate 是新增的（ripgrep 系只用 regex-automata/-syntax），仅 Windows 目标引入。
- 结论：**无版本冲突**；预算增量 macOS 编译面 +3、Linux +49，后者是唯一显著项——见 §2.3。

### 2.3 Linux zbus 树的预算声明（是否触发上报线）

Linux +49 包名（编译面 ~115 包，含 crypto-rust 的纯 Rust 加密层）是本提案最大的增量，但：

1. 仅 Linux 目标（`cfg(target_os = "linux")`），macOS/Windows 构建完全不受影响；
2. 纯 Rust、无系统库、无许可证负担；
3. owner 裁决 §9.3 已预判「Linux 侧常带 D-Bus/zbus 栈」并方向采纳 keyring 系；
4. 若未来要缩，把 Linux 退成「无后端=不可用」（fail-closed）只需删一个 target 依赖行，
   不动架构。

判断：**未触发**「显著超 crates/eb 现有量级」的上报线（64/319 ≈ 20% lockfile 包名 union，
且 ~77% 在单一 Linux 目标）。如实声明，供终审复核。

## 3. 失败策略实现要点（设计 §2 的落地）

1. **错误映射**（keyring-core `Error` → 设计 §2.2 错误码）：

   | keyring-core Error | SecretsError | 设计码 |
   | :-- | :-- | :-- |
   | `NoEntry` | NotFound | `secrets_not_found` |
   | `NoStorageAccess` | Locked | `secrets_locked` |
   | `PlatformFailure` / `NotSupportedByStore` / store 构造失败 | Unavailable | `secrets_unavailable` |
   | `TooLong` | TooLarge | `secrets_too_large` |
   | 其余（BadEncoding/BadDataFormat/Invalid/…） | Backend | `secrets_backend_error`（不回显后端原文） |

   `unavailable` 与 `not_found` 是两个独立错误码（设计 §2.1），有探针断言。
2. **fail-closed，无明文回落**：实现中不存在任何明文文件/内存持久化路径（选项 A，裁决 §9.1）。
   后端不可用 = 能力不可用，探针注入不可用后端验证「报错非静默明文」；并做变异验证
   （临时植入明文回落 → 探针必须变红 → 还原）。
3. **审计先持久化**：put/delete/clear 先落审计（声明 intent）再改后端——审计写失败则
   **变更根本不发生**；get 先读后端、落审计、审计成功才把值交出——不存在无痕读取
   （设计 §4.1）。审计写失败 = 该次操作失败。
4. **条目信封**：物理值 = `EVBS1`（magic+format_version=1）+ 后端标识字节 + payload。
   读取时版本未知/不识别 → 拒绝（`secrets_backend_error`），不猜（设计 §3.5）。这是
   §3.4 迁移语义（只读迁移窗口、幂等键、失败即停、旧条目保留一个发布周期）的 v1 落点；
   迁移机制本身不在本波次实现，语义按设计 §3.4 文档化。
5. **大小上限**：`TooLong` 映射 `secrets_too_large`；另有宿主侧 1 MiB 硬上限防异常写入。

## 4. 生命周期与隔离语义（文档化落点）

- 卸载/禁用：密钥**保留**；清除是独立显式动作（`session.clear` / 宿主侧
  `clear_namespace`，审计 `secrets.clear`，设计 §3.1–3.2、裁决 §9.2）。宿主 UI 接线
  （Plugins 页「清除该插件密钥」+ 二次确认）属后续波次，本波次提供存储层动作与审计。
- keyring 后端随宿主升级迁移：设计 §3.4 六步语义为权威文档；本波次落地 v1 信封
  （format_version + backend 标识随值持久）。
- 命名空间：折叠/校验/保留名单/单点拼装/`secrets_denied` 不回 `not_found`
  （存在性预言机），按设计 §1.2–1.4 实现。
- **隔离边界声明（沿用设计 §6 原文口径）**：保证限于「经受控 secrets RPC 的读写路径」；
  不构成对全权后端进程的系统级隔离。跨命名空间探针注明该限制。

## 5. 新增公开 API 清单（AGENTS.md §6，供复审确认）

`crates/eb-api/src/secrets.rs`（新增模块，依赖仅 +keyring-core/zeroize/平台 store）：

- `SecretsError`（enum，7 变体 = 设计 §2.2 错误码）
- `SecretBackend`（trait：put/get/delete/list_accounts/backend_id）
- `KeyringBackend`（keyring-core 实现；`with_store` 可注入任意 CredentialStore，测试用 mock）
- `default_backend()`（按平台装配官方 store；未知平台 → Unavailable）
- `SecretsStore`（new / session / clear_namespace）
- `SecretsSession`（put/get/delete/list/clear；ns 在构造时由宿主从登记表 id 派生绑定）
- `canonical_namespace` / `canonical_name` / `namespace_collisions`
- `handle_secrets_request`（**预留 RPC 层入口**：宿主传 session id，参数含 `ns` 一律拒绝；
  EvoPlugin-Spec#2 阶段二授权面在此之上接线，本波次不开通插件 RPC 授权）

新增依赖：见 §0；不改任何既有公开 API；不触碰 `crates/eb-kernel` 等冻结边界。

## 6. 验收映射

| 验收项 | 落点 |
| :-- | :-- |
| 插件 A 经预留 RPC 层无法读插件 B 条目（限于 RPC 层） | 跨命名空间探针（session 绑定 + 物理 key 含 ns + 参数禁 `ns`） |
| keyring 不可用注入 → 报错非静默明文 | 不可用后端注入探针 + 明文回落变异验证 |
| 审计行含元数据不含密钥值 | 审计探针（字段白名单 + 值/派生字段禁入断言） |
| `cargo test --workspace` 全绿（只增不减） | 本地全量复跑 |
