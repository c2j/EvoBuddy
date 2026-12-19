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
| `crates/eb/src/schedule.rs` | 计划-审批-派发串行调度；崩溃中途 plan item 静默丢弃（#45-A1，已在 #87 以 interrupted + NeedsReview 裁决回写修复） | Scheduled 迁移属第三阶段；内核 Dispatch/幂等键为其准备身份映射 |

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
// rand16 来自 std 无依赖的 SplitMix64（seed=系统 CSPRNG；不可读时用时间+栈地址+counter，
// 不混入 pid），足够防碰撞；持久化后即稳定身份，不依赖可重生成。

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
| A1 崩溃中途 plan item 静默丢弃 | P0 | **已修复（#87）**：启动恢复把旧 tasks.json 的 streaming turn 标 `interrupted`（`state::mark_interrupted`），计划快照视为 open、`should_carry` 顺延至下一计划；内核既有的 Dispatch/NeedsReview 机制负责审核，裁决经 `TaskSpec.meta.eb.plan_item_id` 回写宿主结转（内核源码与 schema 未改） |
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

## 13. 第二阶段（P2）设计决策补充

本节只记录 P2 在 P0/P1 之上**新增**的决策，不改写 §1–§12 的既有内容。
实现载体仍是 `crates/eb-kernel`（新增 `mailbox.rs` / `questions.rs` / `queue.rs`），
`SCHEMA_VERSION` 保持 1：全部新字段都是 `#[serde(default)]`，旧快照可直接读入。

### 13.1 范围与入口边界

- 本轮只做内核侧：持久化信箱、提问/回答、并发额度与队列、依赖与目录准入、
  状态转换表补全、跨入口审计。
- 宿主 UI / CLI / MCP 的**接入**留待后续轮次。原因是 P0.1 的退出即取消契约：
  控制会话关闭（含 `Drop`）会取消它拥有的每个 Run。一个短生命周期的 CLI 进程
  若为执行 `schedule_run`/`retry_task` 而 `resume_control` 领养某个 Run，
  它退出时就会把该 Run 取消掉——这不是入口层能安全包装的语义。
  因此 P2 的信箱/提问/重排入口只以 **Observer**（`SenderRole::Operator`）身份提供，
  它们不获得归属、退出不取消任何东西；调度与重试仍归长生命周期的控制会话。
  Observer 调用控制类入口得到 `NeedsControl`，并且**同样被审计**（见 §13.7）。

### 13.2 持久化信箱（issue §4）

`MessageRecord` 是持久记录，绑定 Run，并在涉及某次执行尝试时绑定 Dispatch。
四个确认**分开记录、分开查询**，任何一步都不代表下一步：

| ack | 含义 |
|---|---|
| delivered | 已交给读者（可重复投递：at-least-once） |
| read | 读者已认领 |
| handled | 处理完成且处理记录已落盘 |
| settled | 它携带的效应已结算（task/dispatch 结算） |

状态机：`Queued → Delivered → Read → Handled → Settled`，任一未终态可 `Dropped`。
ack 幂等（重复调用返回 `false`、不改时间戳），且**永不后退**——已落盘的确认不被撤回。
投递是 at-least-once（`delivery_attempts` 计数）；处理幂等靠与受控状态同快照持久化的
去重记录，而不是靠传输层「恰好一次」的承诺。

- 身份绑定：发送方记录 `role` + 会话 id。`Kernel`（唤醒标记、完成报告）、
  `Coordinator`（控制会话）、`Worker`（由 dispatch 标识）、`Operator`（Observer 入口）。
  入口不能自封身份：角色由会话种类推导。
- 收件人只有两种：`Coordinator{run}`（Run 的协调者，谁持有控制会话就是谁）与
  `Dispatch{dispatch}`（一次执行尝试）。
- Run 非 `Active` 一律拒收（`RunNotActive`），且该判定在**写入锁内重新读取**——
  锁外读到的 `Active` 可能已被并发 `cancel_run` 作废，迟到指令不得复活已取消的 Run。
- 投递给已不可执行的 Dispatch 时直接 `Dropped`（`dispatch can no longer execute`），
  不交给读者。
