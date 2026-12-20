# 贡献点登记表与清单键登记核对清单（#76）

状态：实现已完成（待复审） · 日期：2026-12-19
关联：c2j/EvoBuddy#76 · 上游：EvoPlugin-Spec#2/#3、EvoBuddy#77 的地基
基线：`origin/main = e2b1014`（`git fetch origin` 后确认未推进）；分支 `c2j/w1-76-registry`
D0 更新：Spec#7 宿主波次（2026-12-19）补登记 `engines` 并同步 Spec main `052e196` schema 镜像；
未知键拒绝与 `engines` 读取实现在 `crates/plugins/eb-plugin-ext-loader/src/manifest.rs`。
#75 阶段二波次（2026-12-20）：补登记 Spec#2 的 root 键 `capabilities` / `execution`；宿主侧
批准状态强制、内容指纹复核与 Settings 批准入口在 `eb-plugin-ext-loader` 与 `crates/eb/src/ext_plugins_ui.rs` 落地。
实现位置：`crates/eb-api/src/registry.rs`（`eb-api/src/lib.rs` 导出 `pub mod registry`）

## 0. 依据与可读性披露

- 上游梳理文档《EvoBuddy 插件机制与挂载点梳理、对比及优化建议》v5 位于 EvoPlugin-Spec 主检出
  `/Users/c2j/Projects/Desktop_Projects/Discovery/EvoBuddy_Umbraller/EvoPlugin-Spec/proposals/2026-12-18-plugin-mount-points-review.md`。
  **可读**；本次仅以绝对路径只读访问该文件与同仓文件，未写入、未执行 git 操作。§5-B（Issue B）
  与 §1.4 G2/G3 是本次登记范围的直接来源。
- D0 裁决记录 `proposals/2026-12-19-d0-unknown-keys-versioning.md` **可读**；附录 F 确认
  #76 登记表是字段级 `Since` 归属的唯一权威。原 #76 任务未登记 `engines`；D0 落地波次
  （Spec#7 宿主波次）已按裁决在 `MANIFEST_KEYS` 补登记（见 §3），其 `Since` 为未发版树版本
  `0.7.42`，首个包含该实现的发行 tag 才是真实下界。
- `spec/plugin.schema.json` **可读**；本文 §3 记录了人工核对时的键集合快照。
- `registry.rs` 本身只做登记：**渲染保持显式**（宿主不读取本表驱动 widget），不承载拒绝逻辑；
  未知键拒绝由 `eb-plugin-ext-loader` 的 `manifest.rs` 消费本表并执行。

## 1. 为什么放在 `crates/eb-api/src/registry.rs`

- `eb-api` 是插件面唯一可依赖的契约 crate，内置插件与外部插件加载器（`eb-plugin-ext-loader`）
  都已依赖它；登记表与 `contrib.rs` 的 `Contribs` 同仓同 crate，封闭集对账可以做成 crate 内单元测试。
- 纯数据与纯 Rust 类型，不引入 GTK/宿主依赖，不新增任何 Cargo 依赖。
- 不放进宿主（`crates/eb`）：登记表是「协议/插件面事实」，宿主只是消费方；宿主若持有会破坏
  “插件面与宿主分离”的边界。
- 渲染保持显式：`registry.rs` 不被任何渲染路径调用；宿主 widget/渲染代码路径未改动。

## 2. 贡献点登记区（封闭集合）

`CONTRIBUTION_POINTS` 与 `crates/eb-api/src/contrib.rs` 的 `Contribs` 字段一一对应。

| 名称 | 允许机制 | 数据类型 | 审批面 | Since |
| :-- | :-- | :-- | :-- | :-- |
| `nav` | 内置、外部 | `Vec<NavRow>` | `external-manifest-and-plugin-toggle` | `0.4.0` |
| `workbenches` | 内置、外部 | `Vec<WorkbenchSpec>` | `external-manifest-and-plugin-toggle` | `0.7.40` |
| `notices` | 内置 | `Vec<(&'static str, &'static str)>` | `host-binary-review` | `0.4.0` |
| `menus` | 内置 | `Vec<(&'static str, Vec<&'static str>)>` | `host-binary-review` | `0.4.0` |
| `composer_copy` | 内置 | `Option<ComposerCopy>` | `host-binary-review` | `0.4.0` |
| `chips` | 内置 | `Vec<ChipSpec>` | `host-binary-review` | `0.4.0` |

