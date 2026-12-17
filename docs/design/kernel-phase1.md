# FEAT#55 第一阶段技术设计：运行基座（eb-kernel）

状态：设计定稿（配套实现：`crates/eb-kernel`） · 日期：2026-12-16
关联：#42（ACP session 续接）、#44（子进程树清理）、#45（调度/ACP 缺陷基线）、#54（Artifact V1，文件身份/授权预览）

本文把 issue #55 的 P0.1–P0.4 契约落到可实施的接口级设计。实现载体是新 crate
`crates/eb-kernel`：不依赖 GTK/glib/rutis，依赖仅 `serde`/`serde_json`，可在无显示环境运行。
「现有聊天接入统一服务」不在本阶段范围（等 #54 合并后另行实施），本文只给出迁移点清单。

## 0. 现状基线与复用/迁移点

| 现有代码 | 现状 | 本阶段处置 |
|---|---|---|
| `crates/eb/src/state.rs` | `tasks.json`/`workspaces.json` 整文件 JSON 覆写，无原子写、无事件日志 | 内核自带原子快照 + 追加式事件日志；聊天 tasks.json 迁移留待接入阶段 |
| `crates/eb/src/agent.rs` `Runner`/`launch_turn`/`pump_dispatches`/`cancel` | GTK 主线程驱动；`cancel()` 只取消当前打开 task（#45-A4）；`pump_dispatches` 取数组序第一个 queued（#45-A5）；dispatch 先 `mark_started` 再异步启动，无「先持久化意图」 | 内核 `Kernel::dispatch` 先持久化 `Dispatch{Intent}` 再调工厂；队列公平性与 FIFO 属第二阶段 |
| `crates/eb/src/agent.rs:283` `AllowPlan` | 计划批准后所有工具调用自动选 allow——P0.3 明确禁止静默继承 | 内核审批模型按授权范围+有效期+版本；迁移时 `AllowPlan` 不带入，历史批准无范围记录 → 需重新确认 |
| `crates/plugins/eb-plugin-acp-agent` | `AnswerSource` 实现：initialize→session/new→session/prompt；握手保存 `agentCapabilities`（loadSession/sessionCapabilities 等）；`AcpHandle::cancel` 发 `session/cancel`；cwd 变化丢弃重建 session（#45-A3）；watchdog 按静默超时杀直接子进程（#44） | 能力声明协议直接消费其 `agentCapabilities`；worker 句柄复用其取消语义；session 续接依赖 #42 先落地；进程树清理由 #44 先修复（见 §10） |
| `crates/eb/src/process_supervisor.rs` + `eb-api/src/process.rs` | 宿主侧唯一 `ProcessSupervisor`：进程组/job object 级联清理、stderr 排水、`poll_managed` 活性查询 | 内核 worker 句柄在宿主接入时委托给它；内核自身不实现进程组（保持无平台依赖），`WorkerHandle::poll_exit` 语义与 `poll_managed` 对齐 |
| `crates/eb/src/bridge.rs` | dsh live bridge：`ACTIVE_SESSION` 全局单会话、`/session/*` HTTP | 属「单任务 dsh route」专用通道，不是统一执行入口；接入阶段改为内核 worker 的一种 Agent 实现 |
| `crates/eb/src/schedule.rs` | 计划-审批-派发串行调度；崩溃中途 plan item 静默丢弃（#45-A1） | Scheduled 迁移属第三阶段；内核 Dispatch/幂等键为其准备身份映射 |

## 1. 服务所有权与唯一状态所有者（P0.1）

### 1.1 模型

同一数据目录（`~/.evobuddy/kernel/`，可用 `EVOBUDDY_KERNEL_DIR` 覆盖）只有一个有效
**状态所有者（Owner）**。Owner 是 `Kernel` 实例；GTK、CLI、MCP 都是**客户端**，
通过会话句柄连到同一个 Owner，不各自持有状态。

### 1.2 锁与选举

```rust
// crates/eb-kernel/src/owner.rs
pub struct OwnerInfo {
    pub owner_id: OwnerId,        // 本次启动的随机身份（非 pid，防 pid 复用误判）
    pub pid: u32,
    pub started_at_ms: u64,
    pub protocol_version: u32,
}

pub enum AcquireError {
    Conflict { existing: OwnerInfo },   // 锁被活着的所有者持有（或死活无法确认）
    Io(std::io::Error),
}

pub fn acquire(dir: &Path) -> Result<OwnerGuard, AcquireError>;
pub fn inspect(dir: &Path) -> Option<OwnerInfo>;   // 只读查询现有所有者
```

机制：`owner.lock` 用 `create_new(true)`（`O_EXCL`）原子创建，内容为 JSON
`OwnerInfo`；`Drop` 时删除。第二次 `acquire` 得到 `Conflict{existing}`，调用方把
`existing` 呈现给用户（"服务已在运行，pid=…, 启动于 …"），**不得**降级为第二个派发者。

陈旧锁：`OwnerInfo` 记录 `pid` + `started_at`；`acquire` 冲突时用
`kill(pid, 0)`（Unix）/ `OpenProcess`（Windows，骨架阶段先实现 Unix，Windows 走
`wait` 语义由宿主 supervisor 补齐）核对。进程已死 → **原地接管**：删除锁文件并重试一次
`create_new`（`acquire` 不向外返回 `Stale` 变体；并发启动者若赢得重试仍得到
`Conflict`）。**核对不确定（权限不足等）按 Conflict 处理**，不猜。