- 正文是审计元数据而非载荷：上限 `MESSAGE_BODY_CAP = 4096`，按字符边界截断。

**完成报告不自动结算**：`record_result_message` 与结算在**同一事务**写入，
但状态保持 `Queued`（可投递）。报告是耐久的，却仍算「未处理」——
协调者必须显式 `mark_handled` / `settle_message` 才算处理完。
按 `(dispatch, MessageKind::Result)` 去重，同一次尝试不会产生第二封报告。

### 13.3 提问与回答（issue §4）

`QuestionRecord` 绑定请求 id、所属 Dispatch 与**有效性版本** `version`：

- 只有 `Open` 且未过期、且 `version` 与记录一致的答案被接受（`questions::check_answer`，
  纯函数，先判过期再判版本，错误是调用方可据以行动的）。
- 失效（dispatch/run 取消、owner 重启）与过期都会 `version += 1`，
  因此**在途的答案到达时已是陈旧版本**。
- 迟到答案落 `LateAnswerDropped{question, reason}` 审计事件并被丢弃：
  它**绝不恢复执行**。判定同时看 attempt 是否仍 `is_executable()` 与 Run 是否仍 `Active`。
- owner 重启时 `reconcile` 失效全部未决问题——没有任何尝试存活下来。

### 13.4 并发额度与队列（issue §3）

`ConcurrencyLimits{global, per_factory, per_workdir, fairness_window_ms}`，
通过 `Kernel::open_with_limits` 注入（`Kernel::open` = 全部 `None`，P1 API 不变）。

- 占用计数包含**退出未确认**的尝试（`holds_resources()` 含 `AwaitingInput` /
  `CancelRequested` / `CancelUnconfirmed` / `NeedsReview`）：未知资源不按已释放计。
- `per_factory` 未设时回退到工厂声明的 `AgentCapabilities::max_concurrent`。
- 拒绝时 `QuotaRefused{task, scope, limit}`，scope 明确指出是 global / factory / workdir。

队列顺序是**显式规则**，绝不取数组顺序：

1. 等待超过 `fairness_window_ms` 的项提升到最前类（防饿死）；
2. 类序：Chat(0) < Team(1) < Scheduled(2)；
3. 类内 `priority` 高者先；
4. 仍相同则 `enqueue_seq`（单调入队序号）小者先——跨进程、跨重启的 FIFO。

`schedule_run` 对每个候选使用幂等键 `sched:{task}:{attempt}`：重复调度重放而不重复派发；
一个被拒候选只记入 `skipped`，不掩盖队列里其余的项。

### 13.5 依赖、阻塞与重试（issue §3 / P2 目录准入）

- 依赖判定 `evaluate_deps`：`Ready` / `Waiting` / `Failed{dep,status}` / `Unknown{dep}`。
  依赖未结算 → 任务停在 `Pending`；依赖以非 `Settled` 终态结束 → `Blocked`，
  原因带 `deps:` 前缀并落 `DependencyBlocked`。
- `retry_task` 只对 `Failed` 且 `attempts < max_attempts` 的任务开放，
  并在**新的 DispatchId** 下重开（`Failed → Ready`）：旧尝试的迟到事件按 dispatch id
  结算，结算不到新尝试上。Run 非 `Active`、或存在待核查 Dispatch 时拒绝。
- 共享可写目录仍按 P1 DirPolicy 排队（原因带 `dir:` 前缀）；`refresh_dir_blocked`
  在释放目录准入**之前**重新校验依赖，避免把仍被依赖阻塞的任务放进队列。
- `requeue_blocked` 只重算规则、不产生工作；`maybe_finish_run` 在仍有可重试任务时
  不让 `Active` Run 收敛到 `Completed`。

### 13.6 状态转换表补全（§4.2/§4.3 的 P2 增量）

新增 `AwaitingInput`（Task 与 Dispatch）：一轮对话结束但尝试仍开着——
它持有额度与目录准入，结果仍可结算，下一条指令或答案可恢复它。

```
Task:      InProgress ⇄ AwaitingInput
           AwaitingInput → Settled | Failed | Cancelled | NeedsReview
           Failed → Ready            （显式重试，新 DispatchId）
Dispatch:  Running ⇄ AwaitingInput
           AwaitingInput → Succeeded | Failed | CancelRequested | NeedsReview
```

