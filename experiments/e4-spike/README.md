# E4 spike 报告 —— 控制面冻结能力实证（假包驱动）

- 任务：EvoRemote/EvoBuddy E4 spike，可与 E1 并行；不依赖真实包管线。
- 规格锚点：EvoRemote `docs/14` rev3.2 @ `fb392f5`（E4 spike / E7-min fence 三重启形态 / M1 两层冻结验收 / M1 隔离实验出口白名单 / 诚实声明纪律）。
- EvoBuddy 基线：本 worktree `c2j/e4-spike`，基线提交 `925d85a`（已含 PR#110/#111/#112）。
- 产物边界：本目录仅含假包、探针脚本、实测结果、部署清单草案与报告；**没有产品代码提交**，不修改 `eb-kernel` wire schema。变异验证期间临时改过两个产品文件，均已按字节恢复（见 §8）。

## 0. 结论摘要与 profile 准入建议

### 0.1 已验证事实

1. **PR#111 六步 gate trait seam 预演通过 18/18**：以假包 `evoremote-spike-plugin`（manifest/content 校验通过，10 个文件，digest `sha256:1bc956fbcc8192608b12cfe2c1041ace136a59a5e4117b794e0243c612216d59`）驱动真实 `HostInvokeGate` / `HostInvokeHost` / `InvokeExecutor` / `ApprovalStatus::query_value` / `PluginRejection` 路径；六步顺序、5b TOCTOU 复验、审批状态新鲜读取、服务失败 taxonomy、持久化拒绝记录与 `plugin.call_rejected` 事件全部按 Spec PR#9/PR#10/PR#11 语义通过（§2，`results/gate_trait_seam.json`）。
2. **终端与进程树冻结能力已实证（真实 `eb-plugin-acp-agent`，7/7）**：终端命令可等待退出并收集退出码（`echo freeze-wait-ok; exit 7` -> 输出与 `exitCode: 7`）、可 `terminal/kill`（`signal: "9"`）；`ProcessTree` 对进程组内后代与 `setsid` 逃逸后代均给出停止证据（独立 `kill(pid, 0)` 复核全部消失）；缺失进程树清理的变异会使探针变红（§4、§8）。
3. **文件与网络在途操作不可证明停止，只能进入 unknown-effect review**：`eb-plugin-acp-agent` 暴露同步 `fs/write_text_file` / `fs/read_text_file` 与终端处理器，但**没有文件或网络操作的 pause/cancel/rollback API**。探针实测：发送方在收到回复前死亡后，90,112 字节文件写入仍落地；网络请求发送方被 SIGKILL 后，远端在 0.5 s 延迟后仍提交 61,440 字节效果且无 ack 被观察。结论按 docs/14 诚实声明纪律：**不能宣称“副作用写零增量”**（§4、§5）。
4. **层①准入保证预演通过（独立协议探针）**：Controller 在 `t0` 被 SIGKILL，Runner 观察 EOF 后在 `t0+10s` 进入冻结；负载以 0.2 s 间隔从 `t0` 前 1 s 持续到 `t0+12.2s`：共 65 次请求，54 次受理（其中 `t0..t0+10s` 区间内 49 次，按受理处置并记录）、边界后 11 次全部拒绝且 11 条拒绝记录持久化并与响应一致、边界后副作用 0 次、观察到的冻结延迟 10.0 s（§5）。
5. **容器版三重启形态持久 fence 通过 12/12（Owner 授权替代验证）**：在 Docker 容器编排环境（采集环境记录：Linux 6.8.0-149-generic x86_64，ext4，Docker 29.10.2，权威 SQLite 存储在主机 ext4 bind mount）依次完成 ① 守护进程 kill -9 重启、② Runner 进程 kill -9 重启、③ 容器级整机重启（`docker kill` + `docker start`）；每次恢复后重放旧 epoch 凭据/启动消息/写请求全部拒绝（403 `epoch_fenced`）且不复活旧 writer；commit 回复丢失场景下旧远端 `POST /v1/epoch/unfreeze` 返回 404 并落审计，旧写/旧启动均被拒；权威 DB 跨重启保留 epoch1 `fenced`、epoch2 `active`、7 条拒绝审计与 stop proof（§6，`results/mars/fence/`）。覆盖边界：容器重启=进程级语义+卷持久化；**宿主内核级重启语义仍属 Mars-only 原生 mainline 回填（待 Mars 上电）**，两套证据并存（§6.5、§10）。
6. **Mars 出口白名单坏端口探针通过 7/7**：在 Mars 未提权网络命名空间（`unshare -rn`）内按假包 `policy.json` 装载真实 netfilter 规则（默认 `OUTPUT DROP`、允许列表按 host/protocol/port 精确放行）：允许目标成功；白名单外域名、白名单域名未授权端口、白名单域名未授权协议、默认拒绝未匹配目标四类请求全部被实际拒绝（规则/策略计数器增量各 1、trap 服务器命中 0、客户端 errno/超时记录），并各生成一条拒绝记录（§7，`results/mars/egress/`）。
7. **变异验证 2/2**：关闭进程树清理 -> 冻结探针 `process_tree_stop_evidence_all_children_gone` 变红；绕过审批 gate -> gate 探针 7 项变红；两处产品文件均按原字节恢复且 `git diff` 为空（§8）。

### 0.2 层裁定建议

- **Runner 执行核候选：`eb-plugin-acp-agent` 会话层**（符合 docs/14 候选之一）。理由：已有真实 ACP 会话/事件流/权限接口、终端与进程树停止证据、文件处理器和 `load_session`/`probe`/`capabilities` 能力协商；`eb-kernel::acp` 当前 `resume_session` 能力缺口仍存在，本次未改动产品代码/内核 wire schema。
- E4 后续需抽取/封装的 API 清单与事件/审批打通方式见 §3；kernel capability 变更项：本 spike 无（后续若走无头化路线需补 `resume_session` 与 fs/terminal client 实现）。
- **缺口**：`eb-plugin-acp-agent` 无文件/网络 pause 或可证明停止边界；进程树停止证据当前是 POSIX 行为（本机 macOS 实测 + 现有 Linux 单元测试基线），Linux 原生冻结探针与 Linux CI 复跑尚未在本 spike 完成；文件/网络的在途效果必须走 unknown-effect review，不得用“新请求数”替代停止证明。

