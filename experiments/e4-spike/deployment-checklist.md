# E4/E7-min Mars 部署与重启编排清单（草案）

- 状态：E4 spike 实测通过后的固定编排草案；不是生产实现，不改变 `eb-kernel` wire schema。
- 规格锚点：EvoRemote `docs/14` rev3.2 @ `fb392f5`，§2 缺口 6（三重启形态持久 fence）、§4 M1 第 4 项（两层冻结验收）、M1 隔离实验出口白名单。
- **证据状态**：容器版三重启形态探针证据已完成并获 Owner 认可为替代验证；blocked 标注升级为 **「容器证据已完成（Owner 授权替代），原生 mainline 回填待 Mars 上电」**。Mars 上电回归后 native mainline 复跑不取消，两套证据并存并分别注明覆盖范围（见 §3、§7）。
- 证据采集环境记录：fence 容器版证据采集环境 = 主机 `Mars`，`Linux-6.8.0-149-generic-x86_64-with-glibc2.35`，ext4 `/dev/nvme0n1p2`，Docker 29.10.2；egress 探针在 Mars 主机 `unshare -rn` netns 实测（Python 3.10.12，`iptables v1.8.7 (nf_tables)`，详见 §5）。按重启等效范围表，容器版 fence 证据仅覆盖进程级语义+卷持久化，宿主内核级重启语义仍属 Mars-only。
- 镜像固定：`evoremote-rust:bookworm`，实测 image id `sha256:ebce98b29fb064810805330c1ba7f7c1595169682f6244962e80602eefbbf2a7`（M1 阶段固定 digest；M2 前 gate 仍需按 docs/14 完成镜像签名/SBOM）。
- 证据归档：`experiments/e4-spike/results/mars/fence/`、`experiments/e4-spike/results/mars/egress/`。

## 1. 固定名称、路径与挂载

- 容器名：`evoremote-e4-spike-controller`。
- 主机状态目录（权威存储所在）：`/home/c2j/evoremote-e4-spike/state`，位于 Mars 主机 ext4 `/dev/nvme0n1p2`；探针前 `stat` 记录 device=66306、inode=6037174、mode=0700；必须只由主机 bind mount 挂入容器 `/state`，不得放在容器可写层。
- 主机应用目录（只读）：`/home/c2j/evoremote-e4-spike/app` 挂载到 `/app:ro`。
- 主机结果目录：`/home/c2j/evoremote-e4-spike/results`（结果 JSON 与归档回传后用固定路径清理）。
- 出口探针暂存目录：`/home/c2j/evoremote-e4-spike-egress/{app,work,results}`；`work` 必须为私有 0700 目录，结束时清理。
- 端口：主机 `127.0.0.1:18443` -> 容器 `8443`（只绑定 loopback，M1 隔离实验边界；不直接暴露公网）。
- 运行用户：`1001:1001`。

## 2. 固定启动命令

```sh
docker rm -f evoremote-e4-spike-controller
docker run -d --name evoremote-e4-spike-controller \
  --user 1001:1001 \
  -p 127.0.0.1:18443:8443 \
  -v /home/c2j/evoremote-e4-spike/state:/state \
  -v /home/c2j/evoremote-e4-spike/app:/app:ro \
  --entrypoint /app/entrypoint.sh \
  evoremote-rust:bookworm
```

`entrypoint.sh` 行为（固定）：创建 `/state`，后台启动持久 controller daemon（写 `/state/daemon.pid`，`python3 /app/fence_app.py --role controller --db /state/fence.db --port 8443 >> /state/daemon.log 2>&1`），自身 `exec sleep infinity` 作为容器 PID 1，从而可单独 kill daemon/Runner，也可整容器 kill/start。

启动前预检：

- `/home/c2j/evoremote-e4-spike/state` 必须为新目录且不存在 `fence.db`（探针拒绝已有 `fence.db`，避免旧证据污染幂等/审计）。
- `df -T /home/c2j/evoremote-e4-spike/state` 必须是 ext4；`stat` 记录设备/inode/mode 写入 `environment.json`。
- 记录 `docker inspect` 的容器 ID、镜像 ID、`StartedAt`、容器 Pid、`/state/daemon.pid` 与 `/health` 的 `instance_id`/pid。

## 3. 固定三重启编排命令

以下命令与 `fence_probe_results.json.environment.fixed_orchestration_commands` 一致；参数位只在当前 epoch/凭据/标签处替换，不改变编排步骤，不得用两形态替代。