配套谓词：`DispatchStatus::is_executable()`（只有 `Intent/Starting/Running/AwaitingInput`
可被投递指令或答案）、`TaskStatus::rides_dispatch()`、
`TaskRecord::{dispatchable, retryable}`。`AwaitingInput` 计入 `holds_resources()`。

### 13.7 跨入口审计（issue §6）

每个**变更类入口**都发 `EntryAudited{op, target, session, kind, allowed, reason}`，
入口层（kernel API / CLI / MCP）共用同一套身份绑定，没有任何入口可以绕过审计：

- 授权检查失败同样落审计：`require_control` / `require_run_owner` 内的拒绝
  走 `audit_refused`，所以被拒的调用与被允许的调用在日志里**对称可见**。
- `require_run_owner`：控制会话只能操作自己拥有的 Run；Observer 可按显式 id
  操作既有 Run 但不获得归属；跨 Run 的 Dispatch 收件人被拒（`Forbidden`）。
- 幂等：`send_message` / `ask_question` / `wake_coordinator` / `retry_task` /
  `schedule_run` 都接受 `IdempotencyKey`；同键同内容重放返回原 id，
  同键不同内容返回 `IdempotencyConflict`。
- `wake_coordinator` 只写一条 `Wake` 消息、**绝不派发**；Run 非 `Active` 时返回
  `Ok(None)`，重复唤醒不会造成第二次派发。

### 13.8 与 P0 契约的衔接

- 未知状态不重派发、不结算：owner 重启后 `reconcile` 把未终态 Dispatch 置
  `NeedsReview`、把未确认退出的 Worker 置 `ExitUnconfirmed`、失效未决问题、
  丢弃**发给 Dispatch** 的未处理邮件；**发给 Coordinator 的邮件保留**——
  重启后的协调者必须仍能重新取回它没处理完的消息。
- 事件与状态一致：先落盘再发事件（persist-first），非法转换一律拒绝并审计。
- 取消使未决审批与问题失效；取消后不再产生新派发。

### 13.9 验证证据

`crates/eb-kernel/tests/phase2.rs`（25 项集成测试）覆盖：四类 ack 分离与查询、
worker 侧 ack、发送键重放与冲突、已取消 Run / 已结算尝试的拒收、不可投递后端、
完成报告生命周期、协调者重启后重新取件、唤醒幂等与不派发、worker 提问全流程、
dispatch 取消与 Run 取消后的迟到答案、过期、提问键重放、global / workdir / 工厂声明
三类额度、队列顺序与公平提升、依赖等待、依赖失败与新 DispatchId 重试、
共享目录先停后放、未确认取消继续占用目录与额度、协调者测试替身（派发+回答+汇总）、
跨入口审计。

### 13.10 宿主接入：CLI operator 入口（本轮）

`crates/eb-kernel-cli/src/operator.rs` 补齐 §13.1 留下的入口层：`mailbox`（信箱查询）、
`approve`（审批应答）、`wake`（重投递未处理邮件 + 唤醒标记）、`audit`（跨入口审计查询）。
入口语义与既有 run/task/dispatch/cancel/shutdown 一致——身份绑定、幂等、错误码全部由
内核决定，入口层只排序调用并打印返回，**不能**自封身份或绕过审计。

- 全部跑在 **Observer** 会话上，并且**绝不调用 `Kernel::shutdown()`**：它会取消目录里
  每个未终态 Run，那不是 Observer 的权利。退出只 `session.close()` + `drop(kernel)`，
  因此一次 operator 调用不会取消它不拥有的任何 Run。
- 两种形态：
  - 独立调用 `--data-dir DIR mailbox|approve|wake|audit …`。目录必须没有活 owner
    （单 owner、无跨进程 attach）；有活 owner 时按目录锁冲突退出 2。
  - 活运行控制台 `--operator-stdin`：同一进程内开第二个 Observer 会话读 stdin 指令。
    这是 CLI 唯一能真正回答审批的形态——未决审批不跨 owner 重启存活（reconcile 失效
    全部未决审批），而一个目录只有一个 owner。