### 1.3 所有者崩溃后的新所有者核对流程

`Kernel::open` 顺序：

1. `owner::acquire`（含陈旧接管）
2. `Store::open` 读快照 + 事件日志尾部校验（损坏 → `StoreError::Corrupt`，不静默当空）
3. **遗留资源核对（reconcile）**：扫描非终态 `Dispatch`/`Worker` 记录（§5）
4. reconcile 结果写入事件日志（`OwnerReconciled` 事件），再对外提供服务

reconcile 规则（第一阶段，保守）：

- `Dispatch` 处于 `Intent/Starting/Running/CancelRequested/CancelUnconfirmed` →
  **一律转 `NeedsReview`（待核查）**，不自动重派、不自动结算、不自动释放额度。
  原因：内核崩溃后无法区分「spawn 未发生」与「spawn 已发生但记录未写」，
  且 worker 可能仍持有文件/网络副作用。
- `Worker` 非 `Exited` → `ExitUnconfirmed`，进入核查清单；能通过
  `WorkerHandle`/宿主 `ProcessSupervisor::poll_managed` 确认退出的才记 `Exited`。
- 其 `Run` 的控制会话已随旧所有者消失 → Run 保持 `Active` 但**冻结新派发**
  （`dispatch` 返回 `Frozen{run}`），由新控制会话 `resume_control` 采纳后
  以 `resolve_review` / `cancel_run` 收尾。**不得**默认恢复并继续产生新操作（P0.1）。
  第一阶段不提供独立的 `retire_run` 入口。
- `PendingApproval`：控制会话已失效的 → `Invalidated`；观察会话产生的仍有效
  （见 §6）。

正常 `shutdown()`：先把所有 `Active` Run 置 `Cancelling`、发取消、等待宽限
（默认 5s，可配），仍未确认的如实记录 `CancelUnconfirmed`/`NeedsReview` 后落盘，
再释放锁。崩溃则无此机会，靠下次 reconcile。

## 2. 控制会话生命周期（P0.1）

### 2.1 会话模型

```rust
pub struct Session {
    pub id: SessionId,
    pub kind: SessionKind,
}
pub enum SessionKind {
    /// 启动/控制入口（桌面主进程、长驻 CLI、协调者宿主）。退出 → 取消其拥有的 Run。
    Control,
    /// 只读/应答型客户端（查询、观察、审批应答、短生命周期 CLI/MCP 命令）。
    /// 退出不取消任何 Run。
    Observer,
}
```

- `create_run`/`add_task`/`dispatch` 要求 `SessionKind::Control`；Run 记录其
  `control_session`（会话归属由此推导，无独立 `owned_runs` 表）。终态 Run
  （`Completed`/`Cancelled`）不再接受 `add_task`/`dispatch`——新工作开新 Run。
- 协调者的短生命周期 CLI/MCP 操作：以 **Observer 会话 + 显式 `run_id`/`dispatch_id`**
  调用（`cancel_run`/`cancel_dispatch`/`resolve_review`），不创建归属关系，
  一次命令返回即关闭会话也不影响执行。Observer 不能创建新工作
  （`create_run`/`add_task`/`dispatch` 返回 `NeedsControl`）；另一个 Control
  会话不得操作他人 Run（`Forbidden`）。
- 审批应答允许 Observer 会话（审批本来就是给非控制方用的），但需持有
  `approval_id` + 匹配的 `grant_version`（§6）。

### 2.2 退出检测与取消传播

```rust
pub struct SessionHandle { /* 内部: SessionId + Weak<Inner> */ }
impl SessionHandle {
    pub fn close(self);          // 显式关闭：立即进入取消流程
    pub fn session_id(&self) -> SessionId;
}
impl Drop for SessionHandle { /* 视同 close，但只做 best-effort */ }
```

第一阶段检测方式（按优先级，均已留接口）：

1. **进程内显式/隐式关闭**：`close()`/`Drop` → 同步进入取消流程（骨架实现）。
2. **宿主侧心跳（接入阶段启用）**：会话周期性 `session/heartbeat`；
   Owner 维护 `last_seen`。设计参数：心跳 2s、判定窗口 3 次缺失（≈6s）、
   取消宽限 5s、`CancelUnconfirmed` 后升级 `NeedsReview`。
   骨架提供 `Kernel::heartbeat(&session)`、`Kernel::reap_stale_sessions()` 与
   `sessions::reap_stale(now_ms, heartbeat_interval_ms, missed_limit)` 纯函数，
   测试可注入时钟。
3. **传输断开**：未来 IPC/Unix-socket 接入时，`read()==0`/`EPIPE` 视同 close。

取消传播语义（区分三段，P0.1）：

```
请求取消(requested) → Agent 确认取消(confirmed) → 资源退出(exited)
                     ↘ 超时/无应答 → exit_unconfirmed → NeedsReview
```