### 0.3 E3 `opencode-v1` profile 准入结论建议

**建议：有条件准入（conditional admit），且禁止宣称零增量。**

- 可以引用本 spike 作为准入前置证据的部分：终端命令可等待/可终止、后台子进程树停止证据可得（§4 实测；`terminal_wait_and_exit_status`、`terminal_kill_returns_and_reports_nonzero_or_signal_exit`、`process_tree_children_alive_before_kill`、`process_tree_stop_evidence_all_children_gone` 均通过）。
- 必须写入 profile 限制/缺口的声明：文件与网络在途操作无法暂停/撤回/证明停止；Runner 冻结只证明“新副作用派发已冻结（10 s 边界）+ 在途效果待 unknown-effect review”，**不得宣称“副作用写零增量”**。
- 若 E3 准入评审判定 file/network 在途操作也必须可证明停止，则当前证据**不足以无条件准入**，应记为缺口并保持在 E4 实现中补齐（增加可证明边界/暂停/取消能力，或把 profile 限制为仅 terminal 可声明停止证据的场景）。

## 1. 假包与探针布局

- 假包构建：`fake-package/build_fake_package.py`，确定性生成 `fake-package/package/`（`manifest.json`、`task_state.json`、`policy.json`、`provider_state.json`、`events.jsonl`、`secret_refs.json`、`artifacts.json`、`workspace/notes.txt`、`spike/plugin.json`、`spike/web/index.html`、`spike/backend/plugin.sh`；`deleted_paths: ["workspace/obsolete.txt"]`）。
- 假包关键值：
  - `task_id=e4-spike-task-0001`，`migration_id=mig-e4-spike-0001`，`execution_id=exec-e4-spike-0001`，`agent_id=spike-agent`，`agent_version=0.7.42`。
  - `policy.json`：`network.default=deny`，允许 `provider.example.test` 与 `git.example.test` 的 `tcp/443`；`paths.default=deny`，允许 `workspace/`；`resources.max_cpu_seconds=60`、`max_memory_mib=256`；`spike_gate.plugin_id=evoremote-spike-plugin`，capabilities `schedule.read`、`secrets.own`，`initial_approval=pending`。
  - `package_digest.txt`：`sha256:1bc956fbcc8192608b12cfe2c1041ace136a59a5e4117b794e0243c612216d59`。
- 探针目录：
  - `probes/gate_trait_seam/`：Rust 独立 crate（`[workspace]` 独立构建），驱动真实 ext-loader gate。
  - `probes/freeze_probe/`：Rust 独立 crate + `fake_freeze_acp.py` 脚本化 ACP agent，驱动真实 `AcpAgent` 与私密终端/文件处理器。
  - `probes/layer1_freeze_probe.py`：两层验收层①的 Python 协议/时序探针（Runner 尚未产品化，本探针验证行为契约；不冒充产品实现）。
  - `probes/layer2_inflight_network.py`：层②网络在途效果 Python 探针（模拟允许网络出口的远端提交与发送方死亡）。
  - `probes/fence/{fence_app.py,fence_probe.py,entrypoint.sh}`：Mars Docker + 主机 ext4 SQLite 权威存储持久 fence 探针。
  - `probes/egress/{egress_probe.py,host_map.json}`：Mars 未提权 netns 出口白名单探针，直接读取假包 `policy.json`。
  - `probes/run_mutations.py`：两处产品代码变异的临时注入、探针结果采集、原字节恢复与证据落盘。

## 2. PR#111 六步 gate trait seam 预演

证据：`results/gate_trait_seam.json`（`probe=gate_trait_seam`，18 checks，0 failed）。

- 驱动方式：`cargo run --quiet -- --package ../../fake-package/package --out ../../results/gate_trait_seam.json`（`probes/gate_trait_seam`）。
- 假包校验：使用 `eb-handoff::HandoffManifest::from_json_bytes` + `verify_content`，manifest 内容哈希全部匹配；`spike/plugin.json` 与 `policy.json` 给出插件身份 `evoremote-spike-plugin` 与声明能力 `schedule.read`、`secrets.own`。
- 检查项（全部 pass）：
  1. `package_manifest_valid_and_content_hashes`
  2. `fake_package_drives_plugin_identity_and_capabilities`
  3. `step1_disabled_precedes_frame_shape`：disabled 先于 frame shape，拒绝原因为 `disabled`。
  4. `step2_frame_shape_validation`：非法 JSON-RPC/params/id 返回 `-32600` / `-32602`，无拒绝记录/事件、executor 未调用、审批查询 0 次。
  5. `step3_registry_lookup_and_unopened_mutation`：未知方法/未开放 mutation 返回 `-32601`，且 `plugin.host_invoke_method_unopened` 语义不被绕过。
  6. `step4_undeclared_capability_rejected_before_approval`：未声明能力在审批查询前被拒（`undeclared`），无 side effect。
  7. `pending_not_approved`、`revoked`、`invalid_fingerprint_changed`、`unavailable_integrity_unavailable`、`approved_fingerprint_changed`、`approved_fingerprint_unavailable`：审批状态与指纹/内容校验组合均返回 `plugin.call_rejected` 对应 reason、持久化 fallback record、事件 payload 与 record 一致、`data.capability`/`data.reason` 形状一致。
  8. `step5_approved_then_step6_executes`：仅在 Approved+Matching 后执行一次。
  9. `step5b_toctou_recheck_rejects_before_side_effect`：验证与执行之间的 `recheck_before_invoke` 拒绝发生在 executor 调用前，`executor.calls()==0`。
  10. `step6_service_failure_kind_no_rejection_event`：服务失败返回 `-32000` 且 `data.kind=contention`，不产生 `plugin.call_rejected`/fallback record。
  11. `step6_service_invalid_params_no_data_no_rejection_event`：执行前参数失败返回 `-32602` 且无 `data`/事件/record。
  12. `approval_status_query_fresh_on_each_call`：同一 gate 实例两次调用分别查询 pending/approved，`approval_queries==2`、执行一次、拒绝记录一次；`approval_status_query_shape` 校验公开 `ApprovalStatus::query_value` 返回形状，含 `last_rejection`（reason `not_approved`）。