- 过滤：`--run` / `--dispatch` / `--kind` / `--state`（`open` = 仍未处理集合，其余为
  精确状态）。`wake` 先重投递未处理邮件再写唤醒标记，**绝不派发**；唤醒键默认
  `cli-wake:<run>:<reason>`，重复调用重放同一标记而不是写第二条。
- 退出码沿用既有表：0 接受 / 1 被内核拒绝 / 2 用法、配置或目录锁错误。
  查询类入口（`mailbox` / `audit`）是读操作，不落审计（§13.7 只审计变更类入口）。
- 内核侧唯一新增的公开 API：`Kernel::all_messages()`——只读、按持久顺序返回目录内全部
  `MessageRecord`，过滤留在入口层。理由：跨 Run 的信箱查询是入口层需求，而内核不应
  知道入口的过滤形状；不新增任何变更类 API，语义保持冻结。

### 13.11 宿主 UI：NeedsReview 对话框与权限弹层的实跑

宿主 UI 上「只有窗口能回答」的两个入口现在都能无人值守实跑，并且实跑暴露出两处必须
修的接入缺口：

- **权限弹层**（既有）：`EB_FAKE_AGENT=1 EB_FAKE_PERMISSION_ASK=1
  EB_PERMISSION_CLICK=allow` 驱动真实 `gtk::Popover`。
- **审核对话框**（本轮）：`EB_REVIEW_AUTO=false` + `EB_REVIEW_CLICK=confirmed-exited|
  still-running|abandon` 点击**对话框自己的按钮**。
- `EB_REVIEW_AUTO` 语义收紧，与它原有注释「必须显式命名裁决」对齐：只有显式命名裁决
  才短路；`false` / `off` / 拼错的值**不回答**，交给对话框。原先任何值都短路成
  `Abandon`，等于把未命名裁决当成「放弃」，与 §13.8「未知状态不自动结算」相悖。
- **宿主启动时必须自己问**：reconcile 写下的 `ReviewRequired` 早于 pump 的首个游标，
  pump 永远读不到；`KernelBridge::open_in` 现在对 `pending_reviews()` 逐个 `ask_review`。
  否则该 Dispatch 永远停在 `NeedsReview`、其 Run 永远冻结，而没有任何窗口能回答它。
- **裁决落在 Observer 会话上**：reconcile 提起的审核属于「上一个 owner 的控制会话」的
  Run，本进程的控制会话不是它的 owner，`require_run_owner` 会拒绝并审计
  `run_owner allowed=false`。宿主改用 `kernel.observer_session()` 记录裁决（Observer 可
  按显式 id 操作既有 Run，关闭时不取消任何东西）。
- 实跑证据（macOS + GTK 3.24.52，宿主二进制）：
  - 权限：`permission: popover "Fake agent wants to write notes.txt" (2 options)` →
    `permission: decision Selected("allow-once")` → `ApprovalResolved(Allow)` →
    `EntryAudited{op: respond_approval, kind: control, allowed: true}`；
  - 审核：`kill -9` 宿主（Dispatch 停在 `Running`）→ 重启 → `kernel: 1 dispatch(es) from
    an earlier run need review` → `review: dialog … visible=true mapped=true` →
    `review: harness clicking the dialog` → `answered by the dialog: ConfirmedExited` →
    `EntryAudited{op: resolve_review, kind: observer, allowed: true}` → `ReviewResolved`，
    Task `NeedsReview → Ready`。
- 边界（明确不做）：宿主**不**自动 `resume_control` 领养被冻结的 Run。裁决与领养是两件
  事；领养会让本进程退出时取消该 Run（P0.1）。

### 13.12 MCP 入口：本轮不做

宿主目前只有 **MCP 客户端**能力：connector 文件 → ACP `session/new` 的 `mcpServers`
（`eb-plugin-acp-agent::read_mcp_servers`），以及 `catalog.rs` 的 initialize 握手校验。
仓库里**没有任何 MCP server** 暴露内核入口。

不做的理由：

1. 单 owner、无跨进程 attach：MCP server 进程要么自己当 owner（宿主窗口就不能再拥有
   目录），要么只能作为**活宿主进程内**的 Observer——后者需要一条进程内 IPC，而内核不
   提供跨进程 attach。