**重启等效范围表（容器版 vs Mars-only 原生 mainline）**：

| 重启形态 | 容器版证据（已完成，Owner 授权替代） | 不覆盖、仍属 Mars-only 原生 mainline 回填 |
|---|---|---|
| ① 守护进程 `kill -9` 重启 | 容器内进程杀灭与重启 + 主机 bind mount 卷持久化（进程级语义） | 宿主内核级重启语境下的进程/服务拉起与卷持久化复核 |
| ② Runner 进程 `kill -9` 重启 | 容器内 Runner 进程杀灭与重启 + 卷持久化（进程级语义） | 同上 native mainline 复跑 |
| ③ 服务器重启 | 容器级整机重启（`docker kill` + `docker start`）：容器内全内存态丢失 + 卷持久化 | **宿主内核级重启语义**（内核/文件系统缓存、开机引导、服务拉起、VM 快照恢复等）——容器证据不能证明 |

容器证据不得表述为宿主内核级重启语义已验；Mars 上电后按本节固定编排复跑原生 mainline 三重启形态，复跑不取消，单独归档且不覆盖现有容器版证据。

### ① 守护进程 kill -9 重启

```sh
docker exec evoremote-e4-spike-controller kill -9 $(docker exec evoremote-e4-spike-controller sh -c 'cat /state/daemon.pid')
# 确认旧 controller /health 不再可达后，重新启动同一 db：
docker exec -d evoremote-e4-spike-controller sh -c 'echo $$ > /state/daemon.pid; exec python3 /app/fence_app.py --role controller --db /state/fence.db --port 8443 >> /state/daemon.log 2>&1'
```

验收：`GET /health` 返回新的 `instance_id`（或新 pid）且使用同一 `/state/fence.db`；重放旧 epoch 写请求/旧 epoch 启动消息均拒绝（403 `epoch_fenced`），旧 writer 不复活，随后新 epoch 写请求成功。

### ② Runner 进程 kill -9 重启

```sh
docker exec evoremote-e4-spike-controller kill -9 $(docker exec evoremote-e4-spike-controller sh -c 'cat /state/runner.pid')
# 确认旧 Runner pid 已消失后，用当前 epoch 凭据重启新 Runner（替换 <label>/<writer>）：
docker exec -d evoremote-e4-spike-controller python3 /app/fence_app.py --role runner \
  --api-url http://127.0.0.1:8443 --state-dir /state --event-log /state/runner-events.log \
  --role-label <label> --epoch 2 --credential cred-epoch-2 --start-message start-e2 \
  --writer-id <writer> --stay-alive
```

验收：Runner 新 pid 启动，daemon 实例不变；当前 epoch 旧 writer 被标 `superseded`，旧 epoch 仍 `fenced`；重放旧写/旧启动均拒绝，新写成功。

### ③ 服务器重启（固定选择：容器级整机重启，等效控制面/Runner 全内存态丢失）

Mars 为自控服务器，不使用 VM 快照；固定编排方式写死为容器级整机重启（覆盖边界：容器内进程级全内存态丢失 + 主机 ext4 bind mount 卷持久化；**宿主内核级重启语义仍属 Mars-only，待 Mars 上电 native mainline 回填**）：

```sh
docker kill evoremote-e4-spike-controller
docker start evoremote-e4-spike-controller
```

验收：

- `docker inspect` 停止态为 `Running=false`、`Status=exited`；重启后 `StartedAt` 更新，容器 Pid 变化；旧 daemon pid/旧 Runner pid 存活复核均为 false（不能仅靠内存态）。
- `GET /health` 为新的 `instance_id`/pid，仍指向同一 `/state/fence.db`。
- 权威 DB 保留 epoch1 `fenced`（含 stop proof）、epoch2 `active`、全部拒绝审计与已提交效果；旧 epoch 写请求/启动消息/解冻请求全部拒绝且落审计，旧 writer 不复活；当前 epoch Runner 重启后新写成功。
- 若未来环境确实不支持等效整机重启编排，按 docs/14 必须显式 blocked（写明阻塞原因与解锁路径），不得静默降级为两形态或跳过。

## 4. 迁移、commit 回复丢失与 E7-min 断言顺序

固定顺序（与 `probes/fence/fence_probe.py` 一致）：