`cancel_run(run)`：Run→`Cancelling`；对其下 `Running` Dispatch 逐个
`request_cancel`（持久化 `CancelRequested` + 调 `WorkerHandle::cancel`）；
全部到达终态（`Cancelled`/`Exited`）后 Run→`Cancelled`。
任一 `CancelUnconfirmed` 超过宽限 → 该 Dispatch `NeedsReview`，Run 停在
`Cancelling` 并可见，不宣称"已全部停止"。

## 3. 身份模型（P0.2）

```rust
macro_rules! id_type { /* RunId/TaskId/DispatchId/WorkerId/SessionId/ApprovalId */ }
// 形如 "run_01J…"：{kind}_{unix_ms_base36}_{counter}_{rand16}
// rand16 来自 std 无依赖的 SplitMix64（seed=pid^time^counter），足够防碰撞；
// 持久化后即稳定身份，不依赖可重生成。

pub struct IdempotencyKey(pub String);   // 调用方提供；缺省由请求内容哈希推导
```

- **Dispatch ID 在意图持久化时生成并写入**，是该次执行尝试的唯一结算身份；
  重试 = 新 DispatchId，旧 Dispatch 的迟到事件按 id 丢弃（事件负载携带
  `dispatch_id`，结算路径校验归属）。
- 幂等：`Store` 维护 `idempotency: HashMap<IdempotencyKey, EntityRef>`。
  `create_run`/`add_task`/`dispatch` 携带 key；同一请求重放返回**已存在实体**，
  不产生第二次副作用。key 被绑定到**另一个实体/另一个 Task** 时返回显式
  `IdempotencyConflict{key, detail}`——不静默吞掉一个不同的请求。
  key 由调用方命名空间限定（`run:{client}:{n}`），内核不解析语义。

## 4. 基础状态机（P0.2，第一阶段转换表）

四类对象。非法转换一律 `TransitionError{from,to}` 拒绝并记审计事件。
第二阶段补全依赖/阻塞/重试细节；此处已覆盖 P0 点名的全部事件。

### 4.1 Run

```
Created ──start──▶ Active ──cancel_run──▶ Cancelling ──▶ Cancelled
   │                  │  ▲                    │
   │                  │  └──所有 Task 终态────┘ (Completed 路径)
   │                  ▼
   │               Completed          (全部 Task 终态，且无 Dispatch 待核查)
   └──cancel_before_start──▶ Cancelled
Frozen: Owner 崩溃恢复后、控制会话失效的 Run = Active 但 dispatch 被拒（`Frozen{run}`）
```

`Completed`/`Cancelled` 为终态。`Cancelling` 只在所有 Dispatch 到达终态后离开。
`Completed` 的判定与实现一致（`maybe_finish_run`）：Run 下**全部 Task 处于终态**
（`Settled`/`Failed`/`Cancelled`）且全部 Dispatch 终态、无一处于 `NeedsReview`；
`Failed`/`Cancelled` 的 Task 同样让 Run 收敛，spawn 被拒的尝试也不例外。
`Cancelling → Cancelled` 用**同一个 Task 判定**（全部 Task 终态且无一 `NeedsReview`）：
`Cancelling`/`Cancelled` 的 Run 拒绝新派发，留下一个 `Ready` Task 会既不能派发、
也不能再被 `cancel_undispatched_tasks` 取消——Run 不允许在存在这种不可推进 Task 时
宣称 `Cancelled`。

### 4.2 Task

```
Pending ──deps_met──▶ Ready ──dispatch──▶ InProgress
   │                    │                   │ settle_ok ──▶ Settled
   │                    │                   │ settle_fail ─▶ Failed
   │                    │                   │ cancel_confirmed ▶ Cancelled
   │                    │                   │ unknown ▶ NeedsReview
   ▼                    ▼
 Blocked(reason)    （依赖未满足/共享目录排队）
Ready/InProgress 任意非终态 + owner 崩溃reconcile ──▶ NeedsReview
NeedsReview ──resolve_review(ConfirmedExited) 且 Run 仍 Active──▶ Ready
NeedsReview ──resolve_review(ConfirmedExited) 且 Run 非 Active──▶ Cancelled
终态: Settled | Failed | Cancelled | NeedsReview(需人工)
```

### 4.3 Dispatch（一条 Task 的一次执行尝试）

```
Intent(persisted) ──spawn──▶ Starting ──worker_registered──▶ Running
     │                          │                              │
     │                          │                              ├─ result_ok ──▶ Succeeded
     │                          │                              ├─ result_err ▶ Failed
     │                          │                              ├─ request_cancel ▶ CancelRequested
     │                          │                              │       ├─ agent_confirmed + exited ▶ Cancelled
     │                          │                              │       └─ grace 超时 ▶ CancelUnconfirmed ──▶ NeedsReview
     │                          │                              └─ owner 崩溃reconcile ──▶ NeedsReview
     │                          ├─ spawn 失败 ▶ Failed(spawn_error)
     │                          └─ request_cancel ▶ CancelRequested
     ├─ spawn 在途 request_cancel ▶ CancelRequested（spawn 返回后立即 cancel 句柄，不再进 Running）
     └─ owner 崩溃reconcile（Intent/Starting 同样不可区分）──▶ NeedsReview
终态: Succeeded | Failed | Cancelled | NeedsReview(人工裁决)
```

