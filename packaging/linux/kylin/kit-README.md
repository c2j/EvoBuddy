# EvoBuddy 0.7.39 — Kylin aarch64 验证包

构建环境：Debian 10 容器（glibc 2.28，即本项目声明的下限），飞腾/鲲鹏 aarch64 原生构建。
宿主是这台 macOS，构建与自检全在容器里完成；下面每一项证据都注明它是在哪台"机器"上跑的。

**先读这一句**：Linux/Kylin 上**插件的网页面板还渲染不出来**（平台缺口，不是插件示例的缺陷，见"已知缺口"）。
所以本包在麒麟上要验的是**发现、登记、启用/禁用、卸载、重扫、退出回收、以及后端协议**——这些都能验；
「Hello台」页面正文会停在"该页面尚未构建"的样子，点不到里面的按钮。

## 拷到真机

整包已经打成上一层目录里的一个文件（约 63 MB，内容就是下面列出的全部）：

```sh
# 在 macOS 上
scp ../evobuddy-kylin-kit.tar.gz ../evobuddy-kylin-kit.tar.gz.sha256 user@kylin:~/
# 在麒麟上
sha256sum -c evobuddy-kylin-kit.tar.gz.sha256 && tar xzf evobuddy-kylin-kit.tar.gz && cd evobuddy-kylin-kit
sha256sum -c *.sha256          # 再校里面两个成品
```

`app/` 那 44 MB 没打进整包（内容与 `evobuddy-0.7.39-linux-aarch64.tar.gz` 完全一致），
需要现成的树就先 `tar xzf evobuddy-0.7.39-linux-aarch64.tar.gz`。

## 目录

```
evobuddy-0.7.39-linux-aarch64.AppImage   # 单文件，--appimage-extract-and-run 直接跑
evobuddy-0.7.39-linux-aarch64.tar.gz     # 同一棵目录树，给 install.sh / 打包用
*.sha256                                 # 传输前后都校一下：sha256sum -c evobuddy-*.sha256
app/                                     # 已解开的树，run 是入口
plugins/hello-workbench/                 # 插件示例（含后端二进制，GLIBC 下限 2.28）
scripts/kylin228-run.sh                  # 无显示环境的复现腿（glibc 2.28 麒麟服务器版跑过）
scripts/kylin-run.sh                     # 有 Xvfb 的复现腿（glibc 2.31 麒麟桌面版跑过）
kylin/                                   # 桌面麒麟容器里跑出的 8 张流程截图 + 欢迎页
kylin-appimage/                          # 同一套流程走 AppImage 的截图（与上面逐字节相同）
evidence/                                # 四条腿的原始输出 + Debian 10 编译日志 + 符号版本表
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

- **glibc 下限**：两个二进制的符号版本集合分别是
  宿主 `GLIBC_2.17 / 2.18 / 2.25 / 2.28`、示例后端 `GLIBC_2.17 / 2.18 / 2.28`，**没有任何 2.29 以上**
  （`evidence/glibc-symbol-versions.txt`，objdump 原始输出）。
  过程记录：本 kit 第一次编出来的示例是在 glibc 2.31 的桌面镜像里编的，拿到 2.28 机器上直接被拒
  `version 'GLIBC_2.30' not found`——这条只留在会话里，没有存日志，所以以左边的符号表为准。
- **麒麟服务器 V10 SP3（aarch64，glibc 2.28，无 X / 无 GTK）**：`ldd` 只需要宿主让给的 6 个 glibc 家族库，
  未解析依赖 0；用 `run` 启动能走到 GTK 初始化且没有任何符号版本拒绝；后端 NDJSON 握手完整，
  含 4 条 `event.emit` 帧。截图类腿在这台机器上跑不了（没有 X）。
- **麒麟桌面 V10 SP1（aarch64，glibc 2.31，Xvfb）**：窗口真的画出来了，
  树版与 AppImage 版各跑一次 `EB_SELFTEST=1 EB_ASSERT=1`，两次都打印 `assertions passed`；
  `EB_PLUGIN_FLOW` 八步全部产出截图（`kylin/`），AppImage 版在 `kylin-appimage/`，
  九张（含欢迎页）**逐字节相同**——日志里那句 `identical: the AppImage behaves exactly like the tree` 就是它。
- **裸 Debian 10 aarch64（最小环境）**：`packaging/linux/test.sh evobuddy EB_SELFTEST=1 EB_ASSERT=1` 全绿
  ——宿主 0 个字体、只从包外取 6 个库；解包树与 AppImage 两次运行都 `assertions passed`，
  产出的 PNG **逐字节相同**（`evidence/deb10-render-*.png`，md5 一致）；33 步点击审计通过；
  `install.sh` 装出的 launcher 符号链接与 desktop 条目 Exec 可解析；合规文件检查通过。
  原始输出在 `evidence/deb10-bare-aarch64-testsh.log`。
- **不写状态文件**：桌面麒麟容器里连续两次裸启动（`EB_SELFTEST` 但无管理动作）之后
  `~/.evobuddy/plugin-state.json` 仍不存在——之前修的那个"启动即落盘"缺陷在 Linux 路径上也成立。
- 以上都在**容器**里；真机的 UKUI GTK 模块、fcitx、显卡字体渲染替不了。

## 已知缺口（本机诊断，需要真机确认或后续修）

1. **这份 kit 里没有 Linux 插件网页宿主**（构建基线是合并 #46 之前的 0.7.39）。`theme_view`（WKWebView）是
   `#[cfg(target_os = "macos")]`，`wry`/WebView2 只在 `[target.'cfg(target_os = "windows")'.dependencies]` 里，
   bundle 的 `lib/` 也确实没有 `libwebkit2gtk` / `JavaScriptCore`。后果在麒麟上观测到的是 EXT 页面正文停在
   `route=unbuilt`。
   **归因更正**：当时同一步还看到 warm 之后变成 `Dead("plugin closed stdout")`，我原先写成"子进程被拉起、
   随即因为通道被关而退出"——那是错的。真实原因是宿主侧 C1：`PR_SET_PDEATHSIG` 绑在发起 `clone()` 的短命
   启动线程上，线程返回即触发内核杀子进程，`cce37b8` 起所有 fork 走长命 `evobuddy-spawner` 线程已修。
   **状态更新**：#46（main `b3b7c5c`）把 Linux 的网页预览改为默认开启，工作台面板在 X11/XWayland 会话下
   已经挂 `gtk::Socket` 由内嵌 WebKitGTK helper 收养，所以"没有宿主"这一条在合并后的 head 上不再成立；
   剩下的只是 Kylin aarch64 真机渲染未验证——需要在新 head 上重打 kit 再上机。
2. **`run` 把 `LD_LIBRARY_PATH` 泄漏给它自己调用的 `mkdir`/`sed`**，在开了 SELinux 的麒麟上会出现
   `sed: …/libselinux.so.1: no version information available` 这类噪声。功能不受影响，但会污染终端输出，
   值得在 launcher 里用 `env -u LD_LIBRARY_PATH` 包一层。
3. `EB_PLUGIN_FLOW=<dir>` **不会自己建目录**，目录不存在时截图会静默丢失（`scripts/kylin-run.sh` 已经先 `mkdir -p`）。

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