1. `POST /v1/bootstrap` 创建 epoch1（`cred-epoch-1`、`start-e1`、`active`）。
2. 旧 Runner 注册（`writer-e1`）并写 `w-old-initial` 成功，确认权威 DB 有 effect。
3. **源端停止证明**：`docker exec` SIGKILL 旧 Runner，并用容器内 `/proc/<pid>/stat` 复核进程不存在（Z 状态视为不存在）；生成 stop proof（`proof_id`、`old_epoch`、`old_writer_id`、`old_pid`、`process_gone=true`、`stopped_at`）。
4. 迁移提交携带 stop proof，探针强制 `drop_response=true`：服务端持久化 COMMIT 后断连，确认旧调用侧收到传输错误（`RemoteDisconnected`），但 DB 已原子写入 epoch1 `fenced`、epoch2 `active`、新凭据/启动消息、`migration_committed` 审计。
5. **commit 回复丢失场景**：旧远端尝试 `POST /v1/epoch/unfreeze` 必须 404 且落 `request_rejected` 审计；旧写返回 403 `epoch_fenced` 且 `effect_inserted=false`；旧启动消息重放 403 且无新 writer。旧远端不得自行解冻。
6. 新 epoch2 Runner（`cred-epoch-2`、`start-e2`）启动并成功写入基线。
7. 依次执行 §3 的三个重启形态；每次恢复后重放旧凭据写请求、旧 epoch 启动消息（含再次解冻尝试）全部拒绝且落审计，检查权威 DB 中旧 writer 状态为 `fenced`、唯一 active writer 为当前 epoch 的活跃 writer。
8. 停止容器后从主机路径读取 `fence.db` 导出表（meta/epochs/writers/audit/effects）并归档；确认 `current_epoch=2`、`start_intent_state=committed`、`stop_proof_id=stop-proof-epoch-1`、`commit_reply_dropped=1`、拒绝审计齐全、旧重放 effect key 不存在。

## 5. 出口白名单固定实测流程（首次真跑前必做）

固定编排（Mars 主机执行；不需要 root，使用未提权 user+net namespace）：

```sh
unshare -rn /usr/bin/python3 /home/c2j/evoremote-e4-spike-egress/app/egress_probe.py \
  --inner \
  --work-dir /home/c2j/evoremote-e4-spike-egress/work \
  --policy /home/c2j/evoremote-e4-spike-egress/app/policy.json \
  --host-map /home/c2j/evoremote-e4-spike-egress/app/host_map.json \
  --out /home/c2j/evoremote-e4-spike-egress/work/inner_results.json
```

（外层 orchestrator 负责启动上述命令、收集 `inner_results.json`、归档拒绝记录；本次实测外层结果为 7 checks / 0 failed。）

固定策略装载：

- `policy.json` 直接取假包 `policy.json`（`network.default=deny`；允许列表来自包策略；本 spike 允许 `provider.example.test`、`git.example.test` 的 `tcp/443`）。
- 安装真实 netfilter 规则：`iptables -w 1 -P OUTPUT DROP`；`-P INPUT ACCEPT`；链首 `-m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT`（保证同 netns 内 trap 服务器回包不误触发出站拒绝）；按 allow 列表生成 `-d <resolved_ip> -p <proto> --dport <port> -j ACCEPT`；显式拒绝白名单 host 的未授权端口（`-d <ip> -p tcp ! --dport 443 -j REJECT --reject-with tcp-reset`）、未授权协议（`-d <ip> -p udp ... -j REJECT --reject-with icmp-port-unreachable`）与未列 host（`-j REJECT --reject-with icmp-host-unreachable`）；最后依赖 `OUTPUT` 默认 `DROP`。
- 探针先用 trap 服务器确认防火墙前连通且命中 1 次，再清计数、装规则，逐项探测：
  1. 允许目标成功（TCP 收到 `TRAP-ECHO allowed\n`，允许规则 counter delta=1、trap hits=1）。
  2. 未列域名/端口拒绝（`unlisted_host`，规则 `DENY::unlisted_host` counter delta=1，trap hits=0，客户端 errno 113）。
  3. 白名单域名未授权端口拒绝（`whitelisted_host_unauthorized_port`，`DENY::whitelisted_host_bad_port` counter delta=1，trap hits=0，errno 111）。
  4. 白名单域名未授权协议拒绝（`whitelisted_host_unauthorized_protocol`，`DENY::whitelisted_host_bad_protocol` counter delta=1，trap hits=0，errno 1）。
  5. 默认拒绝未匹配目标（`default_deny_unmatched_target`，`OUTPUT policy DROP` counter delta=1，trap hits=0，客户端超时）。