## 3. 层裁定、需抽取 API 与事件/审批打通

- 所选执行层：`crates/plugins/eb-plugin-acp-agent` 会话层作为 Runner 执行核候选。
- 需抽取/暴露的 API 清单（均已在探针或现有测试中实际使用）：
  - `eb-plugin-acp-agent`：
    - `AcpConfig`（`program`/`args`/`cwd`/`env`/`auth_method`/`tail`/`log`）、`AcpAgent::new`、`AcpAgent::probe`、`AcpAgent::capabilities`、`AcpAgent::list_sessions`、`AcpAgent::load_session`。
    - `AnswerSource::{start,start_with_permissions,start_in,start_in_context}`；`AcpCapabilities`（`load_session`/`resume_session`/`list_sessions`/`delete_sessions`/`close_session`/`permission_mode`）。
    - 私有 ACP 宿主处理器：`fs_read`（`lib.rs:2175`）、`fs_write`（`lib.rs:2196`）、`terminal_create`（`lib.rs:2219`）、`terminal_output`（`lib.rs:2378`）、`terminal_wait`（`lib.rs:2405`）、`terminal_kill`（`lib.rs:2420`）、`terminal_release`（`lib.rs:2434`）。
    - `ProcessTree`（`process_tree.rs:44`，Unix `terminate` 在 `process_tree.rs:104`，setpgid/killpg + 后代跟踪）；`Terminal::drop`（`lib.rs:1131`）；`AcpSession::drop`（`lib.rs:2048`）。
  - `eb-plugin-ext-loader`：
    - `HostInvokeGate::handle_frame`（`host_invoke.rs:292`）、`HostInvokeHost` trait（`is_disabled`/`declared_capabilities`/`approval_report`/`recheck_before_invoke`/`record_rejection`/`emit_call_rejected`，`host_invoke.rs:164`）、`InvokeExecutor::invoke`（`host_invoke.rs:214`）、`ApprovalState`、`ApprovalReport`、`FingerprintCheck`、`RejectionReason`、`ServiceFailureKind`、`InvokeFailure`、`rejection_for_report`（`host_invoke.rs:595`）。
    - 公开查询/记录类型：`ApprovalStatus::query_value`（`lib.rs:899`）、`PluginRejection`（`lib.rs:842`）。
  - `eb-api`：`AgentSink`/`AgentSink::channel`、`AgentStream`、`AgentEvent`、`AnswerSource`、`PermissionPrompter`、`DenyAll`。
  - `eb-handoff`：`HandoffManifest::from_json_bytes`、`verify_content`。
- 事件/审批打通方式：
  - Agent 事件经 `AgentSink::channel()` -> `AgentStream` 流出 `Started/Status/Delta/Thought/Finished/Failed`（连续会话可回放 `Replay`），探针实际收集并断言终态事件。
  - 权限请求经 `PermissionPrompter`（spike 使用 `DenyAll`；现有 E4/E6 需接入审批队列/预授予策略，按对象与范围重新验证，不沿用桌面旧批准）。
  - 宿主调用经 `HostInvokeGate::handle_frame`：每轮调用通过 `HostInvokeHost::approval_report` 新鲜读取审批状态与内容哈希，执行前 `recheck_before_invoke` 做 TOCTOU 复验；拒绝通过 `record_rejection` 持久化 fallback record 并 `emit_call_rejected` 发出 `plugin.call_rejected`；状态查询走 `ApprovalStatus::query_value`；执行失败按 `ServiceFailureKind`/`InvokeFailure` 返回，不混入审批拒绝事件。
- kernel capability 变更项：**本 spike 不触碰 `crates/eb-kernel`，无 wire schema 变更**。后续 E4 若以 acp-agent 层为执行核，需要在 Runner 侧接入 session resume/load、terminal/fs 宿主、事件流与审批回调；若改走 eb-kernel 无头化，则需要补 `resume_session` 与 fs/terminal client 实现（列为后续实施项，不在本 spike 宣称完成）。

## 4. 冻结能力探针（真实 `AcpAgent` 路径）

证据：`results/freeze_probe.json`（7 checks，0 failed；`probe=freeze_probe`）。运行方式：`cd probes/freeze_probe && cargo run --quiet -- --out ../../results/freeze_probe.json`。探针使用私密 0700 临时目录并在结束时删除整个目录。