取消在 `Intent`（`spawn()` 同步执行窗口）同样**必须登记**：`Intent → CancelRequested`
是合法转换，`dispatch()` 在 `spawn()` 返回后检查到该状态就立即 `handle.cancel()` 并走
宽限收敛，绝不进入 `Running` 正常路径；`cancel_dispatch`/`cancel_run` 在取消无法登记
（已终态或待核查）时返回 `NotCancellable{dispatch,status}`，不返回 `Ok`。

`spawn()` 返回时按**锁定块内真实发生的迁移**发事件：只有真的 `Registered → Running`
才落 `WorkerTransition`。若 `shutdown()` 已在 spawn 在途期间把该尝试收敛
（Dispatch `NeedsReview`、Worker `CancelUnconfirmed`），`spawn()` 返回 `Ok` 后只取消句柄，
**不再起第二个宽限线程**、不再补发与持久化状态矛盾的 `Registered → Running`。
若 `spawn()` 返回 `Err`（确定没有 worker 存在），即使该尝试已 `NeedsReview` 也直接结算为
`Failed`（`NeedsReview → Failed` 合法），Worker 记录转 `Exited` 释放额度与目录准入，
Task 落终态、Run 收敛——不把「确定未启动」当成未知执行状态永久挂起。

关键点：`NeedsReview` **对自动结算与自动重派是终态**——`is_terminal()` 为真，
`settle_dispatch`/新派发一律拒绝（迟到事件记 `LateEventDropped`），Run 也不会在
存在待核查 Dispatch 时收敛；**只有 `resolve_review(dispatch, verdict)` 能离开它**：

```rust
pub enum ReviewVerdict {
    ConfirmedExited,   // 可证明原执行已退出 → Task 回 Ready（Run 非 Active 时落 Cancelled）
    StillRunning,      // 采纳为仍在运行 → Dispatch 回 Running
    Abandon,           // 放弃该尝试 → Task Failed(reason=abandoned)
}
```

对非 `NeedsReview` 的 Dispatch 调用 `resolve_review` 返回
`NotUnderReview{dispatch,status}`（载荷是真实状态，不是伪造的 `TaskStatus`）。

`StillRunning` 的第一阶段实际语义：Dispatch 回 `Running`、Task 回 `InProgress`，
但**不伪造监督能力**——崩溃后的旧 worker 没有存活句柄，Worker 记录保持原样
（通常 `ExitUnconfirmed`），没有新的退出证明时下次 reconcile 会再次进入
`NeedsReview`。真正的续接监督依赖 #42/#44 落地后的句柄与 `poll_managed`。

**采纳不等于撤销 Run 级取消**：若 Run 已非 `Active`（`Cancelling` 或终态），
`resolve_review(StillRunning)` 采纳后立即对这条 Dispatch 重新登记取消
（`Running → CancelRequested`，走 `transition()`）、再次 `handle.cancel()`、重起宽限
线程并失效其审批；宽限到期按既有规则回到 `NeedsReview`。否则会出现
「Run `Cancelling` + Dispatch `Running` + 无任何取消在途」——worker 从未被要求停止，
Run 永久卡在 `Cancelling`（P0.1：取消已请求后内核保留清理与核查责任）。

裁决落点一律在**与写入同一把 store 锁内**重新读取 Run 状态决定
（`ConfirmedExited` 的 Task 落 `Ready` 还是 `Cancelled`、`StillRunning` 是否补发取消），
避免与并发 `cancel_run` 之间的 TOCTOU——锁外读到的 `Active` 可能已经过期。

### 4.4 Worker

```
Registered ──▶ Running ──▶ Exited{code}
     │            │  └─poll 无法确认 ──▶ ExitUnconfirmed ──▶ NeedsReview
     │            └─cancel 不响应 ──▶ CancelUnconfirmed ──▶ NeedsReview
     ├─reconcile 时非 Exited ──▶ ExitUnconfirmed
     └─spawn 在途取消、宽限内未确认 ──▶ CancelUnconfirmed
终态: Exited | NeedsReview
```

额度释放规则：只有 `Exited`（或人工 `ConfirmedExited`）释放并发额度与
工作目录准入；`ExitUnconfirmed`/`NeedsReview` 占用不释放（P0.2「未知资源不能
按已退出释放」）。

**已结算但退出未确认**（通道关闭、`poll_exit` 也给不出证明）：Dispatch 保持
`Succeeded`/`Failed` 终态——结果已成立，没有可裁决的东西；Worker 置
`ExitUnconfirmed`，并落专门事件 `WorkerExitUnconfirmed{dispatch,worker}`，
**不发 `ReviewRequired`**（否则消费方拿到一个 `pending_reviews()` 为空、
`resolve_review` 报 `NotUnderReview` 的假待核查）。资源是否释放仍然未知，
因此额度与目录准入继续占用，下一次 owner 核对会把它变成可裁决状态。

通道关闭路径的三条硬规则：
- **已 `NeedsReview` 的 Dispatch 不重复处理**：`ReviewRequired` 在它升级时已经发过，
  Worker 保持原样（通常是 `CancelUnconfirmed`），不会再被改写成 `ExitUnconfirmed`，
  也不会发语义为「已结算但退出未确认」的 `WorkerExitUnconfirmed`。