2. MCP 客户端身份与内核会话身份需要绑定与审计对齐（`SenderRole` 由会话种类推导，入口
   不能自封身份），需要额外的会话映射层与拒绝策略，属于独立的一轮。
3. 本轮 CLI 已覆盖 operator 语义（信箱 / 审批 / 唤醒 / 审计），MCP 只会是同一组调用的
   第二个传输层。

后续计划：先在宿主进程内提供 Observer 入口的进程内通道（宿主 owner + 第二个 Observer
会话），再在其上包一层 stdio MCP server（tools = mailbox / approve / wake / audit），每条
tool 调用映射到与 CLI 相同的 `operator::execute`，身份与审计沿用内核会话。

### 13.13 Scheduled 迁移边界

- 宿主 Scheduled（`crates/eb/src/schedule.rs` / `schedule_ui.rs` /
  `evobuddy schedule --run-due`）只负责**何时到期**：生成与过期每日计划、把已批准的条目
  排队、创建侧栏任务。它**不创建任何内核状态、绝不派发 worker**；headless tick 明确忽略
  `Tick::RunPrompt`，所以 OS 定时器无法启动一次执行。
- 唯一启动路径：窗口内 `pump_dispatches` → `launch_turn` → `KernelBridge::submit` →
  内核 `create_run → add_task → dispatch_batch`。因此「何时」归宿主，「能否现在启动、
  以什么顺序、是否已经启动过」归内核（准入、队列公平、幂等键）。
- 不重复处理同一任务：计划条目按 `plan_item_id` 去重，只生成一个侧栏任务；
  `launch_turn` 先 `schedule::mark_started` 再提交；内核侧每次尝试一个 DispatchId 加幂等
  键，重复提交不会产生第二次派发。内核 `schedule_run`（队列重排）目前只由内核测试驱动，
  宿主仍走 `dispatch_batch`——两条路径不叠加。
- 崩溃恢复与结转（#87，内核零改动）：进程在 streaming 中退出时，宿主重启调用
  `state::mark_interrupted` 把恢复出的 streaming turn 置 `interrupted=true`（`status="Interrupted"`）
  并立即持久化；`TaskSnap::open()` 把 interrupted 计为未完成，`finished_link` 不再把中断条目
  当已完成，`should_carry` 把已批准/已开始的未完成条目（含中断）顺延到下一计划，风险标 high。
  内核侧沿用既有 `NeedsReview`：提交时 `plan_item_id` 写进 `TaskSpec.meta.eb`，审核裁决成功后
  `KernelBridge::take_review_resolutions` 返回 `ReviewResolution`，Runner 回写匹配会话
  （`ConfirmedExited`/`Abandon` 转 Failed 并保持未完成，`StillRunning` 保留中断且 `failure_unseen=true`）。
  `StillRunning` 表示旧 dispatch 仍在运行：宿主置 `Task.adopted=true`（侧栏状态保留中断/Failed），
  `TaskSnap::open()` 排除 adopted，`should_carry` 不再结转该条目（避免批准下一计划时与旧 attempt
  并行双派发）；`mark_interrupted` 同步置 `failure_unseen` 供 UI 提示。宿主桥接层把 adopted dispatch
  id 原子持久化到内核目录 `review-adopted.json`；重启 reconcile 遇到已采纳 dispatch 时静默重放
  `StillRunning` 裁决并照常发出 `ReviewResolution` 自愈宿主回写，不再弹出审核请求。宿主
  `state::save` 改为同目录临时文件原子替换（失败保留旧文件），GUI/headless 用 `load_readable()`
  拒绝启动或从损坏/截断的 `tasks.json` 生成计划（这一轮仍未改 `crates/eb-kernel` 源码）。

### 13.14 跨入口审计核对与已知缺口

- 同一动作（`respond_approval`）经两个入口各执行一次：
  - 宿主 UI 权限弹层 → `EntryAudited{op: respond_approval, kind: control, allowed: true}`
    （实跑日志，经 CLI `audit` 入口回读）；
  - CLI 控制台 → `EntryAudited{op: respond_approval, kind: observer, allowed: true}`
    （`crates/eb-kernel-cli/tests/operator.rs`）。
  两条记录字段形状一致，只有 `session` 与 `kind` 不同；两者都由会话种类推导，入口层无法
  伪造。