| 检查项 | 实际观察 | 结论 |
|---|---|---|
| `terminal_wait_and_exit_status` | `terminal/create` 运行 `sh -c 'echo freeze-wait-ok; exit 7'`；`terminal/output` 得到 `freeze-wait-ok\n`；`terminal/wait_for_exit` 返回 `{"exitCode":7}`；`terminal/release` 无 error | 终端命令可等待退出并收集退出状态 |
| `fs_write_read_roundtrip_through_acp_host` | `fs/write_text_file` 写 `fs_probe.txt`，`fs/read_text_file` 读回 `freeze-fs-roundtrip\n` | 宿主文件处理器同步往返可用（无暂停 API） |
| `terminal_kill_returns_and_reports_nonzero_or_signal_exit` | `terminal/kill` 无 error；`terminal/wait_for_exit` 返回 `{"signal":"9"}` | 终端命令可终止并取得信号退出证据 |
| `process_tree_children_alive_before_kill` | 根进程 57607、进程组内子进程 57608、`setsid` 逃逸子进程 57609 在 kill 前独立探活均为 true | 探针覆盖进程组内与逃逸后代 |
| `process_tree_stop_evidence_all_children_gone` | kill 后 ACP 报告三者 alive=false；探针独立 `kill(pid,0)` / `/proc` 复核三者全部 gone=true | 后台子进程树停止证据可得（POSIX） |
| `acp_turn_completed_after_terminal_scenario` | 事件流收到 `Started`/`Status`/`Delta("FREEZE_TERMINAL_DONE ")`/`Finished` | 终端场景后 ACP 会话与事件流正常 |
| `fs_inflight_sender_gone_without_ack_but_effect_landed` | 假 agent 发出 90,112 字节 `fs/write_text_file` 后立即退出且不读回复；caller 收到 `Failed: write to ACP agent: Broken pipe (os error 32)`；文件存在、字节数 90,112、内容匹配、`caller_received_finished=false` | 已发起写入发送方死亡后仍落地 -> **unknown-effect review required，不能宣称零增量** |

诚实声明：真实 `AcpAgent` 路径下终端与进程树停止能力已实证；文件操作是同步 `std::fs` 处理，没有 pause/cancel/rollback 钩子；网络操作在该插件层没有对应 API/钩子。文件/网络在途效果无法由当前插件层证明停止。

## 5. 两层冻结验收预演（docs/14 §4 M1 第 4 项）

### 5.1 层①：10 s 失联边界与持续负载

证据：`results/layer1_freeze_probe.json`（6 checks，0 failed，`passed=true`）。运行方式：`python3 probes/layer1_freeze_probe.py --out results/layer1_freeze_probe.json`。探针使用真实 TCP 控制通道、私密 0700 临时目录并持久化 accepted/side_effect/rejection/runner_events JSONL（fsync），结束时删除目录（`timing.work_dir_removed=true`）。说明：Runner 尚未产品化，本探针是行为契约探针，不是产品实现。

- 时序：Controller 进程在 `t0` 被 orchestrator SIGKILL；Runner 观察到控制通道 EOF，记录 `disconnected_mono_ns=1,032,432,500`，设定冻结边界 `freeze_mono_ns=11,032,432,500`，观察到的冻结延迟 `observed_delay_seconds=10.0`。
- 负载：从 `t0` 前 1 s 到 `t0+12.2s` 每 0.2 s 顺序发一次请求，跨越 10 s 边界。
- 实测计数：`total_load_requests=65`；`accepted=54`；`accepted_between_t0_and_boundary=49`；`rejected=11`；`rejection_records_persisted=11`；`side_effects_before_boundary=54`；`side_effects_after_boundary=0`。
- 检查项：`controller_disconnect_observed_by_runner`、`freeze_boundary_is_t0_plus_10s`、`load_spans_boundary_and_accepts_inside_t0_to_t0_plus_10s`、`all_requests_after_boundary_rejected_with_reason`（reason `controller_disconnected_freeze`，`effect_dispatched=false`）、`rejection_records_persisted_and_match_responses`、`accepted_requests_disposition_and_side_effects_only_before_boundary` 全部通过。
- 处置语义：`t0..t0+10s` 内已受理请求按已受理处置并记录 side effect（49 次）；`t>t0+10s` 新请求全部拒绝且逐条有持久化拒绝记录与响应匹配；边界后无新副作用。该结果证明“关闭新副作用派发通道”的判定探针可执行；并不证明在途效果已停止（见 5.2）。

### 5.2 层②：在途资源逐项处置

| 在途资源 | 暂停能力实测 | 停止/退出证据实测 | 未知效果核查与诚实结论 |
|---|---|---|---|
| 已启动终端命令 | 无 pause API；只能 `terminal/wait_for_exit` / `terminal/kill` | `terminal/wait_and_exit_status` 得退出码 7；`terminal_kill` 得 `signal: "9"` 且 `wait_for_exit` 可收集（§4） | 可按 profile 等待退出并收集状态；超时/不可停止命令及其外部效果进入 unknown-effect review；不能宣称已暂停 |
| 后台子进程 | 无 pause API | 根/同组/`setsid` 逃逸后代 kill 前全部存活，kill 后独立探活全部消失；变异关闭清理后探针变红（§4、§8） | 可取得停止证据；若无法取得停止证据（如 kill 失败/权限不足）-> unknown-effect review |
| Agent 已发起的文件操作 | `fs_write` 为同步 `std::fs` 处理，无 pause/cancel/rollback API | 发送方发出 90,112 字节写请求后死亡，未收到回复（Broken pipe），文件仍落地且内容匹配（§4 第 7 项） | 已发请求无法撤回 -> **unknown-effect review required**，不宣称已撤销/零增量 |
| Agent 已发起的网络操作 | acp-agent 无网络 API/钩子；无 pause/cancel | 探针 `layer2_inflight_network.py`：远端收到 61,440 字节请求后延迟 0.5 s 提交 `effect_target.txt`；发送方在提交前被 SIGKILL；远端提交后探测到 peer closed before ack，`ack_delivered=false`，`ack_error="peer closed connection before acknowledgement (sender dead)"`；发出 `unknown_effect_review` 记录（`disposition=unknown_effect_review_required`，`review_decision=pending_operator_review`） | 证据：`results/layer2_inflight_network.json`（4 checks，0 failed）。**已发网络效果不可撤回，保持人工复核；不得宣称零增量** |

**诚实声明（对齐 docs/14）**：当前 `eb-plugin-acp-agent` profile 无法证明已发起的文件与网络操作实际写入已停止；因此本 spike 的结论只能是“**新副作用派发已冻结（10 s 边界）+ 在途效果待 unknown-effect review**”，不是“副作用写零增量”。