- **Worker 的一切迁移走 `transition()`**：`CancelUnconfirmed → ExitUnconfirmed` 不是
  合法边（`WORKER_TABLE` 无此边），非法就保持原状、绝不直接赋值。
- **只有状态真的变了才发 `WorkerTransition`**，事件流不得与持久化状态相互矛盾。

## 5. 派发持久化时点与崩溃窗口（P0.2）

### 5.1 顺序（不可交换）

```
dispatch(task_id, key):
  1. 幂等检查 → 已有 Dispatch 直接返回
  2. Run 状态/冻结检查、审批范围检查、目录准入检查（全部先于写）
  3. 分配 DispatchId + WorkerId
  4. 【持久化】快照写入 Dispatch=Intent、Worker=Registered、Task=InProgress
     —— store.persist() 原子落盘（tmp+rename）—— 此后崩溃可核查
  5. 【执行】factory.spawn(WorkerSpec) → 得 handle
  6. 【持久化】Dispatch=Starting→Running，记录 worker 后端句柄/id
  7. 后台线程驱动事件 → 结果持久化 Dispatch 终态 + Task 结算 + 事件日志
```

### 5.2 崩溃窗口枚举与恢复行为

| # | 窗口 | 崩溃后磁盘状态 | 恢复行为 |
|---|---|---|---|
| W0 | 步骤 4 写入前 | 无 Dispatch 记录 | 干净；幂等 key 未消耗，可安全重试 |
| W1 | 步骤 4 写完、spawn 前 | Dispatch=Intent | reconcile → NeedsReview（无法区分 W2） |
| W2 | spawn 已调用、返回前崩溃 | Dispatch=Intent（步骤6未写） | 同上 NeedsReview；可能有孤儿进程 → 工厂 `reap_orphans` 钩子 + 宿主 supervisor 核对 |
| W3 | spawn 返回、步骤 6 写前 | Dispatch=Intent + 可能活着的 worker | NeedsReview；同 W2 |
| W4 | 步骤 6 写完、执行中 | Dispatch=Running | NeedsReview；若后端能力支持 resume 且控制会话有效，第三阶段可续接 |
| W5 | 结果已产生、终态写入前 | Dispatch=Running | NeedsReview；外部副作用可能已发生，**不自动结算** |
| W6 | 终态写完、事件日志未刷 | Dispatch 终态 + 事件缺口 | 事件日志尾部校验发现 seq 缺口 → **拒绝打开**（`StoreError::Corrupt`），不重放、不补写、不产生 `EventGap` 事件；结算去重记录保证重放不会重复结算 |

原则：未知状态**默认不重派、不结算、暂停该 Run 新派发、进入待核查**；
用户 `resolve_review(ConfirmedExited)` 后才允许以**新 DispatchId** 重试；
旧 Dispatch 的迟到事件因 id 不匹配被丢弃（记录 `LateEventDropped` 审计）。
不承诺外部工具调用 exactly-once（P0.2 明示）。

### 5.3 幂等结算

`settle(dispatch, outcome)`：先校验 Dispatch 归属 Task/Run、状态允许迁移、
幂等 key（`settle:{dispatch_id}`）未消费；重复结算返回已记录结果。
去重记录随快照持久化。**所有状态迁移一律经 `transition()`**：当前状态不允许
结算到该终态时（`CancelRequested`/`CancelUnconfirmed`/`NeedsReview` 等），
按**迟到事件**处理——记 `LateEventDropped` 审计并转 `NeedsReview` 待核查，
绝不直接赋值为 `Succeeded`/`Failed`。

## 6. 审批（P0.3）

```rust
pub struct ApprovalRequest {
    pub id: ApprovalId,
    pub dispatch_id: DispatchId,
    pub worker_id: WorkerId,
    pub scope: ApprovalScope,      // 见下
    pub status: ApprovalStatus,    // Pending|Granted|Denied|Expired|Invalidated
    pub grant_version: u64,        // 授权版本：撤销/过期后递增
    pub created_at_ms: u64,
    pub expires_at_ms: u64,        // 必填，第一阶段默认 10min 可配
}
pub struct ApprovalScope {
    pub tool_class: String,        // 如 "fs.write" | "terminal.exec" | "*" 显式通配
    pub path_prefix: Option<PathBuf>, // 规范化后的目录前缀，None=不约束
    pub description: String,
}
```

规则：

- worker 受控操作前通过 `WorkerEventSink::ask_approval(scope, ttl)` 提交；内核
  持久化 `Pending`（并登记 resolver）**再**通知客户端。**无在线客户端不放行**：
  超时（`expires_at`，取 `min(worker ttl, KernelConfig.approval_ttl)`）→ 记录转
  `Expired`（`grant_version`+1）、worker 收到 `ApprovalReply::Cancelled`；
  此后 Dispatch 走向由 worker 行为决定——若它就此静默，退出未确认路径会把它
  升级为 `NeedsReview`（保守，不自动结算）。
- `respond_approval(session, id, grant_version, allow)`：version 必须等于当前
  `grant_version`；**授权撤销（`revoke_approval`）使 version+1**，旧 version 的
  迟到批准被拒（`StaleApproval`）。Dispatch 取消/进入终态/`resolve_review`/
  控制会话退出 → 其 Pending 全部 `Invalidated`（worker 收到
  `ApprovalReply::Cancelled`），且失效发生在取消状态落盘**之后**，避免被释放的
  worker 用迟到结果结算尚未取消的尝试。