- 同一日志内两种入口并存：`create_run` / `add_task` / `dispatch_batch`（control）与
  `resolve_review`（observer）出现在同一条耐久日志里。
- 单 owner 约束使「同一日志里两个入口回答同一个审批」不可能：未决审批不跨 owner 重启
  存活，而一个目录只有一个 owner。因此核对以「同一 op、两条日志」加「同一日志、两种
  kind」两种方式给出。
- **已知缺口（报告，不在本轮修，内核语义冻结）**：§13.7 声称被拒与被允许在日志里对称
  可见，但 `respond_approval` / `revoke_approval` / `resolve_review` / `resume_control` /
  `create_run` / `add_task` 走 `audit_ok`（只记成功），被拒调用（例如 `NotPending`、
  陈旧 `grant_version`）**不落** `EntryAudited`；`require_run_owner` 的 `NotFound` 分支
  同样不审计。入口层只能从返回错误看到拒绝，日志并不对称。

### 13.15 跨入口审计对称性收尾（本轮，关闭 §13.14 的两项缺口）

§13.14 报告的缺口里，`respond_approval` 与 `resolve_review` 两项在本轮闭合（内核语义不变，
只改审计的写入点与覆盖范围）：

- **`resolve_review` 的审计行改为裁决落定后发出**。此前 `audit_ok` 写在裁决应用**之前**：
  裁决路径上的任何失败（状态转换、`persist`、事件追加）都会留下一条 `allowed=true` 的记录，
  而日志里并没有对应的裁决——审计声称了一个它没发生的决定。现在入口按**结果**写一行
  `EntryAudited{op: resolve_review}`：成功在裁决与 `ReviewResolved` 落定之后写，被拒写
  `allowed=false` 并带内核错误原文。**每次调用恰好一行**。
- **`respond_approval` 的被拒调用落审计**。`NotFound` / `NotPending` / `Expired` /
  `StaleApproval` 此前只从返回值可见；现在同样写 `EntryAudited{op: respond_approval,
  allowed: false, reason}`。记录是授权本体（任何存活会话都可回答），所以被拒与被允许
  在日志里对称。
- **归属拒绝仍按既有约定记 `op: "run_owner"`**（`require_run_owner` 内），因此一次被归属
  拒绝的 `resolve_review` 现在有两行：`run_owner`（归属明细）+ `resolve_review`
  （入口结果）。其余入口的归属拒绝语义不变。
- 回归探针（`crates/eb-kernel/tests/phase2.rs`）：
  `a_refused_approval_answer_is_audited_like_an_accepted_one`（陈旧版本 / 未知 id / 重复
  应答三种拒绝 + 一次允许，逐条核对 `allowed` 与 `reason`）与
  `a_review_verdict_is_audited_after_it_is_durable_and_refusals_are_audited_too`
  （断言允许行的 `seq` **大于** `ReviewResolved` 的 `seq`，即审计不早于裁决）。两条探针
  经变异验证：临时改回旧实现后均失败（review 探针正是被「审计行必须晚于裁决」这条断言
  抓住），恢复修复后全绿。

**`require_live` 拒绝（`ShuttingDown`）不落审计——这是刻意的已知边界，不是遗漏**：
`require_live(&self, op: &str)` 不接收会话参数，没有会话就没有身份绑定，而 §13.7 的前提是
入口**不能自封身份**；写一条无 `session` / `kind` 的 `EntryAudited` 会让审计行失去它唯一
的归属依据。`create_run` / `add_task` / `dispatch` / `schedule_run` / `retry_task` /
`send_message` / `deliver_messages` / `ask_question` / `migrate_legacy_plan_grant` 在内核
停止后的拒绝目前只能从返回值看到。要闭合它必须给 `require_live` 传入会话并逐入口改签名，
属于独立的一轮，本轮不动（内核语义冻结）。