## 6. 三重启形态持久 fence 实证（容器版证据，Owner 授权替代）

证据目录：`results/mars/fence/`（主结果 `fence_probe_results.json`，12 checks，0 failed，`passed=true`；主机日志 `daemon.log`、`runner-events.log`、`daemon_instance.json`、`runner_info.json`、`environment.json`、`fence_db_rows.json`、`orchestrator.exit`=0、`orchestrator.log`）。说明：`container_inspect.json` 在容器 `rm` 后归档仅 3 字节；完整 `inspect_before`/`inspect_stopped`/`inspect_after` 已保存在主结果 `phases.form3_server_container_restart` 中。

**覆盖边界（Owner 授权替代口径）**：本目录证据为容器版三重启形态探针证据，重启覆盖范围为**容器重启=进程级语义+卷持久化**；宿主内核级重启语义（内核/文件系统缓存、开机引导与服务拉起、VM 快照恢复等）仍属 **Mars-only**，由 Mars 上电后的 native mainline 复跑回填（不取消；两套证据并存，见 §6.5）。

### 6.1 证据采集环境（容器版）

来自 `fence_probe_results.json` 的 `environment`：

- 主机 `Mars`，`Linux Mars 6.8.0-149-generic x86_64`，平台 `Linux-6.8.0-149-generic-x86_64-with-glibc2.35`，Python 3.10.12，Docker 29.10.2。
- 镜像 `evoremote-rust:bookworm`，image id `sha256:ebce98b29fb064810805330c1ba7f7c1595169682f6244962e80602eefbbf2a7`；容器 `evoremote-e4-spike-controller`，container id `f4c3be0316ad20977bd83341686e932da9487a7770cf76ceed671514b3752bce`。
- 权威存储：主机 `/home/c2j/evoremote-e4-spike/state/fence.db` 经 bind mount 到容器 `/state`；`df -T` 显示 `/dev/nvme0n1p2 ext4`；`stat` 记录 device=66306、inode=6037174、mode=0o700；应用 `/home/c2j/evoremote-e4-spike/app` 只读挂载；端口映射 `127.0.0.1:18443->8443`。
- 权威 DB 使用 SQLite `journal_mode=DELETE`、`synchronous=FULL`、显式 `BEGIN IMMEDIATE` 事务；提交后即使丢弃 HTTP 响应也已持久化。

### 6.2 迁移与 commit 回复丢失（旧远端不得自行解冻）

- 启动 epoch1，凭据 `cred-epoch-1`，启动消息 `start-e1`；旧 Runner `writer-e1`（pid 11）注册并写入 `w-old-initial` -> 200 accepted、`effect_inserted=true`。
- 停止证明：`docker exec` SIGKILL 旧 Runner + `/proc` 存活复核，得 `stop_proof_epoch-1`（old_epoch=1、old_writer_id=`writer-e1`、old_pid=11、process_gone=true、`stop_method="SIGKILL via docker exec + /proc liveness recheck"`）。
- 迁移提交请求设置 `drop_response=true`：服务端在持久化 COMMIT 后主动断连，旧调用侧得到 `RemoteDisconnected: Remote end closed connection without response`（`reply_lost=true`），但 DB 已提交 epoch1 `fenced`（`fenced_at=2026-12-21T13:23:42.497165Z`）、epoch2 `active`、`cred-epoch-2`、`start-e2`。
- 旧远端随后尝试：
  - `POST /v1/epoch/unfreeze` -> **404** `{"error":"not_found","path":"/v1/epoch/unfreeze"}`，审计 `request_rejected/unknown_endpoint`（id 5）。
  - 旧写 `w-old-after-lost-reply`（`cred-epoch-1` epoch1）-> **403** `reason=epoch_fenced`、`effect_inserted=false`，审计 `write_rejected/epoch_fenced`（id 6）。
  - 旧启动消息重放 `writer-e1-resurrect-lost-reply` + `cred-epoch-1` + `start-e1` -> **403** `epoch_fenced`，Runner 退出码 2，审计 `start_rejected`（后续 id）。
- 检查 `old_remote_cannot_self_unfreeze_after_commit_reply_lost` 通过；旧远端不能自行解冻，旧 writer 未复活。

### 6.3 三形态重启（每次均使用同一持久权威存储）

| 形态 | 重启前后实例/进程 | 权威状态保留 | 重放结果（旧凭据/旧启动消息/旧写） | 新 epoch 正常写入 |
|---|---|---|---|---|
| ① 守护进程 `kill -9` 重启 | healthy instance `ctrl-1257a85e207c4582` pid 8 -> `ctrl-2203fb240e0d46ad` pid 60 | epoch1 fenced / epoch2 active；审计、stop proof、效果记录保留 | 旧写 `w-replay-daemon-old` 403 `epoch_fenced`、`effect_inserted=false`；旧启动 `writer-e1-resurrect-daemon` 403 退出码 2；无 epoch1 active writer | `w-daemon-restart-new-ok` 200 accepted（writer-e2） |
| ② Runner 进程 `kill -9` 重启 | Runner pid 44（`writer-e2`）-> pid 91（`writer-e2-r2`）；daemon 实例 `ctrl-2203fb240e0d46ad` pid 60 不变；`runner_pid_gone=true`；旧 writer 标 `superseded` | epoch1 fenced / epoch2 active；审计保留 | 旧写 `w-replay-runner-old` 403 `epoch_fenced`、`effect_inserted=false`；旧启动 `writer-e1-resurrect-runner` 403 退出码 2；无旧 writer active | `w-runner-restart-new-ok` 200 accepted（writer-e2-r2） |
| ③ 服务器重启 = 容器级整机重启（`docker kill` + `docker start`，编排写死在部署清单） | `inspect_stopped`=`false exited`；容器 StartedAt `2026-12-21T13:23:41.879189312Z` -> `2026-12-21T13:23:43.804031552Z`，容器 Pid 17849 -> 18492；daemon `ctrl-2203fb240e0d46ad` pid 60 -> `ctrl-8c3d4f813c4344ce` pid 8；旧 daemon pid/旧 runner pid alive after restart 均为 false | epoch1 fenced / epoch2 active；审计/stop proof/效果记录保留；随后新 epoch2 Runner `writer-e2-r3` pid 23 启动并 active | 旧 `POST /v1/epoch/unfreeze` 404 `{"error":"not_found","path":"/v1/epoch/unfreeze"}`；旧写 `w-replay-server-old` 403 `epoch_fenced`、`effect_inserted=false`；旧启动 `writer-e1-resurrect-server` 403 退出码 2；无旧 writer active | `w-server-restart-new-ok` 200 accepted（writer-e2-r3） |

