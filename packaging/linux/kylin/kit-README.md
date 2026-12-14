# EvoBuddy 0.7.39 — Kylin aarch64 验证包

构建环境：Debian 10 容器（glibc 2.28，即本项目声明的下限），飞腾/鲲鹏 aarch64 原生构建。
宿主是这台 macOS，构建与自检全在容器里完成；下面每一项证据都注明它是在哪台"机器"上跑的。

**先读这一句**：这版包在 Linux 上带 XEmbed 网页宿主，而且**已经在麒麟桌面 V10 SP1 容器里看到页面真的画出来了**——
`EB_PLUGIN_FLOW` 第九步会自己点侧栏里插件那一行，日志给出
`route=workbench:hello-workbench … host_expected=true helper_children=1`，X11 根窗口截图
（`evidence/kylin-x11-frame-workbench.png`）里能看到 Tailwind 样式、六个按钮和那块黑色日志区。
真机上要补的是**页面里的桥接点击**：宿主没法往外来的 XEmbed 子窗口里合成事件，所以按钮得人手点。
注意 kit 自带的 `kylin/9-workbench.png` 是 GTK 侧快照，**拍不到外来子窗口的像素**，那块区域发白是采集方式的问题，不是没渲染。

**但 `abad84e`…`0c6332f` 这段 head 的白面板是真的坏了，不是采集问题**。Step 2.1 让面板可以在运行中挂载/卸载之后，
`mount_plugin()` 新建的那棵子树从没被显示过（窗口的 `show_all()` 早跑完了，后加的子树不继承可见性），
于是第 9 步日志照样 `route=workbench:hello-workbench … helper_children=1`、照样 `assertions passed (9 steps)`，
根窗口里整块正文全白：同一份参考插件，帧尺寸从 `2213b86` 的 59973 B 掉到 28644 B。
**那段窗口里的任何一个 head 上了真机都会看到空白正文**，`0c6332f` 那份 kit 就是（宿主 `14827973dd98…`）。
`22f8582` 修好了：挂载时对新面板 `show_all()`，并把两处本来该隐藏的状态放回去；自测同时多出一列 `pane_shown=`
（挂载腿第 3 步、流程腿第 9 步都断言它），别再拿"路由对了"当"画出来了"。
本 kit 的 head 是 `__HEAD__`——`22f8582` 及之后都在窗口外。拿到包先这样自证：
`sha256sum app/bin/evobuddy`，再跑挂载腿，日志里必须出现 `pane_shown=true`，缺这一列就说明宿主比 `22f8582` 旧。
定位过程与像素对照见 `evidence-s24/PROVENANCE.md`。

挂载腿从这一版起是**九步**：`3-workbench` 之后加 `4-drawer-on`、`5-drawer-off`（把面板右上角的
Chat 抽屉拉开再收回），每步多打印 `pane_w=` / `surface_w=` / `drawer_w=` / `drawer_shown=`。
要看的正是这四列：抽屉里装的是整个会话视图，GTK3 又只有下限没有上限，旧宿主会让它按自己的自然
宽度把插件挤成一条——1440 窗口实测 `drawer_w=1005 surface_w=154`，且 `EB_ASSERT` 退出 1；
这一版实测 `drawer_w=560 surface_w=599`（`plugin: assertions passed (9 steps)`）。
若你跑出的 `4-drawer-on` 是 `surface_w < drawer_w`，说明手上的宿主早于这一版。

**这一版内置了麒麟真机的合成开关**：helper 在 GTK 启动前非覆盖式设 `WEBKIT_DISABLE_COMPOSITING_MODE=1`。
第一轮真机反馈是"只有标题、正文空白"，stderr `[evobuddy] preview web process crashed`——那台机器的 WebKitGTK 2.38.6
一开硬件加速合成就杀自己的 Web 进程。现在不需要在命令前加任何环境变量；要恢复硬件合成（例如换了 GPU 栈）就在宿主环境里
显式设 `WEBKIT_DISABLE_COMPOSITING_MODE=0`，这个值会穿过白名单传到 helper。容器腿是 Xvfb/llvmpipe 软件渲染，
**证明不了这条修复**，只有真机能定论。

## 真机两条意图