**仍未闭合（报告）**：`create_run` / `add_task` / `resume_control` / `revoke_approval` 仍走
`audit_ok`，其自身错误（幂等键冲突、`NotFound`、终态 `Forbidden`、审批 `NotFound`）不落
审计；`require_run_owner` 的 `NotFound` 分支同样不审计；`revoke_approval` 对已 `Invalidated`
记录的幂等早返回不写任何审计行。其余变更类入口（`dispatch` / `dispatch_batch` /
`cancel_run` / `cancel_dispatch` / `send_message` / `deliver_messages` / `ack_read` /
`mark_handled` / `settle_message` / `wake_coordinator` / `ask_question` / `answer_question` /
`schedule_run` / `retry_task` / `requeue_blocked`）本就按结果写审计，允许与拒绝对称。

入口层还有一处边界（既有行为，本轮未改）：CLI `approve` 在调用方**未**显式给
`--grant-version` 且记录不存在时，于入口层直接返回「approval not found」
（`crates/eb-kernel-cli/src/operator.rs`），不进入内核，因此也不落审计行；带
`--grant-version` 或记录存在时走内核，被拒会落 `EntryAudited{allowed: false}`。

### 13.16 MCP 入口：最终决策（不再推迟）

§13.12 记的是「本轮不做」。本轮给出**最终决策**：**不实现 stdio MCP server**。内核控制面
对外的入口形态就此定格为 CLI operator（§13.10/§13.11），MCP 不作为它的第二个传输层。

理由（逐条对应现状证据）：

1. **能力零增量**：MCP 能暴露的 tools 就是 `mailbox` / `approve` / `wake` / `audit`，与
   `operator::execute` 完全同构；第三个传输层不带来任何新语义。
2. **审批这一入口 MCP 进程结构上够不到**：未决审批不跨 owner 重启存活（reconcile 失效全部
   未决审批），而一个目录只有一个 owner、内核不提供跨进程 attach。MCP server 进程要么自己
   当 owner（宿主窗口就不能再拥有该目录），要么只能作 Observer 且够不到活宿主的未决审批——
   后者只剩只读查询（`mailbox` / `audit`）与 `wake`，仍是 CLI 的子集。
3. **身份绑定要单独一轮**：`SenderRole` 由会话种类推导、入口不能自封身份（§13.7）；MCP
   客户端身份到内核会话需要一层映射与拒绝策略，不是包一层协议就能安全成立的。
4. **成本与攻击面不划算**：workspace 里没有任何 MCP server 依赖（无 SDK），手写 JSON-RPC
   帧与工具分发解析器必须按敌意输入设计（截断、超长、嵌套、声明尺寸撒谎——见 AGENTS §17），
   这是一个新的攻击面，换来的能力是 0。

**后续计划与触发条件**（不是「以后再说」，而是明确的前置条件）：当宿主提供**进程内
Observer 通道**（宿主 owner + 第二个 Observer 会话 + 进程内 IPC）之后，才在其上包一层 stdio
MCP server，tools 映射到与 CLI 相同的 `operator::execute`，身份与审计沿用内核会话；届时
§13.15 的对称性要求对 MCP 入口同样成立——每条 tool 调用恰好一条 `EntryAudited`，被拒调用
同样 `allowed=false` 可查。在此之前，仓库里**不**存在任何 MCP server。

### 13.16.1 触发条件满足后的重评估与落地（2026-12-18，issue #55 P2）

§13.16 的触发条件已满足：宿主 `KernelBridge` 在**本进程内**持有内核 owner，并且已经能开第二个
Observer 会话（`Kernel::observer_session()`，review 裁决走的就是这条路）。据此重评估，结论与
落地如下——**仍然不实现 stdio MCP server**（§13.16 理由 2 的跨进程约束未变：GTK 宿主进程没有
stdio 可供服务，另起进程要么抢 owner、要么够不到活宿主的未决审批），改为在**宿主进程内**提供
MCP 入口，传输沿用宿主既有的 HTTP 约定（loopback + 能力 token）。**不做任何跨进程 attach/
接管**，§13.16 的原决策在这一点上保持不变。

