# 麒麟真机：两条意图的点验清单

对应 head `__HEAD__`（PR #48，含 `EB_PLUGIN_FLOW` 第九步）。**这一版起内嵌 helper 默认关掉加速合成**，正文空白/`preview web process crashed` 那条真机故障应当不再出现（容器是软件渲染，证明不了这条，见 `README.md`）。两条意图：
**① 干净无插件的 EvoBuddy 能启动；② 加载模拟 EvoQA 的插件（Hello台）能起页面、能看到后端推来的消息、能卸载。**

## 需要哪些文件

整包一个文件就够（上一层目录里）：

```
evobuddy-kylin-kit-__HEAD__.tar.gz        # 约 64 MB，--exclude app -h 打的
evobuddy-kylin-kit-__HEAD__.tar.gz.sha256
```

解开后（**整包不含 `app/`**，那 81 MB 只是给容器里直接跑留的），真正被用到的东西：

| 路径 | 作用 |
| :-- | :-- |
| `evobuddy-0.7.39-linux-aarch64.tar.gz` | 发布件，解出 `evobuddy-0.7.39/`（`bin/evobuddy`、`run`、`install.sh`、desktop 条目）——**先解它** |
| `evobuddy-0.7.39-linux-aarch64.AppImage` | 另一条腿；麒麟没 FUSE 就加 `--appimage-extract-and-run` |
| `plugins/hello-workbench/` | 模拟 EvoQA 的参考插件：`plugin.json` + `web-dist/` + **aarch64 后端** |
| `scripts/kylin-two-intents.sh` | 本文两条意图的自动腿（推荐先跑它） |
| `scripts/kylin-run.sh` / `kylin228-run.sh` | 容器用的 Xvfb 腿 / 无显示腿，真机上一般不需要 |
| `evidence/` + `evidence/PROVENANCE.md` | 本机容器里已经跑过的输出与 X11 截图，用来对照；后者写明每份证据出自哪次构建 |

脚本自己找树：先看 `app/bin/evobuddy`，再看 `evobuddy-0.7.39/bin/evobuddy`；两种布局都能跑，也可以把路径当第一个参数传。
**只要最小集**：`evobuddy-0.7.39-linux-aarch64.tar.gz` + `plugins/` + `scripts/` 三项（约 34 MB）。
后端必须是 `plugins/hello-workbench/bin/evobuddy-ext-workbench-example`，`file` 出来应是
`ELF 64-bit LSB shared object, ARM aarch64`——示例仓库里那个 `bin/` 是 macOS 的 Mach-O，拷过去必然 `cannot execute`。

## 传过去

```sh
scp evobuddy-kylin-kit-__HEAD__.tar.gz evobuddy-kylin-kit-__HEAD__.tar.gz.sha256 user@kylin:~/
sha256sum -c evobuddy-kylin-kit-__HEAD__.tar.gz.sha256     # 必须 OK
tar xzf evobuddy-kylin-kit-__HEAD__.tar.gz
cd evobuddy-kylin-kit-__HEAD__
tar xzf evobuddy-0.7.39-linux-aarch64.tar.gz              # 解出 evobuddy-0.7.39/
sha256sum -c *.sha256                                     # 再校里面的两个成品
```

## 一条命令跑完两条意图

**在你自己的桌面会话里跑**（不要 Xvfb——真机的 UKUI/fcitx/显卡字体才是要看的东西）：

```sh
bash scripts/kylin-two-intents.sh
```

它做四件事，输出都落在 `out-<时间>/`：

1. 打印环境：`glibc`、`uname -m`、`DISPLAY`、`XDG_SESSION_TYPE`、系统 `webkit2gtk` 版本、字体数。
   `XDG_SESSION_TYPE=wayland` 时工作台面板会给提示文字而不是页面（预期），要页面请用 X 会话或 XWayland。
2. **意图 1（干净）**：`HOME` 指到空目录、不设 `EVOBUDDY_PLUGIN_DIRS`，跑
   `EB_SELFTEST=1 EB_ASSERT=1` + 九步流程。要看到：`selftest: assertions passed`、
   末步 `plugin_absent=true`、**没有** `~/.evobuddy/plugin-state.json`、残留子进程 0。