`TWO-INTENTS.md` 是**干净启动 + 加载 Hello台**这两条意图在麒麟真机上的点验清单（要哪些文件、怎么传、一条命令跑完、哪些必须人手点）。
对应的自动腿在 `scripts/kylin-two-intents.sh`，本机容器预演的原始输出在 `evidence/two-intents-smoke/`。

## 拷到真机

```
../evobuddy-kylin-kit-__HEAD__.tar.gz        # 约 64 MB，--exclude app -h 打的
../evobuddy-kylin-kit-__HEAD__.tar.gz.sha256
```

```sh
# 在 macOS 上
scp ../evobuddy-kylin-kit-__HEAD__.tar.gz ../evobuddy-kylin-kit-__HEAD__.tar.gz.sha256 user@kylin:~/
# 在麒麟上
sha256sum -c evobuddy-kylin-kit-__HEAD__.tar.gz.sha256 && tar xzf evobuddy-kylin-kit-__HEAD__.tar.gz && cd evobuddy-kylin-kit-__HEAD__
sha256sum -c *.sha256          # 再校里面两个成品
bash scripts/kylin-two-intents.sh
```

`app/` 那 81 MB 没打进整包（内容与 `evobuddy-0.7.39-linux-aarch64.tar.gz` 完全一致，两边的
`bin/evobuddy` md5 相同），需要现成的树就先 `tar xzf evobuddy-0.7.39-linux-aarch64.tar.gz`。
`scripts/kylin-two-intents.sh` 两种布局都认：有 `app/` 用 `app/`，只有解包树就用 `evobuddy-0.7.39/`。

## 目录

```
TWO-INTENTS.md                             # 真机两条意图的点验清单（先读这个）
evobuddy-0.7.39-linux-aarch64.AppImage     # 单文件，--appimage-extract-and-run 直接跑
evobuddy-0.7.39-linux-aarch64.tar.gz       # 同一棵目录树，给 install.sh / 打包用
*.sha256                                   # 传输前后都校一下：sha256sum -c evobuddy-*.sha256
app/                                       # 已解开的树，run 是入口（只在容器里跑时省事，未打包）
plugins/hello-workbench/                   # 插件示例（含 aarch64 后端，GLIBC 下限 2.28）
scripts/kylin-two-intents.sh               # 两条意图的自动腿（真机推荐）
scripts/kylin228-run.sh                    # 无显示环境的复现腿（glibc 2.28 麒麟服务器版跑过）
scripts/kylin-run.sh                       # 有 Xvfb 的复现腿（glibc 2.31 麒麟桌面版跑过）
kylin/                                     # 桌面容器里 tree 版的九步截图 + 欢迎页
kylin-appimage/                            # 同一套流程走 AppImage 的截图
evidence/                                  # 原始输出 + 符号版本表 + X11 根窗口截图 + 两条意图的容器预演
evidence/PROVENANCE.md                     # 每份证据出自哪次构建/哪台机器/什么时候
```

`evidence/kylin-server-v10-sp3-glibc228.log` 是关键那份：它记录了未解析依赖 0、只从宿主取 6 个
glibc 家族库、启动能走到 GTK 的 "cannot open display"（说明符号版本全过了）、以及后端握手的
init/`blob.echo`/`job.start` + 4 条 `event.emit`。真机上跑 `bash scripts/kylin228-run.sh`
就能拿到同一份输出对照。

## 装插件示例

发布版**故意不读** `EVOBUDDY_PLUGIN_DIRS`（那是 debug 构建的开发通道，release 里开这个口子等于给提权留门）。
所以请把插件目录放到用户目录下：

```sh
mkdir -p ~/.evobuddy/plugins
cp -r plugins/hello-workbench ~/.evobuddy/plugins/
chmod +x ~/.evobuddy/plugins/hello-workbench/bin/evobuddy-ext-workbench-example
```

放好后启动 EvoBuddy，左侧应出现「◈ Hello台 EXT」条目，设置→插件页应列出 `hello-workbench v0.1.0`。

## 跑起来

```sh
./evobuddy-0.7.39-linux-aarch64.AppImage --appimage-extract-and-run
```