审批面语义：

- `host-binary-review`：仅内置机制可贡献，随宿主二进制代码评审与发布，无运行时审批。
- `external-manifest-and-plugin-toggle`：外部插件经发现期清单校验 + 「设置 → 插件」页的逐插件
  启用/禁用开关（内置侧仍随宿主二进制评审）。#75 阶段二已在 Settings 落地宿主保存的批准状态
  与内容指纹，但强制点只覆盖经宿主的受控接口（`host.invoke` 及后续受控通道），**不是**对 `nav` /
  `workbenches` 逐贡献点的渲染审批闸门，也不是 OS 沙箱；本表如实记录现状，不把未覆盖的机制写成既有能力。

外部通道现状：`eb-plugin-ext-loader` 只贡献 `nav` 与 `workbenches`
（`crates/plugins/eb-plugin-ext-loader/src/lib.rs:402,405`）；`workbenches` 同时保留内置通道
（`WebAssetBundle::Embedded`，见 `contrib.rs` 的枚举文档）。

## 3. 清单键登记区（v1 四层现存键）

`MANIFEST_KEYS` 登记 root / `nav` / `workbench` / `backend` 四层现存键与 root 的 `engines`
键，纯数据，不含拒绝逻辑。`engines` 对象自身的封闭子键集 `{evobuddy}` 由加载器解析与对账
测试约束（见 §5）。

| 层 | 键 | Since |
| :-- | :-- | :-- |
| root | `schema_version`、`id`、`version`、`nav`、`workbench`、`backend` | `0.7.40` |
| root | `engines` | `0.7.42`（未发版树版本；首个含该实现的发行 tag 为真实下界） |
| root | `capabilities`、`execution` | `0.7.42`（未发版树版本；#75 阶段二波次登记） |
| `nav` | `glyph`、`label`、`badge` | `0.7.40` |
| `workbench` | `web_dir`、`entry_html`、`layout_mode`、`allow_chat_drawer` | `0.7.40` |
| `backend` | `command`、`args`、`activation` | `0.7.40` |

schema 镜像核对（人工，读取时快照）：上游 EvoPlugin-Spec `main = 052e196` 的
`spec/plugin.schema.json` 的 root `properties` 为 `schema_version`/`id`/`version`/`nav`/
`workbench`/`backend`/`engines`/`capabilities`/`execution`，root 与 `nav`/`workbench`/`backend`/
`engines` 均 `additionalProperties: false`；`nav.properties` 为 `glyph`/`label`/`badge`，
`workbench.properties` 为 `web_dir`/`entry_html`/`layout_mode`/`allow_chat_drawer`，
`backend.properties` 为 `command`/`args`/`activation`，`engines.properties` 仅 `evobuddy`。
宿主当前认识上表列出的键（含 `engines.evobuddy` 与 #75 阶段二登记的 `capabilities`/`execution`）：
`capabilities` 按 Spec#2 词法校验（≤64 项、去重、排序，未知但合法名字保留并展示“宿主未识别”），
`execution` 只接受 `declarative`/`backend` 并与清单形状一致；两者均为根键且已进入 `MANIFEST_KEYS`
与批准指纹。跨仓 schema 文件在 CI 中不保证存在，因此可执行对账以 `manifest.rs` 为准；
schema 镜像与三方一致断言（schema 允许键集 == 登记表键集 == 宿主已知键集）按 D0 附录 F 归
Spec#7 conformance 波次。

### 3.1 `engines.evobuddy` 支持的语法子集（#86）

实现位置：`crates/plugins/eb-plugin-ext-loader/src/manifest.rs`（`Requirement::parse` /
`parse_version` / `EngineTier::classify`）。本节只文档化现有手写解析器的实际行为；宿主**不**
因此扩大或收紧解析范围。

**字段与降级行为**

- `engines` 必须是对象、`engines.evobuddy` 必须是字符串；缺失、类型不符或字符串不能按下列语法
  解析时，该声明视为**无效声明（档 2 `EngineTier::Pointer`）**：未知键拒绝消息只给出通用指针
  （`EvoBuddy#76` 登记表 / `spec §1` 字段表），不推断宿主版本下界。`engines` 本身不是清单通过
  与否的独立校验项；当前只参与未知键拒绝消息的三档分类。
