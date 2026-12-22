# #54 Artifact 工作台清点（只清点，不实施）

生成：2026-12-21 · 方法：gh 实查 PR/issue/CI run + 本仓 docs · 基线：origin/main `925d85a`
证据规则：每项标注来源；无法核实处如实标注。

## 一、V1：预览与反馈闭环

### 已完成
| 原始范围 | 落地 PR | 合并时间 | 复审 verdict | 证据来源 |
|---|---|---|---|---|
| 步骤 1–3：文件身份/来源/发现/授权 + 纯文本阅读快照闭环 + Markdown/PNG/JPEG/原生回退 | PR#56 | 2026-12-17T07:05Z | 56-r1→r8 RequestChanges 多轮 → 56-r9-fix Approve | PR#56 正文+评论 |
| 步骤 4 自动化：Linux xvfb selftest 冒烟 job | PR#58 | 2026-12-17T12:11Z | **评论未实查到 verdict** — 标注 | PR#58 |
| 步骤 4 自动化：Windows smoke job + 三平台 turnkey 验收包 docs/step4-acceptance.md | PR#70 | 2026-12-18T21:33Z | **评论未实查到 verdict**；正文诚实声明 Windows 首跑未验证 | PR#70 正文 |
| 步骤 4 Linux 人工验收发现：收起/重开丢阅读页 | PR#72 | 2026-12-18T21:39Z | 72-r1 Approve | PR#72 正文+评论 |
| 步骤 4 人工验收发现：图标分组/保底宽度/flaky 稳定化 | PR#73 | 2026-12-18T16:15Z | 73-r1 Approve | PR#73 正文+评论 |
| 步骤 4 发现：最大化面板裁切（#100，owner 亲报） | PR#100 + PR#101 | 100: 2026-12-19T16:19Z；101: 2026-12-19T16:19Z | 101: 101-r1 RequestChanges → 101-r2 Approve；**PR#100 正文与评论均为空，verdict 未实查到** | gh 实查 |
| Windows smoke job 现状 | CI run（2026-12-20，PR#112 合并轮）：linux smoke / windows smoke / cargo test 全 success | — | CI run 实查 | gh run view |

### 未完成 / owner 保留
1. **步骤 4 三平台发布验收：owner 保留**。macOS 与 Windows 的人工验收（焦点/选区/复制/滚动/收起重开/原生回退、系统与 WebView2/WebKitGTK 版本记录）未实查到验收记录；Linux 人工验收有间接证据（PR#72/73 的发现均来自 Ubuntu 实测），但完整清单证据未归档。docs/step4-acceptance.md 已在 main（gh api 实查），但未见到已填写的验收结果文档。
2. V1 正文中「具体上限由技术设计确定」的快照预算——已定为 8 份/24 MiB（PR#56），属已完成，仅备注。

## 二、V2：结构化预览与变更审阅

| 原始范围 | 落地 PR | 合并时间 | 复审 verdict |
|---|---|---|---|
| CSV/JSON/PDF 预览、逐文件审阅、Diff 跳转条件、降级展示、已阅状态 | PR#59 | 2026-12-17T17:50Z | 59-r1/r2 RequestChanges → 59-r3 Approve |

未完成：无逐项未闭合记录（PR#59 正文含范围声明：重命名关联 record_rename 为未接线预留 API——**无可靠 rename 事件来源前不生效**，属显式边界而非缺口）。

## 三、V3：交付与专业视图

| 原始范围 | 落地 PR | 合并时间 | 复审 verdict |
|---|---|---|---|
| 交付入口/导出一致性/冲突与部分失败/DOCX+HTML/SVG 隔离预览 | PR#63 | 2026-12-18T07:48Z | 63-r1 Approve（17 项恶意 ZIP 探针等） |
| 63-r1 三条 P2：xml scan() 流式化/Refused 保留 dropped/实体保真 | PR#67 | 2026-12-18T13:33Z | 67-r1 Approve |

未完成：V3 验收场景（截断预览重确认、改写/抢占/越界等 7 项模拟）以 PR#63 +88 回归测试与变异验证为证据，但**真实桌面人工验收记录未实查到**。

## 四、跨仓与关联

- **#55 ↔ #54 接口**（#55 第三阶段"与 #54 对齐产物归属、路径映射和授权预览接口"）：未实现。eb-handoff crate（EvoBuddy PR#62，62-r1 rc→r2 Approve，2026-12-18T05:02Z）已建 manifest/校验器，但未接入 Artifact 工作台，且被 EvoRemote P0 portability experiment（未通过）门控——三仓交叉引用：EvoBuddy#54/#55 ↔ EvoRemote（docs/04-p0-portability-experiment.md，EvoRemote 仓）。
- #100（已关闭）→ PR#100/#101。
- 测试报告/长日志插件工作台验证（V3 格式扩展备注）：未实查到专项证据。

## 五、建议收官标准

- 步骤 4：owner 按用 docs/step4-acceptance.md 在 macOS/Windows（WebView2 版本记录）/Linux 实测并归档验收记录；任一平台未实测即整体标记未验收（issue 原文规则）。
- 每阶段在 issue #54 评论中登记 PR+verdict+验收证据链（现 issue 无任何评论，正文 checklist 未勾选）。
- 与 #55 的产物归属/路径映射接口：待 #55 P3 与 EvoRemote P0 实验后另立边界，owner 拍板。
- 重命名关联（record_rename）：需要可靠 rename 事件来源的决策由 owner 记录。