- `Granted` 的 scope 绑定 worker+dispatch：同 dispatch 内匹配 scope 的后续
  操作免重复审批；**不跨 dispatch 继承**（每次执行尝试独立授权上下文）。
  授权随尝试一起死亡：取消/终态/`resolve_review` 时该 dispatch 的 `Granted`
  记录同样转 `Invalidated`（version+1），不再参与复用；并且**可执行性守卫先于
  复用短路**——`Intent|Starting|Running` 之外的任何请求直接回
  `ApprovalReply::Cancelled`，不落 `scope_reuse` 事件。
- 观察客户端断线不影响 Pending（持久化）；新客户端 `list_pending_approvals`
  查询并应答。
- **AllowPlan 迁移**：现有 `agent.rs:283 AllowPlan` 对计划批准项全放行。
  迁移策略（接入阶段执行）：计划批准 ≠ 工具授权。历史 plan item 无 scope
  记录 → 迁移时生成 `ApprovalScope{tool_class:"*", path_prefix:workspace}` 的
  **一次性 Pending 重新确认**，用户批准后才派发；不凭历史批准扩大权限。
  骨架提供 `ApprovalScope::from_legacy_plan(workspace)` 辅助；内核侧
  `migrate_legacy_plan_grant` 入口留到接入阶段（当前无实现，不宣称已支持）。
- 后端无法强制 scope 时，`AgentCapabilities.permission_approval=false` 必须
  在能力声明中可见；内核对声明不支持的工厂**拒绝派发需要审批的任务**
  （`UnsupportedCapability`），不静默降级。

## 7. 工作目录准入（P0.4）

```rust
// crates/eb-kernel/src/workdir.rs
pub fn normalize(path: &Path) -> PathBuf;   // 解析 .. . 符号链接(存在时) 大小写折叠(平台相关)
pub fn overlaps(a: &Path, b: &Path) -> bool; // 规范化后相等或互为前缀

pub enum DirPolicy { Reject, Queue }         // 共享可写目录：第一阶段默认 Reject
pub fn check_admission(active: &[WorkerRecord], dir: &Path, writable: bool, policy: DirPolicy)
    -> Result<(), AdmissionError>;           // Conflict{holders} | WouldQueue
```

- 判定一律在**规范化路径**上做前缀包含，不按原始字符串（防 `a/../b`、
  symlink、尾斜杠差异）。
- `writable=true` 的 worker：与任何活跃 writable worker 目录重叠 → `Reject`
  （第一阶段）或 `Queue`（Task→Blocked(reason=dir_conflict)）。只读并发需
  工厂声明 `workspace_constraint` 能力才允许（第一阶段无独立
  `read_only_isolated` 字段）。
- 能力侧：`AgentCapabilities.workspace_constraint` 声明后端能否强制 cwd；
  声明 false 时同目录并发一律按共享可写处理。
- 第三阶段 worktree 落地前，本规则是受控入口约束，不防外部绕写（P0.4 明示）。

## 8. 持久化与事件流（P0 契约 §5）

### 8.1 存什么

`<data_dir>/`：

```
owner.lock            # OwnerInfo JSON，O_EXCL
state.json            # 原子快照：runs/tasks/dispatches/workers/approvals/idempotency
                      #   (tmp+rename；损坏→OpenError::Corrupt，不静默空状态)
events.jsonl          # 追加式事件日志，每行 {seq, ts_ms, kind, payload}
```

快照覆盖：四类对象全部字段、审批记录、幂等键索引、会话→Run 归属、
`settle` 去重记录。**不持久化**：worker 句柄、事件 channel、密钥/凭据
（快照与日志的 payload schema 只允许声明过的字段；`ApprovalScope` 只存
路径前缀与 tool_class，不存命令全文）。

### 8.2 保留与容量

第一阶段：快照全量、事件日志全量保留（append-only）。接口预留
`RetentionPolicy{max_events, max_age}`，默认 `unlimited`；第三阶段接清理。
容量耗尽行为（接入阶段 IPC 化时）：写入方收到 `StoreError::Capacity`，
对应 Dispatch 转 `NeedsReview`，绝不静默丢结果/审批/状态事件。

### 8.3 事件流与游标

```rust
pub struct EventCursor(pub u64);            // 单调 seq
pub enum KernelEventKind { /* RunCreated, DispatchIntent, DispatchSettled,
     ApprovalRequested, ApprovalResolved, SessionClosed, ReviewRequired,
     LateEventDropped, OwnerReconciled, ... */ }
pub fn events_since(&self, cursor: EventCursor) -> Vec<PersistedEvent>;
pub fn subscribe(&self) -> EventReader;     // 实时推送（尽力而为）
```

- **持久化日志是唯一事实源**；`subscribe` 的内存 channel 只是加速。
  游标续读永远从日志取，**慢消费/断线不丢事件**。
- 实时推送：每订阅者有界队列（默认 256）。worker 线程 `try_send`；
  队列满 → 丢弃并给该订阅者计 `dropped`，下一次成功投递前补发
  `LiveItem::Gap{dropped:n}` 可见标记。**worker 永不因慢消费者阻塞**。