- 三档分类（宿主版本 `host = CARGO_PKG_VERSION`，当前 `0.7.42`）：
  1. **档 1 `PreciseLower`**：声明有效、存在下界 `L` 且 `host < L` → 报 `requires EvoBuddy ≥ L`。
     `Requirement::lower_bound()` 在所有 `||` 分支下界中取**最小值**；分支内多个比较符取**最大**下界；`>=`/`=`/`^`/`~` 的
     下界是版本本身，`>` 的下界是 `patch + 1`，`<=`/`<` 无下界。注意档 1 只比较下界与宿主，
     不要求宿主满足整个（合取/析取）区间。
  2. **档 2 `Pointer`**：声明缺失/无效，或声明有效但没有下界且不匹配宿主（如 `<=0.6.0`）→ 通用
     指针，不给出具体版本。
  3. **档 3 `AlreadySatisfied`**：声明有效且（存在下界且 `host ≥ L`，或没有下界但匹配宿主）→
     作者侧错误文案（已满足；应移除未登记键或完成登记）。

**版本语法（`parse_version`）**

- 可选的单个前导 `v`（`v1.2.3` 接受，`vv1.2.3` 拒绝）。
- 自首个 `+` 起的 build metadata 整段忽略且不校验字符（`1.2.3+meta` 接受）。
- 核心必须是恰好三段 `MAJOR.MINOR.PATCH`：非空 ASCII 十进制数字、每段 `u64`，除单独的 `0`
  外不得有前导零；两段（`1.2`）、四段（`1.2.3.4`）、通配组件（`1.2.x`）均拒绝。
- 可选的 `-PRERELEASE`：按 `.` 分段的每段必须非空且仅含 `[0-9A-Za-z-]`（数值段不校验前导零）；
  但 pre-release **只做语法校验，排序/比较中完全忽略**：`1.2.3-alpha` 与 `1.2.3` 等价。
  build metadata 同样不参与排序。

**区间语法（`Requirement::parse`）**

- 顶层按 `||` 分隔为析取分支（OR 优先级低于分支内合取）；整体与各分支先去首尾空白。
- 每个分支为 `*`，或由一个或多个 comparator 以空白/逗号（可连续、可混用）分隔组成的合取（AND）；
  分隔符产生的空 token（含首尾/连续分隔符）会被忽略，分支只含分隔符则无效。
- comparator 为 `OP? VERSION`：
  - `OP` 是 `>=`、`>`、`<=`、`<`、`=`、`^`、`~` 之一；省略 `OP` 等价于 `=`。
  - `OP` 可与 `VERSION` 紧贴（`>=1.2.3`）或由空白分开（`>= 1.2.3`）；`>` 与 `=` 分开写
    （`> = 1.2.3`）不是同一运算符。
  - 不接受区间连字符、`!=`、`x`/`X` 通配、部分版本（`>=0.7`）或括号。
- `*` 只能作为整个分支（去空白后恰为 `*`），等价于 `>=0.0.0`；可与其它分支用 `||` 并列，
  不能与同分支的其它 comparator 混写。
- 空字符串、纯空白、空分支（如 `>=0.7.0 ||`）或任一 comparator 版本解析失败 → 整条声明无效
  （档 2）。

**比较规则（compare）**

- 版本按 `(major, minor, patch)` 字典序比较；pre-release 与 build metadata 不参与。
- `=`：核心三元组相等；`>=`/`>`/`<=`/`<`：按上述顺序直接比较。
- `^V`：`host >= V` 且 `host < upper`：
  - `major > 0`：`upper = (major+1).0.0`
  - `major == 0 && minor > 0`：`upper = 0.(minor+1).0`
  - `major == 0 && minor == 0`：`upper = 0.0.(patch+1)`
- `~V`：`host >= V` 且 `host < major.(minor+1).0`。
- 分支内全部 comparator 匹配才算分支匹配；任一分支匹配则整条区间匹配。

## 4. `Since` 基线推导方法与结论