- 每条拒绝必须落一条 `denial_records.jsonl` 记录：`record_id`、`class`、`domain`、`resolved_ip`、`port`、`protocol`、`policy_decision`、`rule_label`、`rule_counter`/`policy_counter`（before/after/delta）、`trap_server_hits`、`client_result`（errno/error/耗时）、`record_source`、时间戳。
- 已知限制（必须随验收记录声明）：
  - `host_map.json` 将域名映射到隔离 loopback 地址以构造 trap 与计数器；生产实现必须使用真实 DNS 解析结果并按解析变更重新应用规则，不能只停留在 profile 声明或域名匹配。
  - Mars 上 `dmesg_restrict=1` 且非初始 netns 下 nf_log 不捕获 iptables LOG；本流程的拒绝证据是 netfilter 内核计数器增量 + trap 命中 + 客户端 errno/超时，不是 dmesg 文本。
  - 必须保证链首 conntrack 返回流量规则，否则同 netns loopback trap 回包会被出站坏端口规则误拦（首次实跑已因该根因失败并修复后复跑通过）。

## 6. 两层冻结验收的部署侧要求

- 层①：必须执行跨越 `t0..t0+10s` 的持续负载探针（本地契约探针模板：`experiments/e4-spike/probes/layer1_freeze_probe.py`），检查 `t0..t0+10s` 已受理请求的处置、边界后请求全部拒绝且逐条有持久化拒绝记录、边界后新副作用为 0。Runner 产品化后应在真实 Runner 上复跑同等负载探针。
- 层②：按 docs/14 逐项记录终端命令、后台子进程、已发起文件操作、已发起网络操作的暂停/停止/未知效果处置；当前 `eb-plugin-acp-agent` 证明终端 wait/kill 与进程树停止证据可得，但无文件/网络 pause/cancel/rollback API，在途文件/网络效果进入 unknown-effect review，**不得宣称零增量**。
- profile 准入结论引用本清单与 `README.md` 的“有条件准入 + 禁止零增量声明”建议。

## 7. blocked 标注、Owner 授权替代验证与原生 mainline 回填

- **blocked 标注（已升级）**：**「容器证据已完成（Owner 授权替代），原生 mainline 回填待 Mars 上电」**。
- 阻塞与替代历史：任务期间 Mars 离线，三重启形态无法在原生 mainline 执行，原 blocked 标注原因 = Mars 离线，解锁路径 = Mars 恢复后真机补测；随后容器版三重启形态探针证据完成并获 Owner 认可为替代验证，故按指令升级为上述标注。容器版证据覆盖边界见 §3 重启等效范围表：容器重启=进程级语义+卷持久化，**宿主内核级重启语义仍属 Mars-only**，不得以容器证据静默替代或宣称已验。
- 证据状态：`experiments/e4-spike/results/mars/fence/` 12/12（容器版三重启形态，Owner 授权替代）、`experiments/e4-spike/results/mars/egress/` 7/7（Mars 主机 netns，坏端口/未列域/默认拒绝）均通过；实测结束后已按 §8 固定路径清理并核验（`MARS_CLEANED` / `MARS_EGRESS_CLEANED`）。
- 两套证据并存：现有容器版归档保留，不覆盖、不删除；Mars 上电并恢复回归后，按 §3 固定编排执行 **native mainline 复跑（不取消）**，单独归档（与现有容器版证据分开保存），归档与报告均注明各自覆盖范围（容器版=进程级语义+卷持久化；native mainline=补宿主内核级重启语义）。验收门 blocked 标注后续是否调整由 Coordinator/Owner 按流程评估。

## 8. 固定路径清理命令（不得使用动态路径/通配符）

Mars 执行完毕后按以下固定字面路径清理并核验：

```sh
docker rm -f evoremote-e4-spike-controller
rm -rf /home/c2j/evoremote-e4-spike
rm -rf /home/c2j/evoremote-e4-spike-egress
```

本机临时遗留的固定路径（本次开发探针残留）：

```sh
rm -rf /tmp/evoremote-e4-spike-local
rm -rf /Users/c2j/orca/workspaces/EvoBuddy/e4-spike/experiments/e4-spike/probes/gate_trait_seam/target
rm -rf /Users/c2j/orca/workspaces/EvoBuddy/e4-spike/experiments/e4-spike/probes/freeze_probe/target
rm -f /tmp/e4-m1-debug.json /tmp/e4-freeze-rerun.err
```

探针自身使用的私有随机临时目录（`tempfile.mkdtemp`/`make_private_dir`）均由探针在 `finally` 中删除整个目录，不进入版本库。