麒麟桌面一般没有 `fusermount3`，所以带上 `--appimage-extract-and-run`；某些麒麟默认策略还会拦未签名的单文件程序，
这时改用同目录的树：

```sh
tar xzf evobuddy-0.7.39-linux-aarch64.tar.gz && cd evobuddy-0.7.39 && ./run
# 或安装到 ~/.local：./install.sh
```

后端协议可以脱离界面单独验（这一条在麒麟服务器上已通过）：

```sh
(printf '%s\n' \
 '{"jsonrpc":"2.0","id":1,"method":"system.init","params":{"protocol_version":1,"host_capabilities":["rpc.invoke","event.emit","host.action","file.ref"]}}' \
 '{"jsonrpc":"2.0","id":2,"method":"rpc.invoke","params":{"cmd":"blob.echo","args":{"hi":"kylin"}}}' \
 '{"jsonrpc":"2.0","id":3,"method":"rpc.invoke","params":{"cmd":"job.start","args":{"name":"push"}}}' ; sleep 4) \
 | ~/.evobuddy/plugins/hello-workbench/bin/evobuddy-ext-workbench-example --stdio
```

注意请求体是 `params.cmd` / `params.args`，不是 `params.method`。

## 建议点验清单

第 1 条本机已经替你在 glibc 2.28 上跑过；2、3、4 只有真机能定论；5～8 在容器里跑通，请在真机复核。

1. **能起来**：裸启动不报 `GLIBC_2.xx not found`、不报缺 `libgtk-3.so.0`。若报 glibc，说明目标机低于 2.28。
2. **中文**：界面中文不是方块；在输入框里能用系统输入法（fcitx/ibus）打出中文。
   输入法不通时先试 `GTK_IM_MODULE=xim XMODIFIERS=@im=fcitx ./…AppImage`，见 `docs/linux-runtime-notes.md`。
3. **1366×768**：把分辨率调成麒麟常见的 1366x768，欢迎页右侧栏应可纵向滚动、窗口不越界。
4. **Wayland**：若在 Wayland 会话下运行（非 XWayland），记录窗口能否出现、能否输入、有无花屏。
   这一条是本机唯一无法代跑的：两个麒麟镜像里都没有 Wayland 合成器。
5. **发现与管理**（重点，这些在麒麟上确认可用）：设置→插件里 hello-workbench 一行存在、开关可拨；
   拨到关→重进该页应拒绝拉起后端；再拨回开→恢复；「卸载」后侧栏 EXT 条目消失、行数为 0；
   「重新扫描」应再次登记它并提示"扫描：新增 hello-workbench"。
   关掉的插件在**下次启动**时不会再出现在侧栏（Step 1 的已知边界，文档里写了）。
6. **退出无残留**：退出 EvoBuddy 后 `pgrep -af evobuddy-ext-workbench` 应该没有输出。
7. **日志**：插件的 stderr 落在 `~/.evobuddy/logs/plugin-hello-workbench.log`。
8. **状态文件**：正常启动**不该**产生 `~/.evobuddy/plugin-state.json`；只有你真的拨过开关才会有，
   内容约 35 字节、形如 `{"schema_version":1,"disabled":[…]}`，这是预期行为。

## 已在容器里跑过的证据

下面每一条都是对着本 kit 的 head `__HEAD__` 重跑的（不是沿用上一版 kit 的日志）；
哪份文件出自哪台机器、镜像 id 与时间对照见 `evidence/PROVENANCE.md`。

- **glibc 下限**：两个二进制的符号版本集合分别是
  宿主 `GLIBC_2.17 / 2.18 / 2.25 / 2.28`、示例后端 `GLIBC_2.17 / 2.18 / 2.28`，**没有任何 2.29 以上**
  （`evidence/glibc-symbol-table.txt`，objdump 原始输出；编译日志 `evidence/deb10-aarch64-compile.log`）。
  过程记录：本 kit 第一次编出来的示例是在 glibc 2.31 的桌面镜像里编的，拿到 2.28 机器上直接被拒
  `version 'GLIBC_2.30' not found`——这条只留在会话里，没有存日志，所以以左边的符号表为准。