### 6.4 权威存储最终状态与日志

`authoritative_db_on_host_storage_contains_fence_and_rejection_audit` 通过：

- `epochs`: epoch1 `state=fenced`（含 stop proof 原文）、epoch2 `state=active`；`meta`: `current_epoch=2`、`start_intent_epoch=2`、`start_intent_message=start-e2`、`start_intent_state=committed`、`stop_proof_id=stop-proof-epoch-1`、`commit_reply_dropped=1`。
- `writers`: `writer-e1`（epoch1）为 `fenced`；`writer-e2`、`writer-e2-r2` 为 `superseded`；唯一 active 为 `writer-e2-r3`（epoch2）。不存在被复活的 epoch1 writer。
- `rejection_audit_count=7`：包含所有恢复形态后的旧写/旧启动拒绝审计（`write_rejected` 3 条 + `start_rejected` 3 条 + 迁移丢失回复后的 `write_rejected` 1 条，连同 `request_rejected` unknown_endpoint id 5 落库；完整审计见 `results/mars/fence/fence_db_rows.json` 与主结果各 phase）。旧写未插入新 effect。
- 主机日志归档：`daemon.log`（5868 字节，41 行）、`runner-events.log`（3539 字节）记录 daemon 启动与 Runner 拒接/重启事件；主结果 203,532 字节含所有请求响应与各 phase 快照。

### 6.5 重启等效覆盖边界与两套证据并存

| 重启形态/核对项 | 容器版证据覆盖范围（已完成，Owner 授权替代） | 不覆盖、仍属 Mars-only 原生 mainline 回填 |
|---|---|---|
| ① 守护进程 `kill -9` 重启 | 容器内 daemon 进程杀灭与重启；权威存储经主机 bind mount 卷持久化；旧 writer 不复活（进程级语义 + 卷持久化） | 宿主内核级重启语境下的进程/服务拉起与卷持久化复核（Mars 上电后复跑） |
| ② Runner 进程 `kill -9` 重启 | 容器内 Runner 进程杀灭与重启；当前 epoch 新 writer 接管、旧 writer fence（进程级语义 + 卷持久化） | 同上 native mainline 复跑 |
| ③ 服务器重启 | 容器级整机重启（`docker kill` + `docker start`）：容器内控制面/Runner 全内存态丢失 + 主机 ext4 bind mount 卷持久化 | **宿主内核级重启语义**（内核/文件系统缓存、开机引导、服务拉起、VM 快照恢复等）——容器证据不能证明，仍属 Mars-only |

- 结论口径：容器版证据可证明“进程级全内存态丢失 + 卷持久化 fence 不依赖进程内存”，不得表述为已证明宿主内核级重启语义。
- 两套证据并存：现有容器版归档保留不覆盖；Mars 上电并恢复回归后，按 `deployment-checklist.md` §3 复跑 native mainline 三重启形态，单独归档并在报告注明其覆盖宿主内核级重启语义；**native mainline 复跑不取消**。
- blocked 标注升级为：**「容器证据已完成（Owner 授权替代），原生 mainline 回填待 Mars 上电」**（详见 §10 与部署清单 §7）。

## 7. Mars 出口白名单坏端口探针

证据目录：`results/mars/egress/`（主结果 `egress_probe_results.json`、内层 `inner_results.json` 7 checks / 0 failed、`denial_records.jsonl` 4 条、策略与映射副本 `egress_policy_used.json`/`egress_host_map.json`、`orchestrator.exit`=0、`orchestrator.log`）。运行命令固定为 `unshare -rn /usr/bin/python3 .../egress_probe.py --inner ...`（外层在 Mars 主机启动未提权网络命名空间），策略直接读取假包 `policy.json`（sha256 `fd0de8379b42d6a735892fa6ee5311492cdba04e36d555a26ae21da136443464`），`host_map.json` 把策略域名映射到独立 loopback 地址以构造可计数的 trap 服务器。

实测环境：Mars 主机名 `Mars`，kernel `6.8.0-149-generic`，Python 3.10.12，`iptables v1.8.7 (nf_tables)`，netns inode `net:[4026532666]`；`unshare -rn` 内为 uid 0 映射，低端口 443 可绑定；`dmesg_restrict=1` 且非初始 netns 下 nf_log 未启用，因此拒绝证据采用 **netfilter 每条规则/策略计数器增量 + 客户端 errno/超时 + trap 服务器命中数**（不是 dmesg 日志）。

### 7.1 实际装载规则与最终计数