- 该 gap 标记只存在于实时流，**不落持久化日志**：持久化日志的 seq 必须
  连续无缺口，日志本身出现缺口即数据损坏 → `StoreError::Corrupt` 拒绝打开
  （W6），不静默重跑、不补写事件。

## 9. 能力声明协议

```rust
// crates/eb-kernel/src/agent.rs
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct AgentCapabilities {
    pub resume_session: bool,          // 能续接既有 session（依赖 #42 落地后置真）
    pub structured_events: bool,       // 事件带类型/工具调用结构（非纯文本）
    pub workspace_constraint: bool,    // 能强制 cwd 隔离
    pub permission_approval: bool,     // 能中途请求/执行审批
    pub cancel_confirm: bool,          // cancel 有确认语义（vs 仅发信号）
    pub exit_probe: bool,              // 能回答进程级存活（对接 poll_managed）
    pub max_concurrent: Option<usize>, // 后端自报并发上限，None=未知按1
    pub notes: Vec<String>,            // 人类可读的限制说明，UI 直接展示
}
// 任何 false/None 都是「未证明」，UI 必须可见；禁止默认实现冒充支持。

pub struct WorkerSpec {
    pub worker_id: WorkerId,
    pub dispatch_id: DispatchId,
    pub agent_factory: String,         // factories 注册表 key
    pub prompt: String,
    pub workdir: PathBuf,
    pub read_only: bool,
    pub auth: AuthContext,             // 只含引用，不落明文密钥
    pub meta: serde_json::Value,
}

pub trait AgentFactory: Send + Sync + 'static {
    fn id(&self) -> &str;
    fn capabilities(&self) -> AgentCapabilities;
    /// 必须快速返回；执行在工厂内部线程。sink 事件会被内核持久化。
    fn spawn(&self, spec: WorkerSpec, sink: WorkerEventSink) -> Result<Box<dyn WorkerHandle>, String>;
    /// Owner 崩溃恢复后清理可能的孤儿执行；默认空实现。
    fn reap_orphans(&self, _data_dir: &Path) {}
}

pub trait WorkerHandle: Send {
    /// 幂等。发出取消请求；是否确认由事件/轮询判定。
    fn cancel(&self);
    /// `Exited{code}`/`Running`/`Unknown`（无法确认）。对齐 eb-api poll_managed 语义。
    fn poll_exit(&self) -> WorkerLiveness;
}
```

ACP stub：`AcpStubFactory`（`agent_factory="acp"`）把现有
`eb-plugin-acp-agent` 的能力矩阵映射为声明——`resume_session` 取自
`sessionCapabilities.loadSession/resume`（#42 未落地前一律 false）、
`structured_events=true`（ACP update 流）、`workspace_constraint=true`
（cwd 传入，但声明 notes 注明「不防 agent 自行越界」）、
`permission_approval=true`（session/request_permission）、
`cancel_confirm=false`（session/cancel 无 ACK，超时→CancelUnconfirmed）、
`exit_probe=false`（接入宿主 supervisor 后可升级）。骨架不实现真 ACP 进程，
测试用 `FakeFactory`/`ScriptedWorker`。

## 10. #45 缺陷处置清单（先修 vs 随迁移）

| #45 项 | 级别 | 处置 |
|---|---|---|
| A1 崩溃中途 plan item 静默丢弃 | P0 | **随迁移修复**：内核 Dispatch/NeedsReview 机制即为此设计；迁移期旧 tasks.json 的 streaming turn 标记中断→结转（agent.rs:576 恢复路径改造） |
| A3 workspace 切换丢 ACP 历史 | P0 | **依赖 #42 先修**；内核 WorkerSpec.workdir 固定后 cwd 不再漂移 |
| A2 `add_interval` 丢 scope | P1 | **先修复**（独立小修，与内核无关） |
| A4 后台 task 无法取消 | P1 | **随迁移修复**：内核 cancel 以 dispatch/worker 为粒度，天然支持 |
| A5 pump_dispatches 数组序 | P1 | **随迁移修复**：第二阶段队列按批准时间/seq 公平调度 |
| B1–B4 死代码 | P2 | **随迁移清理**（迁移时删除被替代路径） |
| D1 connector 文案 | P2 | **随迁移修复**（接入阶段统一事件语义后改文案） |
| D2 全局 permission mode 只对 custom 生效 | P1 | **随迁移修复**：内核审批 scope 即强制点；接入前 UI 需提示「仅 custom 生效」 |
| #44 子进程树清理 | — | **先修复**（内核依赖其进程组/job object 成果作为 exit_probe 与 reap_orphans 的宿主实现） |
| #42 session/load|list|resume | — | **先修复**（resume_session 能力置真依赖它） |

## 11. 骨架 crate 结构（`crates/eb-kernel`）