`Since` 语义（D0 §4.2）：**宿主版本下界**（宿主版本 ≥ `Since` 才认识该条目），格式为不带 `v`
前缀的 `MAJOR.MINOR.PATCH`。仓库无 `CHANGELOG*`；以 `Cargo.toml` 的 `[workspace.package].version`
与 git tag 推导，命令与证据如下：

| 条目组 | 引入提交 | 提交日期 | 提交时 Cargo 版本 | 首个包含该提交的 tag | 结论 |
| :-- | :-- | :-- | :-- | :-- | :-- |
| `nav` / `notices` / `menus` / `composer_copy` / `chips` | `7d5f760`（M1 插件骨架） | 2026-10-18 | `0.4.0` | `v0.4.0`（2026-10-18） | `0.4.0` |
| `workbenches` | `46e77ae`（M1.1 workbench 契约） | 2026-12-11 | `0.7.39` | `v0.7.40`（2026-12-14） | `0.7.40` |
| 清单四层 16 键 | `633fc15`（M1.2 外部插件加载器） | 2026-12-11 | `0.7.39` | `v0.7.40`（2026-12-14） | `0.7.40` |
| `engines` | 本 D0 宿主波次（Spec#7） | 2026-12-19 | `0.7.42` | 尚无（未发版） | `0.7.42` 暂记未发版树版本；首个包含该实现的 tag 为真实下界 |
| `capabilities` / `execution` | #75 阶段二宿主波次 | 2026-12-20 | `0.7.42` | 尚无（未发版） | `0.7.42` 暂记未发版树版本；首个包含该实现的 tag 为真实下界 |

验证手段：

- `git tag --contains <commit> | sort -V | head`：`7d5f760` 首个 tag 为 `v0.4.0`；`46e77ae` 与
  `633fc15` 首个 tag 均为 `v0.7.40`（`git merge-base --is-ancestor` 确认不在 `v0.4.0`，
  在 `v0.7.40`）。提交时 `Cargo.toml` 仍为 `0.7.39` 是未发版树版本，真正可下载且认识这些键的
  首个宿主版本是 `v0.7.40`，故下界记 `0.7.40`。
- `git diff 633fc15..HEAD -- crates/plugins/eb-plugin-ext-loader/src/manifest.rs` 中无新增或
  改名的 `.get("…")` / `nav_str("…")` 键；`git diff 7d5f760..HEAD -- crates/eb-api/src/contrib.rs`
  只新增 `workbenches` 字段，其余 5 点自 M1 起存在。

结论：除 `engines` 外均推出精确发行基线；`engines` 尚未发版，按 D0 Appendix F 记当前
`Cargo.toml` 树版本 `0.7.42`，并在发版时以首个包含该实现的 tag 回填为真实下界——不猜测更旧版本，
也没有编造发行号。

## 5. 可执行对账断言

1. `crates/eb-api/src/registry.rs` 单元测试：
   - `contribution_points_match_contribs_closed_set`：对 `Contribs` 做**无 `..` 的穷举解构**（新增
     字段会先编译失败），再把字段名集合与 `CONTRIBUTION_POINTS` 名称集合排序比对，断言一一对应。
   - `contribution_points_are_complete_and_unique`：名称唯一、至少一种机制且不重复、数据类型/
     审批面非空、`Since` 为非空三段数字版本号。
   - `manifest_keys_cover_all_four_layers_and_are_complete`：四层均非空、键名层内唯一、`Since` 合法。
2. `crates/plugins/eb-plugin-ext-loader/tests/manifest_keys.rs`：
   - `manifest_keys_match_registry`：读取 `src/manifest.rs` 的解析源码（剔除 `#[cfg(test)]` 之后），
     抽取 `value.get("…")` / `wb.get("…")` / `be.get("…")` / `engines.get("…")` 与
     `nav_str("…")` 字面量键，按层与 `MANIFEST_KEYS` 做集合相等断言，并断言 `engines`
     子键集合恰为 `{evobuddy}`；未分类 receiver 直接判失败。
3. 变异验证（临时删条目 → 跑测试 → 恢复）实际输出：
   - 删除贡献点 `chips` 条目后：
     ```
     test registry::tests::contribution_points_match_contribs_closed_set ... FAILED
     assertion `left == right` failed
       left: ["composer_copy", "menus", "nav", "notices", "workbenches"]
      right: ["chips", "composer_copy", "menus", "nav", "notices", "workbenches"]
     ```
   - 删除清单键 `backend.activation` 条目后：
     ```
     test manifest_keys_match_registry ... FAILED
     assertion `left == right` failed: backend keys drifted
       left: {"activation", "args", "command"}
      right: {"args", "command"}
     ```