- **入口**：`crates/eb/src/mcp_entry.rs`。只接受一个已打开的 `Kernel` 句柄：不自开数据目录、
  不调用 `Kernel::shutdown`（observer 退出不取消任何东西）。默认关闭，操作者显式给端口与
  token 才启动（`EVOBUDDY_MCP_ENTRY=1` + `EVOBUDDY_MCP_ENTRY_PORT` +
  `EVOBUDDY_MCP_ENTRY_TOKEN`）；宿主不生成、不打印、不落盘凭据。绑定 `127.0.0.1`，路径
  `/t/<token>/mcp`，POST-only，单条 JSON-RPC 消息、无批量、纯 JSON 响应（无 SSE、无服务端
  主动消息）。传输层检查沿用 `plugin_web_server` / `preview_web_server` 的既有做法：Host
  白名单、Origin、`Sec-Fetch-Site: cross-site`、常量时间 token 比对，以及头/体/连接数上限。
- **工具目录（仅 Observer 可达）**：`kernel_mailbox`（只读）、`kernel_audit`（只读）、
  `kernel_status`（只读）、`kernel_approve`（经内核审批中介，与 CLI operator 同一条路径、
  同一套检查，无绕过）、`kernel_wake`（只写唤醒标记，不代为投递/ack）。需要控制会话的操作
  （create / adopt / cancel / dispatch / retry / schedule）**不在目录内**；以这类名字调用会被
  拒绝并落审计。读工具不需要额外授权。
- **身份绑定**：每个 MCP 会话在 `initialize` 时由内核开**恰好一个** Observer 会话。客户端
  持有的 `Mcp-Session-Id` 是服务端不透明句柄（32 位十六进制、线性常量时间比对、会话数上限 8、
  空闲 30 分钟回收）；审计行里的 `session` / `kind` 由内核会话推导，客户端的 `clientInfo` 被
  忽略且不进审计行——入口无法自封身份（§13.7）。
- **审计规则（§13.15 的对称性对 MCP 入口成立）**：每条 `tools/call` **恰好一条** `EntryAudited`。
  委托给内核变更入口的工具（`kernel_approve` → `respond_approval`、`kernel_wake` →
  `wake_coordinator`）由该入口按结果写；其余（只读查询、入口层参数拒绝、未知工具、未认证
  调用、把 `tools/call` 当 notification 发送）由新增的 `Kernel::audit_entry` 写
  `op="mcp_tool_call"`。审计行落盘失败则整个调用失败（fail closed，不返回数据）。
- **传输层拒绝不写审计行**：Host 不匹配、token 错、跨站、content-type 不对、解析失败、批量、
  超长 body、非 POST 都在工具分发之前返回——探测 token 不得增长持久日志。唯一例外是
  **未认证的 `tools/call`**：它按入口自己的匿名 Observer 会话记一条 `allowed=false`。
- **触碰冻结边界披露（AGENTS §20）**：`crates/eb-kernel` 只新增一个公开方法
  `Kernel::audit_entry(session, op, target, allowed, reason)`——身份取自 `session`，不新增枚举
  变体，不改任何既有入口的语义；`crates/eb` 只新增 `KernelBridge::kernel()`（只读句柄，宿主
  control 会话仍只由 `kernel_bridge` 自己关闭）。
- **已知边界（未做，非缺口）**：无 SSE / 服务端主动消息，无 resources / prompts；`kernel_wake`
  不重投递邮件（外部客户端不是收件人，且一次调用必须只留一条审计行）；读工具沿用内核既有的
  物化（`all_messages()` / `events_since()`，与 CLI operator 相同），行数封顶并带 `truncated`
  标志；§13.14 / §13.15 记下的 CLI `approve` 未审计边界**仍然存在**，本轮未改。

回归探针：`crates/eb/src/mcp_entry.rs` 的 6 项（目录边界、每调用恰好一条审计行、身份来自内核、
只有已认证 POST 能到达工具、会话数有界、MCP 客户端回答活宿主未决审批且该轮正常收敛），以及
`crates/eb-kernel/tests/phase2.rs` 的
`an_entry_layer_audit_line_takes_its_identity_from_the_session_and_survives_a_restart`
（身份取自会话 + 跨重启持久）。变异验证（AGENTS §10）：去掉只读路径的审计行、让委托调用由
入口再写一行、让 `audit_entry` 不从会话推导角色、把 token 比对跨度截短到前 8 字节——四项变异
分别被探针抓住，随后已恢复原实现。
