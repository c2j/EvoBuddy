# #55 内核化总纲清点（只清点，不实施）

生成：2026-12-21 · 方法：gh 实查 PR/issue/CI run + 本仓 docs · 基线：origin/main `925d85a`
证据规则：每项标注来源；无法核实处如实标注，未推断补齐。

## 一、原始范围 → 落地证据（已完成项）

### 第一阶段：运行基座（P0 契约落地）
| 原始范围 | 落地 PR | 合并时间 | 复审 verdict | 证据来源 |
|---|---|---|---|---|
| P0 全契约技术设计（docs/design/kernel-phase1.md §1–10） | PR#57 | 2026-12-17T07:05Z | 57-r1→r3 RequestChanges（3×P1+6×P2）→ 57-r4-fix Approve | PR#57 正文+评论 |
| dispatch intent 先于 worker（batch 持久化）+ eb-kernel-cli headless 入口 + 真实 ACP v1 工厂 | PR#60 | 2026-12-17T15:27Z | 60-r1 Approve | PR#60 正文+评论 |
| 单任务聊天接入统一内核 + AllowPlan 迁移不静默继承（ScopeUnconfirmed）+ 唯一所有者 exit(2) | PR#61 | 2026-12-18T02:39Z | 61-r1/r2 RequestChanges → 61-r3 Approve | PR#61 正文+评论 |
| P1 真实外部 LLM（Z.AI glm-5.3-flash）同构双 worker 五项隔离验收（46/46） | PR#65 | 2026-12-18T09:10Z | 65-r1 Approve | PR#65 正文+评论 |

### 第二阶段：协作闭环
| 原始范围 | 落地 PR | 合并时间 | 复审 verdict | 证据来源 |
|---|---|---|---|---|
| P2 内核侧：持久化信箱（四类确认分离/幂等去重）、提问回答绑定、队列额度公平性、跨入口审计 | PR#64 | 2026-12-18T07:48Z | 64-r1 RequestChanges → 64-r2 Approve | PR#64 正文+评论 |
| P2 宿主侧：CLI operator（mailbox/approve/wake/audit）+ EB_REVIEW_CLICK harness + 审批中介 | PR#66 | 2026-12-18T09:27Z | 66-r1/r2 Approve | PR#66 正文+评论 |
| 61-r3 遗留处置：审计对称性（被拒 respond_approval/resolve_review 落审计）、MCP 决策（§13.16）、dropped 渲染 | PR#68 | 2026-12-18T13:33Z | **PR 评论未实查到独立 verdict**（标题挂 61-r3；61-r3 本身 Approve）— 标注待补 | PR#68 正文；verdict 记录缺失 |
| MCP 入口：Streamable-HTTP POST 五工具 + 审计对称（Kernel::audit_entry） | PR#71 | 2026-12-18T16:05Z | 71-r1 RequestChanges → 71-r2 Approve | PR#71 正文+评论 |
| 投递竞态修复：后端同步完成时消息误报未交付（64-r2 衍生） | PR#79 | 2026-12-18T21:46Z | 79-r1 Approve | PR#79 正文+评论 |
| 状态转换表补全 / 队列公平性 / 取消粒度（#88/#90/#91 属 #45 迁移基线） | PR#103 | 2026-12-19T17:06Z | 103-r1 Approve | PR#103 正文+评论 |

### 第三阶段：可靠交付（部分）
| 原始范围 | 落地 PR | 合并时间 | 复审 verdict | 证据来源 |
|---|---|---|---|---|
| 受控 per-task worktree + worktree-first 队列准入（P0.4 升级） | PR#81 | 2026-12-19T01:45Z | 81-r1 RequestChanges → 81-r2 Approve | PR#81 正文+评论 |
| worker 子进程树清理（#44，Unix 进程组/Windows Job Object） | PR#107 | 2026-12-20T01:20Z | 复审 comments 未逐条实查（Coordinator 复跑 907/0 记录在正文）| PR#107 正文 |
| 后端 session 续接（#42，ACP session/list+load，真实 opencode/jcode 端到端） | PR#99 | 2026-12-19T15:33Z | 99-r1 RequestChanges → 99-r2 Approve | PR#99 正文+评论 |
| workspace/session 重建 transcript 补发（#89，混合路线） | PR#102 | 2026-12-19T16:13Z | 102-r1 Approve | PR#102 正文+评论 |