```
src/
  lib.rs        # Kernel 门面、公开 re-export
  id.rs         # RunId/TaskId/DispatchId/WorkerId/SessionId/ApprovalId + IdempotencyKey
  states.rs     # 四类状态机 + 转换表 + TransitionError
  store.rs      # 原子快照 + 事件日志 + 幂等索引 + settle 去重
  owner.rs      # owner.lock O_EXCL + OwnerInfo + 陈旧核对
  events.rs     # EventCursor/subscribe/有界队列+LiveItem::Gap
  approvals.rs  # ApprovalRequest/scope/version/过期/失效
  workdir.rs    # 规范化/重叠判定/准入
  agent.rs      # AgentFactory/AgentCapabilities/WorkerHandle/WorkerSpec + AcpStubFactory
  sessions.rs   # SessionHandle Control/Observer + 退出→取消传播 + 心跳纯函数
  kernel.rs     # Kernel::open/create_run/add_task/dispatch/cancel_*/approval_*/resolve_review
```

依赖：仅 `serde`、`serde_json`（均 workspace 已有版本线）。无 tokio/gtk/rutis。
单元测试覆盖：唯一所有者冲突与查询、崩溃窗口注入、未知执行不重派、
控制会话退出取消传播、观察退出不取消、事件游标续读不丢事件、审批版本/过期/失效、
目录规范化重叠拒绝。

集成测试（`tests/kernel.rs`）覆盖的崩溃窗口与语义：

- W0（意图写入前：无 Dispatch 记录、幂等键未消耗，可安全重试）
- W1（Intent 落盘、spawn 前）→ reconcile → `NeedsReview`，不重派
- W4（Running）→ `NeedsReview` → `resolve_review(ConfirmedExited)` → 新 DispatchId
- W5（结果已产生、终态未写）→ `NeedsReview`，不自动结算
- W6（终态已写、事件缺口）→ 拒绝打开（`StoreError::Corrupt`）
- 取消语义：取消 Dispatch 失效其待审批与已授予 scope（版本递增、迟到批准被拒）；
  取消后迟到 Result 记 `LateEventDropped` 并转 `NeedsReview`（不结算）；零 Dispatch
  的 Run 取消可达 `Cancelled`；`shutdown()` 拒绝新工作并如实记录未确认取消；
  **spawn 在途（`Intent`）的 `cancel_dispatch`/`cancel_run`/`shutdown` 都被登记并
  收敛，绝不出现 `Succeeded` 或「Run `Cancelled` + Task `Settled`」**；对已终态/
  待核查 Dispatch 的取消返回 `NotCancellable` 而非静默 `Ok`
- 幂等键跨实体复用返回 `IdempotencyConflict`；短生命周期 Observer 命令按显式
  id 取消/裁决且不获得归属；终态 Run 拒绝新任务
- spawn 被拒（`AcpStubFactory`）→ Dispatch `Failed`、Task `Failed`、Run `Completed`
  （不永久停在 `Active`）；已结算但退出未确认 → `WorkerExitUnconfirmed`，
  `pending_reviews()` 为空、`resolve_review` 返回 `NotUnderReview`
- 事件流与持久化状态一致：宽限已升级为 `NeedsReview` 后通道关闭，Worker 保持
  `CancelUnconfirmed`、无非法 `WorkerTransition`、无 `WorkerExitUnconfirmed`；
  `shutdown()` 收敛后 `spawn()` 才返回 `Ok` 时不补发伪造的 `Registered → Running`；
  `Cancelling` Run 中 `resolve_review(ConfirmedExited)` 让 Task 落终态、Run 收敛到
  `Cancelled`（不留不可推进的 `Ready`）；`shutdown()` 收敛后 `spawn()` 返回 `Err`
  直接结算为 `Failed`（Worker `Exited`、不留 `NeedsReview` 占额度）
- 采纳不吞掉 Run 级取消：`Cancelling` Run 中 `resolve_review(StillRunning)` 之后
  重新登记取消（`CancelRequested` + 再次 `handle.cancel()` + 新宽限），不出现
  「`Cancelling` + `Running` + 无取消在途」；`ConfirmedExited` 与并发 `cancel_run`
  竞争时也绝不留下 `Ready` Task（裁决落点在写入锁内重新读 Run 状态）

## 12. 接口签名速查（骨架实现）

```rust
let kernel = Kernel::open(&data_dir, factories, KernelConfig::default())?; // acquire+load+reconcile
let owner = kernel.owner_info();
let ctl  = kernel.control_session();                  // SessionHandle
let obs  = kernel.observer_session();

let run = kernel.create_run(&ctl, "goal", key("run-1"))?;
let task = kernel.add_task(&ctl, &run, TaskSpec{ prompt, workdir, agent_factory:"acp", .. }, key("t-1"))?;
let d = kernel.dispatch(&ctl, &task, key("d-1"))?;    // Intent 落盘后才 spawn

kernel.cancel_run(&ctl, &run)?;                       // 或 obs + 显式 run_id
kernel.cancel_dispatch(&ctl, &d)?;                    // 或 obs + 显式 dispatch_id；无法登记时 NotCancellable
kernel.resolve_review(&ctl, &d, ReviewVerdict::ConfirmedExited)?; // Run 仍 Active 时允许新 DispatchId 重试；非 NeedsReview 时 NotUnderReview

let pending = kernel.list_pending_approvals(&obs);
kernel.respond_approval(&obs, &pending[0].id, pending[0].grant_version, true)?;
kernel.revoke_approval(&ctl, &pending[0].id, "user revoked")?;

let mut cur = EventCursor(0);
loop { for e in kernel.events_since(cur) { /* ... */ cur = e.next_cursor(); } }
```