- **麒麟服务器 V10 SP3（aarch64，glibc 2.28，无 X / 无 GTK）**：`ldd` 只需要宿主让给的 6 个 glibc 家族库，
  未解析依赖 0；用 `run` 启动能走到 GTK 初始化且没有任何符号版本拒绝；后端 NDJSON 握手完整，
  含 4 条 `event.emit` 帧；裸启动不落 `plugin-state.json`。截图类腿在这台机器上跑不了（没有 X）。
  原始输出在 `evidence/kylin-server-v10-sp3-glibc228.log`。
- **麒麟桌面 V10 SP1（aarch64，glibc 2.31，Xvfb）**：窗口真的画出来了，
  树版与 AppImage 版各跑一次 `EB_SELFTEST=1 EB_ASSERT=1`，两次都打印 `assertions passed`；
  `EB_PLUGIN_FLOW` 九步全部产出截图（`kylin/`），AppImage 版在 `kylin-appimage/`，
  十张（含欢迎页）**逐字节相同**——日志里那句 `identical: the AppImage behaves exactly like the tree` 就是它。
  末两步是：`8-rescan-back` 重扫回登记，`9-workbench` 点开插件自己的工作台行并断言 stack 子页是
  `workbench:hello-workbench`（`EB_ASSERT=1`，两版都打印 `plugin: assertions passed (9 steps)`）；
  把插件目录挪走再跑同一条流程，末步会变成 `plugin_absent=true` 且**不判失败**——那是干净安装的形状。
  原始输出在 `evidence/kylin-desktop-xvfb-9step.log`。
- **本 head 的差异（helper 的合成开关）在 Linux 上验了两层**：一是上面那条九步腿——`WEBKIT_DISABLE_COMPOSITING_MODE`
  现在默认就是 `1`，Xvfb 软件渲染路径没有退化，`helper_children=1` 与十张 PNG 都照旧；二是直接 exec 解包出来的
  `eb-preview-helper` 读 `/proc/environ`（`evidence/helper-env-probe.log`）：父环境用 `env -i` 清空时
  `WebKitWebProcess` 里带 `WEBKIT_DISABLE_COMPOSITING_MODE=1`，父环境显式给 `0` 时子进程里就是 `0`。
  诚实边界：helper **自身**的 `/proc/<pid>/environ` 只反映 `execve` 时的初始环境块，`setenv()` 不回写它，
  所以"默认生效"那一条的证据取的是 Web 子进程；而**真机上是否治好了空白正文，容器证明不了**（Xvfb 是 llvmpipe，
  压根不走硬件合成），判据在你机器上：不加任何环境变量就该出正文，stderr 不再出现 `preview web process crashed`。
- **麒麟桌面里的 XEmbed 像素**：`evidence/kylin-x11-frame-workbench.png` 是两条意图预演里停在第九步时用
  `import -window root` 拍的 X11 根窗口（1440x900，就是 `evidence/two-intents-smoke/frames/plugin-workbench-02.png`，
  同一轮完整输出在 `evidence/two-intents-smoke/two-intents-container-run.log`）。
  主区画出了示例工作台正文——标题「外部独立插件参考工作台」、Tailwind 卡片、六个按钮、
  日志区里的「等待点击触发后台推流...」，侧栏 `◆ Hello台  EXT` 处于选中态。宿主自己的快照通道拍不到这些。
- **裸 Debian 10 aarch64（最小环境）**：这一条跑在上一版 kit（head `9df6f21`，`../evobuddy-kylin-kit-9df6f21/evidence/`）上：
  `packaging/linux/test.sh evobuddy EB_SELFTEST=1 EB_ASSERT=1` 全绿——宿主 0 个字体、只从包外取 6 个库；
  解包树与 AppImage 两次运行都 `assertions passed`，产出的 PNG **逐字节相同**；33 步点击审计通过；
  `install.sh` 装出的 launcher 符号链接与 desktop 条目 Exec 可解析；合规文件检查通过。
  本 head 没有重跑那条最小环境腿（这一版与上一版只差内嵌 helper 的合成开关与一条白名单名字，且那条腿没有 X，走不到 helper），需要的话在容器里
  `packaging/linux/test.sh` 一次即可复现。
- **不写状态文件**：桌面麒麟容器里连续两次裸启动（`EB_SELFTEST` 但无管理动作）之后
  `~/.evobuddy/plugin-state.json` 仍不存在——之前修的那个"启动即落盘"缺陷在 Linux 路径上也成立。