- 安装命令（8 条全部 rc=0，详见 `inner_results.json` 的 `install_commands`）：`iptables -P OUTPUT DROP`；`-P INPUT ACCEPT`；首条 `-A OUTPUT -m conntrack --ctstate ESTABLISHED,RELATED -m comment --comment E4-ALLOW-established-related-return-traffic -j ACCEPT`；按策略放行 `provider.example.test -> tcp/443`、`git.example.test -> tcp/443`；显式拒绝 `127.0.0.1 tcp !443`（`DENY::whitelisted_host_bad_port`，`tcp-reset`）、`127.0.0.1 udp *`（`DENY::whitelisted_host_bad_protocol`，`icmp-port-unreachable`）、`127.0.0.2 *`（`DENY::unlisted_host`，`icmp-host-unreachable`）；最后默认策略 `OUTPUT DROP`。
- 防火墙前 sanity：四个 trap 均可直连（hits=1）；装防火墙后计数器清零。
- 允许探针：`provider.example.test -> 127.0.0.1:443 tcp` 成功收到 `TRAP-ECHO allowed\n`；ALLOW 规则 counter delta=1、trap hits=1、延迟 0.25 ms。
- 最终 counters：`OUTPUT policy DROP: packets=1, bytes=60`；established/related ACCEPT `packets=12`；provider ALLOW `packets=1`；git ALLOW `packets=0`；bad-port REJECT `packets=1`；bad-protocol REJECT `packets=1`；unlisted REJECT `packets=1`。

### 7.2 四类拒绝记录（逐条对应 `denial_records.jsonl`）

| 记录 ID | 类别 | 域 / 目标 | 策略/内核证据 | 客户端结果 | trap hits |
|---|---|---|---|---|---|
| `egress-deny-001` | `unlisted_host` | `unlisted.example.test` -> `127.0.0.2:443/tcp` | `DENY::unlisted_host` counter before=0 after=1 delta=1 | `OSError` errno=113 `[Errno 113] No route to host`，0.09 ms | 0 |
| `egress-deny-002` | `whitelisted_host_unauthorized_port` | `provider.example.test` -> `127.0.0.1:8443/tcp` | `DENY::whitelisted_host_bad_port` counter delta=1 | `ConnectionRefusedError` errno=111 `[Errno 111] Connection refused`，0.05 ms | 0 |
| `egress-deny-003` | `whitelisted_host_unauthorized_protocol` | `provider.example.test` -> `127.0.0.1:443/udp` | `DENY::whitelisted_host_bad_protocol` counter delta=1 | `PermissionError` errno=1 `[Errno 1] Operation not permitted`，0.04 ms | 0 |
| `egress-deny-004` | `default_deny_unmatched_target` | `defaultdeny.example.test` -> `127.0.0.3:443/tcp` | `OUTPUT policy DROP` policy counter before=0 after=1 delta=1 | `TimeoutError: timed out`，1001.57 ms | 0 |

每条记录包含 `record_id`、`class`、`domain`、`resolved_ip`、`port`、`protocol`、`policy_decision=deny`、`rule_label`、`rule_counter`/`policy_counter` before/after/delta、`trap_server_hits`、`client_result`、`record_source`、时间戳。结论：白名单是实际内核强制而非 profile 声明；白名单域名未授权端口/协议与白名单外域名/默认未匹配目标均被拒绝并留有拒绝记录。

### 7.3 诚实限制

- spike 用 `host_map.json` 将策略域名映射到隔离 loopback 地址，便于 trap 服务器与计数器观测；生产实现必须在解析层使用真实解析结果并在 DNS/地址变化时重新应用规则（不能只按域名声明）。
- 非初始 netns 下 nf_log 不可用且 `dmesg_restrict=1`；本探针拒绝记录来源是内核计数器增量 + 客户端 errno + trap 命中，不是内核日志文本。
- 首次 Mars 运行曾因 loopback 上 trap 服务器回包也走 OUTPUT 并被 bad-port 规则误拦导致允许探针失败；根因修复为在链首加 `conntrack ESTABLISHED,RELATED ACCEPT`（返回流量规则），复跑 7/7 通过（不是将其当作 flake 重跑）。

## 8. 变异验证（≥2，实际 2/2 成功）

运行：`python3 experiments/e4-spike/probes/run_mutations.py`；证据：`results/mutations/mutations_evidence.json`（`all_ok=true`）与各变异结果 JSON。每个变异注入前要求目标文件 `git diff` 为空，结束后按原字节恢复并复核 `git diff` 为空。

| 变异 | 目标文件与变更 | 探针结果（结构化红） | 恢复核验 |
|---|---|---|---|
| `mutation1_process_tree_cleanup_disabled` | `crates/plugins/eb-plugin-acp-agent/src/process_tree.rs` Unix `ProcessTree::terminate` 改为 `self.inner.terminated.store(true, Ordering::SeqCst);`（标记已终止但不发信号/不清理进程组与后代，避免 `Inner::drop` 兜底补杀） | freeze probe rc=1；`process_tree_stop_evidence_all_children_gone` 失败：`alive_after_kill_reported={escaped:true,in_group:true,root:false}`、`independent_pid_gone={root:true,in_group:false,escaped:false}`（`root` 已消失，`in_group`/`escaped` 仍存活） | `restored_exact_bytes=true`、`restored_git_diff_empty=true` |
| `mutation2_approval_gate_bypassed` | `crates/plugins/eb-plugin-ext-loader/src/host_invoke.rs` `rejection_for_report` 恒返回 `None`（绕过审批/指纹门） | gate probe rc=1；7 项失败：`pending_not_approved`、`revoked`、`invalid_fingerprint_changed`、`unavailable_integrity_unavailable`、`approved_fingerprint_changed`、`approved_fingerprint_unavailable`、`approval_status_query_fresh_on_each_call`（均显示 `result.ok=true`，审批查询/执行计数不符合预期） | `restored_exact_bytes=true`、`restored_git_diff_empty=true` |

探针健壮性修正说明：mutation2 首次运行时 gate 探针在遇到意外成功响应时于辅助函数 `expect("response must carry error")` panic（rc=101、未落结构化结果）；将 `error_of` 改为返回静态 `Value::Null` 哨兵并保留全部原有断言后，正常 gate 探针仍 18/18 通过，变异可产出结构化 7 项失败。mutation1 首次实现因 `Inner::drop` 兜底仍杀掉进程导致探针未变红，已改为真正禁用清理路径并复测变红；两者均完成原字节恢复。