## 6. 核对清单：新增一个贡献点时的完整步骤

1. **定策略**：确定五元组 `{名称, 允许机制(内置/外部), 数据类型, 审批面, Since}`。`Since` 写
   首个包含该实现的宿主发行版本（需在发行时由 tag 确认；发布前不得猜测更旧版本或编造版本号）。
   允许机制写外部前，先确认协议侧（EvoPlugin-Spec 与 `docs/plugin-protocol.md`）确有该外部通道；
   审批面如实描述现有闸门，不得把未落地的 Issue C 批准机制写成既有能力。
2. **登记策略元数据**：在 `crates/eb-api/src/registry.rs` 的 `CONTRIBUTION_POINTS` 加一条，
   五元组全字段非空；确保数据类型与即将加入的 `Contribs` 字段类型逐字一致。
3. **声明数据面**：在 `crates/eb-api/src/contrib.rs` 给 `Contribs` 加字段并加声明函数（纯数据，
   不做渲染）。
4. **更新封闭集对账测试**：在 `registry.rs` 的 `contribution_points_match_contribs_closed_set`
   的穷举解构与 `fields` 列表中加入新字段名（破坏编译即提醒漏登记）。
5. **若对外部机制开放**：在 `MANIFEST_KEYS` 登记新增清单键（带 `Since`），并同步更新加载器
   `manifest.rs` 解析（封闭键集会自动接受新登记键；若为带子键的对象如 `engines`，还需同步
   子键解析与对账测试）、宿主验证/渲染路径、`docs/plugin-protocol.md` 与 EvoPlugin-Spec 的
   `spec/plugin-protocol.md` + `spec/plugin.schema.json`（跨仓变更按各自流程）。未知键拒绝与
   `engines` 下界语义已由 Spec#7 D0 宿主波次在加载器落地；`capabilities`/`execution` 等待各自
   宿主波次，当前保持为未登记（会被拒绝）。
6. **渲染仍保持显式**：在宿主中手工接入 widget/渲染与必要的 `validate()` 断言；不得让
   `registry.rs` 驱动渲染或做输入拒绝。
7. **人工核对三处一致**：登记表条目 ↔ 协议文档字段/区块表 ↔ schema 属性（名称、必填、类型/
   默认值/枚举）；任何分歧先改登记表作为唯一权威，再同步镜像文档。
8. **跑测试与变异验证**：`cargo test -p eb-api -p eb-plugin-ext-loader` 与
   `cargo test --workspace` 全绿；临时删掉新登记条目确认对账测试变红后恢复。
9. **披露与提交**：新增公开 API/枚举变体/刻意收紧行为按 AGENTS.md §6 在 PR 列出；提交前
   `git status` 确认仅含预期文件、无本地工具配置或凭据。

## 7. 明确未做（边界）

- `registry.rs` 仍为纯登记表：不新增自动文档生成、不新增依赖、渲染保持显式；未知键拒绝与
  `engines` 解析在 `eb-plugin-ext-loader/src/manifest.rs`，不在登记表内做输入拒绝；
- 不做类型演进（`&'static str` → owned 属 Spec#3/#4）；
- `capabilities`/`execution` 已由 #75 阶段二解析、登记并进入批准指纹；阶段二的强制范围只限
  受控接口，不把 `capabilities`/`execution` 描述为 OS 权限或沙箱限制；
  不做 schema 三方一致断言（按 D0 附录 F 归 Spec#7 conformance 波次）；
- 不登记身份挂载点（`identity.json` 尚未实施，随其实现波次补登记）；
- 原 #76 登记表任务未触碰 `crates/eb/src/schedule.rs`、`crates/eb/src/host.rs`、任何
  EvoPlugin-Spec 文件；D0 宿主波次按任务边界只改动 `eb-plugin-ext-loader/src/manifest.rs`、
  `src/lib.rs`、`crates/eb/src/ext_plugins_ui.rs`、`tests/manifest_keys.rs`、登记表与本文。