### 相关联动（#55 关联 Issue 与 Spec）
| 项 | PR/Issue | 状态 | 证据来源 |
|---|---|---|---|
| #45 调度/ACP tuning 清单 | PR#103/#106/#97/#98；issue #45 | CLOSED | gh issue view 45 |
| #77 宿主能力服务化（ScheduleService 试点 + host.invoke 帧） | PR#105（阶段一）、PR#110/#111（阶段二宿主侧） | issue CLOSED | PR 正文；EvoPlugin-Spec PR#9/#10 |
| #75 phase 2 宿主批准状态强制（Spec#2 阶段二） | PR#110（2026-12-20T10:21Z，110-r1 rc → 110-r2 Approve） | 落地 | PR#110 |
| host.invoke 六步授权闸门（协议 Spec PR#9 §6.7） | PR#111（2026-12-20T10:50Z，111-r1 Approve） | 只读面开放 | PR#111 |
| #78 secrets 代管（keyring，RPC 接缝预留） | PR#109（2026-12-20T03:03Z，109-r1 rc → 109-r2 Approve） | 落地 | PR#109 |
| mutation=true 登记保留与「未开放」呈现（线 2b） | PR#112（2026-12-20T15:27Z，112-r1 rc → 112-r2 Approve） | 预备，授权面未开 | PR#112 |
| EvoPlugin-Spec issue #2（阶段一+阶段二协议侧） | Spec PR#9（2026-12-20T05:24Z 合并，99-r1 rc→99-r3 Approve）、PR#10（登记表，2026-12-20T12:56Z） | issue CLOSED；mutation 授权面开放仍待 status 门控解除 | gh 实查 Spec 仓 |

## 二、未完成项

1. **第三阶段大部分未做**（issue #55 正文第三阶段交付项/验收项，均未勾选）：
   - Scheduled 接入统一服务（现仅为 PR#105 进程内试点契约；双重派发禁令、在途任务迁移、身份映射均未实现）
   - GTK 团队面板（无任何对应 PR，未实查到实施证据）
   - 崩溃窗口注入覆盖不全：PR#57 记录覆盖 W0/W1/W4/W5/W6，**W2/W3 未在正文证据中**（标注：以 docs/design/kernel-phase1.md §5 与测试代码复核为准）
   - 后端能力感知的恢复/重新派发策略：PR#61 边界声明 `resume_session=false`，内核级恢复策略未落地（PR#99/#102 是 ACP 续接，非内核重派策略）
2. **跨仓依赖未闭合**：EvoPlugin-Spec#2 阶段二 mutation=true RPC 授权面未开放——Spec PR#10 每条 status 门控（schedule.write 继承 #77 P3 缺口 fresh_id/上界；secrets mutation 范围需 owner 裁定）；宿主 PR#112 明确"授权面实际开放待 Spec#2 阶段二 RPC 落地"。
3. **审计对称性残余**（docs §13.15 记录未闭合项）：create_run/add_task/resume_control/revoke_approval 自身错误、require_run_owner NotFound、CLI approve 入口层短路不落审计。PR#81 补齐 #69 回归但残余仍存在。
4. **#54 产物归属/路径映射/授权预览接口**（第三阶段交付项）：eb-handoff crate（PR#62，62-r1 rc→r2 Approve）已建但**未接入**，且被 EvoRemote P0 portability experiment（未通过）门控。三仓交叉：#55 ↔ #54 ↔ EvoRemote。
5. **总体验证项**（issue 正文最后一节）：真实桌面交互验证、按后端列已证明/未支持能力清单、慢消费者/存储故障/消息重放全集——未实查到系统化证据（部分散见于各 PR 探针，未汇总）。
6. **流程缺口**：issue #55 正文 checklist 全部未勾选、无任何 issue 评论——"每阶段更新本文清单及验证证据"的承诺未执行。

## 三、建议收官标准

- 三阶段交付项逐条对照 issue #55 正文 checklist，逐项给出 PR/测试/CI run 证据并在 issue 评论中更新清单（本清点可作为起点）。
- 崩溃窗口 W0–W6 全覆盖测试 + 变异验证（补 W2/W3）。
- mutation 授权面：Spec PR#10 status 门控解除的前置条件逐条闭合（#77 P3 缺口、secrets 范围 owner 裁定）后，宿主开放面与协议登记表一致性测试。
- 审计对称性残余（§13.15 列表）闭合或经 owner 显式豁免。
- Scheduled 双重派发禁令 + 内核恢复策略 + 团队面板：任一留待后续波次需 owner 拍板并写入 issue。
- 「提交目标 → 分工 → worker → 通信/审批 → 结算 → 汇总」本地闭环一次端到端实跑留证。