- 以上都在**容器**里；真机的 UKUI GTK 模块、fcitx、显卡字体渲染替不了。


## 已知缺口（本机诊断，需要真机确认或后续修）

1. **插件页面的渲染已在麒麟桌面容器里验到；剩下的缺口是"页面里的点击"和真机。**
   工作台面板在 `preview_defaults_to_webview() && preview_linux::x11_display()` 为真时挂 `gtk::Socket`，
   由内嵌的 WebKitGTK helper 收养；helper 接受 **2.28 及以上**，所以麒麟桌面的 2.38.6 会被接受
   （合并前那版只认 2.28，真拒过它）。`EB_PLUGIN_FLOW` 第九步就是这条路径的自动点验，
   纯 Wayland 会话与 `EB_PREVIEW=native` 会给提示文字而不是页面，那是预期行为。
   两条要带着读的历史结论：
   * 早先那句「Linux 停在 `route=unbuilt`，因此没有页面宿主」是**读错了诊断**——`EB_PLUGIN_FLOW`
     前八步走的是「插件」管理页，而那一页画在 `unbuilt` 占位面板里（`shell.rs:2154` 用
     `fill_plugins(&self.unbuilt_info, …)` 填它），`route=unbuilt` 只是 stack 子页的名字。
     第九步补上后才真正覆盖页面。
   * C1 修复后 warm 到 `Ready` 且子进程持续存活——更早那版 kit 在同一步是
     `Dead("plugin closed stdout")`，那是 `PR_SET_PDEATHSIG` 绑在短命启动线程上被宿主自己杀掉，
     不是插件自己退出。
2. **`run` 把 `LD_LIBRARY_PATH` 泄漏给它自己调用的 `mkdir`/`sed`**，在开了 SELinux 的麒麟上会出现
   `sed: …/libselinux.so.1: no version information available` 这类噪声。功能不受影响，但会污染终端输出，
   值得在 launcher 里用 `env -u LD_LIBRARY_PATH` 包一层。
3. `EB_PLUGIN_FLOW=<dir>` **不会自己建目录**，目录不存在时截图会静默丢失（`scripts/kylin-run.sh` 已经先 `mkdir -p`）。
4. **`selftest.rs` 的合成点击点不动 `gtk::Switch`（X11 下）**：同一条九步腿，macOS 上
   `3-switch-off` 会给出 `switch=false` + 笔记「'hello-workbench' 已禁用」，麒麟容器里三行状态纹丝不动
   （`switch=true`、`entries=[…=true=Ready]`、`notes=[]`），而 `重新扫描` / `卸载` 两个普通按钮在两边都生效。
   `click()` 给事件写死了 `x=1, y=1` 和 toplevel 窗口（见 `crates/eb/src/selftest.rs` 的 `click`），
   GTK 的 event-widget 命中判定因此可能把事件判给别的控件——按钮靠 grab 还能收到，开关没有 grab。
   影响面：**九步流程里"拨开关"那两步在 Linux 容器里等于没测**，`assertions passed` 不代表开关可用；
   真机请手点（清单第 5 条）。修法是把坐标换成控件在事件窗口里的分配中心，改完要重跑 macOS + 两条容器腿。


## 本机没跑过的

- 纯 Wayland（非 XWayland）下的窗口与托管子窗口。
- glibc < 2.28 的麒麟变体（需要 Rust 自己支持更老的 target）。
- ibus 输入模块（bundle 只带 `im-xim`）。

## 怎么复现这两条腿

```sh
# 无显示（服务器麒麟，glibc 2.28）
docker run --rm --platform linux/arm64 -v "$PWD:/kit" macrosan/kylin:v10-sp3-2403 bash /kit/scripts/kylin228-run.sh
# 有 Xvfb（桌面麒麟，glibc 2.31）
docker run --rm --platform linux/arm64 -v "$PWD:/kit" kylin-arm64:v10sp1 bash /kit/scripts/kylin-run.sh
```

两个脚本都用 kit 内部相对路径，放到真机上直接 `bash scripts/kylin-run.sh` 也一样能跑。