3. **意图 2（带插件）**：把 `plugins/hello-workbench` 拷进新 `HOME/.evobuddy/plugins/`，再跑九步。
   要看到 `2-warm` 起 `Ready` 且 `ps` 里有 `…bin/evobuddy-ext-workbench-example --stdio`，
   `7-unload` 之后子进程消失，`8-rescan-back` 回到「扫描：新增 hello-workbench」，
   末步 `route=workbench:hello-workbench host_expected=true helper_children=1` +
   `plugin: assertions passed (9 steps)`、退出码 0。
   **一处自动腿在容器里没做到**：`3-switch-off` / `5-switch-on` 那两下点的是 `gtk::Switch`，
   在麒麟容器里状态纹丝不动（`switch=true` 不变、没有「已禁用」提示），同一条腿在 macOS 上会翻。
   `7-unload`（普通按钮）在两边都生效。所以「拨开关」这条**必须真机手点**，见下面第 6 项。
4. 只在**意图 2** 的第 8→9 步之间连拍 12 张 **X11 根窗口**截图（`frames/plugin-workbench-*.png`）；
   干净腿没有页面可拍，不拍。取有内容的那几张（本机容器里是 02–05，之后宿主已退出会全黑）。
   这一步是刻意的：宿主自己的 PNG 是 GTK 侧快照，**拍不到外来 XEmbed 子窗口**，
   那块区域发白不代表没渲染。两个采集工具都没有时（没装 ImageMagick 也没装 x11-utils）`frames/` 会是空的，
   那就用系统自带截图工具补一张，或 `dnf install ImageMagick` 后只跑意图 2。


## 必须人手点的（脚本替不了）

宿主无法向外来的 XEmbed 子窗口合成事件，所以页面里的按钮只能手点。按顺序：

1. 侧栏 `◆ Hello台` → 正文出现「外部独立插件参考工作台」+ 六个按钮（Tailwind 卡片、深色日志区）。
2. **触发后台推流任务** → 日志区依次出现 `[event] job.progress 25/50/75/100`。**这就是「看消息」**：
   后端 `event.emit` → 宿主 SSE → 页面，三段全通才会跳数。
3. **预填到对话助手** → 回主对话，输入框里应带着插件塞进去的草稿。
4. **上传 4 MiB 参数** / **回传 12 MiB 结果** → 日志给出字节数与「是否经引用送达」
   （>1 MiB 走 file-ref 临时文件，不是内联）。
5. **后端发起跳转** → 宿主跳转；**发一个未知动作** → 日志出现 `plugin.action_rejected`。
6. 侧栏「插件」页：关开关 → `Hello台` 行立刻消失且 `ps` 里没有后端；再开；点「卸载」→ 行消失、
   子进程 0；点「重新扫描」→「扫描：新增 hello-workbench」。

## 已知缺口（别记成插件的缺陷）

- 宿主退出后 `eb-preview-helper` 可能被 init 收养、一直活到 X 连接断开（本机 2026-12-13 复现）。
  它是**页面宿主**，不是插件后端；脚本把两者分开计数，`evobuddy-ext-workbench-example` 必须归 0。
- 纯 Wayland（非 XWayland）没有 XEmbed 宿主，走提示文字。
- 真机的 UKUI GTK 模块、fcitx 输入法、显卡字体渲染，容器替不了——这正是这两条意图要看的东西。

## 回传

在 kit 目录里（脚本末尾会把这条命令连同目录名打出来）：

```sh
tar czf ../kylin-out.tar.gz out-*      # 整个 out-<时间>/：frames/ + 各 *-flow.log + *selftest.log
```

外加：`uname -a`、`cat /etc/kylin-release`（或 `os-release`）、`echo $XDG_SESSION_TYPE $DISPLAY`、
有内容那张 `plugin-workbench-0*.png`，以及手点 1–6 的截图或一段手机拍的屏幕。