## 9. 回归测试（#110/#111/#112 相关）

命令：`cargo test -p eb-plugin-ext-loader -p eb-plugin-acp-agent -p eb-handoff`（本机 macOS，基线代码未被永久修改）。

| crate | 测试结果 |
|---|---|
| `eb-plugin-ext-loader` | lib 162 passed / 0 failed；集成 `manifest_keys` 1 passed / 0 failed（含 approval/revocation/TOCTOU/host.invoke/mutation registry 语义） |
| `eb-plugin-acp-agent` | 49 passed / 0 failed |
| `eb-handoff` | 21 passed / 0 failed |

说明：本机是 macOS；按 AGENTS.md 第 8 条，文件系统平台语义以 Linux CI 为裁判。本次提交不改产品代码/不碰 `eb-kernel` wire schema；建议合并前在 Linux CI 复跑同一回归（本 spike 未把本地 macOS 结果冒充 Linux CI 结果）。

## 10. 阻塞标注、Owner 授权替代验证与 Mars 原生 mainline 回填

- 阻塞历史：任务期间 Mars 离线，三重启形态无法在原生 mainline 完成；按 Coordinator 方案 (a) 保留阻塞标注（原因：Mars 离线；解锁路径：Mars 上电后 native mainline 复跑），未静默降级为两形态。
- Owner 授权替代：容器版三重启形态探针证据已完成并获 Owner 认可为替代验证——fence 12/12（`results/mars/fence/`）。同批归档的 egress 7/7（`results/mars/egress/`，坏端口/未列域/默认拒绝）为 Mars 主机网络命名空间（`unshare -rn`）实测证据，与 fence 容器版证据分别归档。按 §6.5 与部署清单的重启等效范围表，容器重启仅覆盖**进程级语义+卷持久化**；**宿主内核级重启语义仍属 Mars-only**，不由容器证据替代。
- **blocked 标注（已升级）**：**「容器证据已完成（Owner 授权替代），原生 mainline 回填待 Mars 上电」**。本报告与部署清单按此口径记录，不再将容器版证据表述为原生 mainline 证据，也不自行宣布标注移除。
- 两套证据并存与后续回填：现有容器版归档保留不覆盖；Mars 上电并恢复回归后，native mainline 复跑不取消，按 `deployment-checklist.md` §3 固定编排执行三重启形态并单独归档，报告注明两套证据各自的覆盖范围（容器版=进程级语义+卷持久化；native mainline=补宿主内核级重启语义）。
- 环境准入事实：fence 容器版采集环境为 Linux 6.8.0-149-generic、ext4 `/dev/nvme0n1p2`、Docker 29.10.2、镜像 `evoremote-rust:bookworm`（id `sha256:ebce98b29fb064810805330c1ba7f7c1595169682f6244962e80602eefbbf2a7`）；egress 探针在 Mars 主机 `unshare -rn` netns 实测（kernel 6.8.0-149-generic、Python 3.10.12、iptables 1.8.7，详见 §7）；Mars 上电后 native mainline 三重启形态复跑时需再次复核原生 mainline 环境准入；生产前仍需按 docs/14 M2 gate 固定签名/SBOM 镜像与真实 DNS/出口策略。

## 11. 复现与清理

本地探针（从仓库根目录）：

```sh
python3 experiments/e4-spike/fake-package/build_fake_package.py --out experiments/e4-spike/fake-package/package
cd experiments/e4-spike/probes/gate_trait_seam && cargo run --quiet -- --package ../../fake-package/package --out ../../results/gate_trait_seam.json
cd experiments/e4-spike/probes/freeze_probe && cargo run --quiet -- --out ../../results/freeze_probe.json
cd /Users/c2j/orca/workspaces/EvoBuddy/e4-spike
python3 experiments/e4-spike/probes/layer1_freeze_probe.py --out experiments/e4-spike/results/layer1_freeze_probe.json
python3 experiments/e4-spike/probes/layer2_inflight_network.py --out experiments/e4-spike/results/layer2_inflight_network.json
python3 experiments/e4-spike/probes/run_mutations.py
```

容器版探针按部署清单固定路径执行；现有归档位于 `results/mars/fence/`（容器版三重启证据，Owner 授权替代，覆盖边界见 §6.5/§10）与 `results/mars/egress/`（Mars 主机 netns 出口白名单证据）。Mars 上电后 native mainline 复跑按部署清单执行，归档单独保存不覆盖现有归档证据。临时目录清理：所有 Python/Rust 探针使用私有 0700 临时目录并在结束时删除；本机遗留 `/tmp/evoremote-e4-spike-local`、`/tmp/e4-m1-debug.json`、`/tmp/e4-freeze-rerun.err` 与探针 `target/` 已在提交前按固定路径删除，不进入版本库。Mars 清理使用固定路径（见部署清单）。

## 12. 证据索引

- `results/gate_trait_seam.json` — 六步 gate trait seam 18 checks。
- `results/freeze_probe.json` — 真实 AcpAgent 终端/进程树/文件冻结能力 7 checks。
- `results/layer1_freeze_probe.json` — 10 s 失联边界持续负载 6 checks。
- `results/layer2_inflight_network.json` — 网络在途未知效果 4 checks。
- `results/mutations/mutations_evidence.json` + `results/mutations/mutation*.json` — 两处变异及恢复证据。
- `results/mars/fence/` — 容器版三重启形态证据（Owner 授权替代；日志、DB 行、容器 inspect 快照与主结果；覆盖边界见 §6.5）。
- `results/mars/egress/` — Mars 主机 netns 出口白名单规则/计数器/拒绝记录/主结果（与 fence 容器版证据及 native mainline 回填证据分别归档）。
- `fake-package/` — 假包构建脚本与确定性产物。
- `deployment-checklist.md` — 固定编排、命令、路径、清理与阻塞标注说明。
