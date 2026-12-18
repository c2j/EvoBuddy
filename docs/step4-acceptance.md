# issue #54 步骤 4：三平台发布验收（turnkey）

issue #54 步骤 4 原文：

> **三平台发布验收：** macOS、Windows（WebView2）、Linux（X11/WebKitGTK）分别用对应发布构建和目标桌面环境实测，记录系统和运行时版本。每个平台走通报告与配图闭环，并检查焦点、选区、复制、滚动、收起／重开和原生回退。WebView 宿主存在或单元测试通过不等于平台 UI 已验收；任一平台未验证就标记为未验收。

本文档是这条验收的 turnkey 包：三平台各自的构建与 `EB_ASSERT` 命令、版本记录命令、Windows
WebView2 专项验证点、人工交互清单和证据留存指引。

## 0. 现状（先读这一段）

| 平台 | 自动化 | 人工闭环 | 结论 |
| --- | --- | --- | --- |
| Linux（X11 / WebKitGTK） | `check.yml` 的 `linux-smoke`（xvfb 几何断言，随 #58 合并） | 未做 | **未验收** |
| macOS（WKWebView） | 无 CI 冒烟；`build.yml` 的 macos job 在打 tag / `workflow_dispatch` 时跑 `packaging/macos/verify.sh` | 本机实测过，但未按步骤 4 留证据 | **未验收**（补齐证据后才算） |
| Windows（WebView2） | 本轮新增 `check.yml` 的 `windows-smoke`（**尚未运行过**） | 未做 | **未验收** |

**Windows 的 gnu 目标在本仓库从未完成过链接**，`build.yml` 的 windows job 因此是
`continue-on-error: true`（`docs/codemirror-preview-design.md` 文首「实现与本文的偏差」）。
本轮新增的 `windows-smoke` **没有**设软失败：Windows 上的平台问题正是步骤 4 要的发现，
软失败会把它埋掉。首跑结果（红/绿、失败输出）即为证据，出现失败时按「如实记录、不掩盖」
处理，不允许改成跳过或弱化断言。

## 1. 记录系统与运行时版本（每平台必做）

issue 要求「记录系统和运行时版本」。每跑一个平台，把下面这张表填好并随证据一起留存：

| 项 | Linux | macOS | Windows |
| --- | --- | --- | --- |
| 系统版本 | `cat /etc/os-release` | `sw_vers` | `cmd /c ver` |
| 桌面环境 / 显示 | `echo $XDG_SESSION_TYPE $GDK_BACKEND` | 系统设置 → 显示器（DPR） | 设置 → 显示（缩放 %） |
| GTK 版本 | `pkg-config --modversion gtk+-3.0` | `pkg-config --modversion gtk+-3.0` | MSYS2 UCRT64 里 `pkg-config --modversion gtk+-3.0` |
| WebView 运行时 | `pkg-config --modversion webkit2gtk-4.0`（无则记「无」） | `/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' /System/Library/Frameworks/WebKit.framework/Resources/Info.plist` | 见 §3.1 |
| 工具链 | `rustc --version` | `rustc --version` | `rustc --version`（MSYS2 shell 内） |
| 构建产物 | `dist/evobuddy-<v>-linux-<arch>.tar.gz` / `.AppImage` | `dist/evobuddy-<v>-macos-<arch>.tar.gz` | `evobuddy-<v>-windows-x86_64.zip` |

## 2. 三平台构建与 `EB_ASSERT` 运行命令

### 2.1 Linux（X11 / WebKitGTK）

```sh
# 依赖（与 check.yml 的 linux-smoke 完全相同）
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config libgtk-3-dev \
  xvfb xauth dbus-x11 \
  fonts-dejavu-core fonts-noto-core fonts-wqy-microhei

# 发布构建：Debian 10 / glibc 2.28 容器内打包（需要 Docker）
packaging/linux/package.sh     # → dist/app/run、dist/evobuddy-<v>-linux-<arch>.tar.gz、.AppImage
packaging/linux/verify.sh      # 在裸 Debian 10 容器里跑 EB_SELFTEST=1 EB_ASSERT=1

# 桌面会话里直接跑（要 GUI 交互的那条腿）
EB_SELFTEST=1 EB_ASSERT=1 dist/app/run

# 没有显示器时（CI 用的就是这条命令）
timeout 600 xvfb-run -a --server-args="-screen 0 1920x1080x24" \
  dbus-run-session -- env EB_SELFTEST=1 EB_ASSERT=1 dist/app/run 2>&1 | tee /tmp/eb-linux.log
```

判据：退出码 0，且日志里有 `css: parsed`、`selftest: window`、`selftest: assertions passed`。

**预览宿主的硬约束**：`crates/eb/src/preview_helper_linux.c` 用
`dlopen("libwebkit2gtk-4.0.so.37")`（退回 `.so.0`）加载**系统** WebKitGTK，要求 4.0 API
（libsoup2）且 ≥ 2.28；发行包不带 webkit。`ubuntu-24.04`（CI 镜像）已不带 4.0，所以：

```sh
# 先确认这台机器到底有没有
ls /usr/lib/*/libwebkit2gtk-4.0.so.* 2>/dev/null; pkg-config --modversion webkit2gtk-4.0

# 有：走 WebView 腿（必须是 X11 会话；纯 Wayland 要自己设 GDK_BACKEND）
GDK_BACKEND=x11 EB_PREVIEW=webview dist/app/run

# 没有：只能验收「原生回退」这条腿（helper 拒绝启动 → 粘性回到文本视图）
EB_PREVIEW=native dist/app/run
```

回退时 stderr 会打印 `[evobuddy] system WebKitGTK was not found. Showing the native view`
（版本过低则是 `system WebKitGTK is <v>; Linux CodeMirror preview needs WebKitGTK 2.28 or
newer. Showing the native view`）。设计文档记录的目标机是麒麟桌面 V10 SP1（WebKitGTK 2.28.1）。

### 2.2 macOS（WKWebView）

```sh
brew install gtk+3 pkg-config librsvg
export PKG_CONFIG_PATH="/opt/homebrew/lib/pkgconfig:$PKG_CONFIG_PATH"   # Apple Silicon

packaging/macos/bundle.sh     # → dist/EvoBuddy.app、dist/evobuddy-<v>-macos-<arch>.tar.gz
packaging/macos/verify.sh     # load command 审计 + 藏 Homebrew + EB_ASSERT / EB_CLICK_ASSERT / fake agent

# 单跑几何断言
EB_SELFTEST=1 EB_ASSERT=1 dist/EvoBuddy.app/Contents/MacOS/evobuddy
```

注意两点：

- 未签名 app 首次启动需要右键 → Open，或 `xattr -dr com.apple.quarantine dist/EvoBuddy.app`。
- 带 `EB_*` 旗标跑 GUI harness 前用临时 `HOME`（`HOME=/tmp/eb-home-XX <binary>`），否则收尾会把
  转录写回 `~/.evobuddy/tasks.json` 覆盖真实存档（见 `docs/local-verification.md`）。

预览宿主是 `preview_panel.rs` 的 WKWebView（锚点 `detail.body`），默认开启；
`EB_PREVIEW=native` 强制原生文本视图。

### 2.3 Windows（WebView2）

准备（MSYS2 UCRT64，与 CI 的 `windows-smoke` 一致）：

```sh
pacman -S --needed mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-gtk3 mingw-w64-ucrt-x86_64-pkg-config
rustup target add x86_64-pc-windows-gnu
```

仓库没有 `.gitattributes`，Git for Windows 默认 `core.autocrlf=true` 会把脚本检出成 CRLF，
bash 会在第一行退出：`git config core.autocrlf false && git checkout -f -- .`。

```sh
# 冒烟（CI 与本机同一条路径；EB_PROFILE=release 即 issue 要求的「发布构建」）
EB_PROFILE=release bash packaging/windows/smoke.sh

# 发行打包（DLL 集合 + zip；未验证、非自包含，见其脚本头注释）
bash .github/scripts/build-windows.sh
```

判据同 Linux：退出码 0 + 三行日志。`smoke.sh` 会先把 `WebView2Loader.dll`（来自
`webview2-com-sys` 的 `OUT_DIR/x64/`）拷到二进制旁边——gnu 目标 import 它，缺了进程会在
`main` 之前以 `STATUS_DLL_NOT_FOUND` 死掉，看起来像「什么都没发生」。

交互腿的日志：Windows 构建是 `windows_subsystem = "windows"`（GUI 子系统），**stdout 只有在
被重定向/管道接管时才有输出**。人工验收时这样启动才能拿到日志：

```sh
EB_DEBUG=1 ./target/x86_64-pc-windows-gnu/release/evobuddy.exe > ~/eb-manual.log 2>&1 &
```

## 3. Windows WebView2 专项验证点

### 3.1 运行时（Evergreen Runtime）在不在

`WebView2Loader.dll` 只是**加载器**，不是运行时；机器上还得装了 WebView2 Runtime。

```powershell
# 机器级 / 用户级 Evergreen Runtime 版本
Get-ItemProperty 'HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue | Select-Object pv, name
Get-ItemProperty 'HKCU:\Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}' -ErrorAction SilentlyContinue | Select-Object pv, name
```

运行时缺失时应用走 `GetAvailableCoreWebView2BrowserVersionString` 检测 → stderr 打印
`[evobuddy] WebView2 Runtime is missing. Install the Evergreen Bootstrapper
(https://go.microsoft.com/fwlink/p/?LinkId=2124703) and open the file again. The native view is
shown until then.`，并**粘性**回到原生文本视图（直到进程退出）。这条腿本身要验收。

### 3.2 必须逐条确认的点

对照 `docs/codemirror-preview-design.md` §3 步骤 ⑤ 的验收列（Windows 验证机「同 ③ 功能面」）：

- [ ] gnu 目标 `cargo build` 通过，且 `WebView2Loader.dll` 来源可指认（`webview2-com-sys`
      0.39.1 的 `x64/WebView2Loader.dll`，经其 `build.rs` 拷到 `OUT_DIR/x64/`）。
- [ ] 预览页面真的渲染出来（CodeMirror），不是只有宿主控件在。
- [ ] 子 HWND 非空，且矩形与锚点（`detail.body` 内专用 `DrawingArea`）重合；拖 sash、最大化
      面板、移动窗口后仍重合（bounds 是**逻辑像素**，wry 按子 HWND 的 DPI 换算）。
- [ ] DPI 切换（150%）后页面不偏移、不裁切。
- [ ] Runtime 缺失 → 安装引导 + 原生回退（§3.1）。
- [ ] 面板显示后 15 秒内页面没有 `ready` → 粘性回退原生（错误表三平台统一）。
- [ ] 点 artifact 卡切回原生 `code()` 时 WebView 只隐藏不销毁；再点同一文件的 Read 复用同一个
      WebView，不重新 `build_as_child`。
- [ ] `EB_PREVIEW=native` 强制原生文本视图；`EB_PREVIEW=webview` 显式选 WebView。

## 4. 人工交互验收清单（issue 步骤 4 原文项）

每平台都要走一遍。前置：用本机已配置的 agent 发一条会往**任务工作区**里写「一份 Markdown
报告 + 一张配图（PNG/JPEG）」的请求（agent 配置配方见 `docs/local-verification.md` 第 12 条起
与 `docs/manual-verification.md`）。

`EB_ARTIFACT=1` 可以先做**离线预演**（内存里 seed 两个文件 `notes.md` + `demo.py`、不挂
harness、窗口不退出）：它覆盖面板/标签/选区/复制/收起重开，但**不覆盖 WebView 预览**——
seed 不登记真实文件，走的是原生 `code()` 路径。

### 4.1 报告与配图闭环

- [ ] 右栏 Artifact 列表出现两个条目，来源标成「生成／修改过」。
- [ ] 点开报告：Markdown「成品／源码」切换可用。
- [ ] 点开配图：缩放、适应面板可用。
- [ ] 引用一段选区到输入框：带文件名与版本，**不重新读盘、不自动发送**。
- [ ] 再发一轮让 agent 改报告：新版到达但**不抢焦点**，当前阅读不被切换；「查看新版」指向最新版，
      主动点它才替换。
- [ ] 工作区内的相对路径配图自动可见；远程 URL、绝对路径、越界链接不自动加载。

### 4.2 交互六项

- [ ] **焦点**：打开预览不抢输入框焦点；agent 写别的文件不切走正在看的文件。
- [ ] **选区**：选中一段文字能引用到对话；行号只在能准确映射时出现（Markdown 成品视图可省略）。
- [ ] **复制**：代码/纯文本复制可用（WebView 内 Ctrl/Cmd+C 与面板复制按钮都试）。
- [ ] **滚动**：长文件滚动到底不跳位；切标签再回来位置不丢。
- [ ] **收起／重开**：收起右栏再打开，当前阅读快照与固定状态还在；切任务再回来仍在。
      （**重启后不保留是 V1 语义，不是缺陷**。）
- [ ] **原生回退**：WebView 不可用（`EB_PREVIEW=native` 或运行时缺失）时，文本查看、选区引用、
      复制、符合授权条件的外部打开仍然可用。

### 4.3 边界（不通过就是缺陷）

- [ ] 同一路径删除后重建 → 标「已替换」，不继承旧对象的单文件授权。
- [ ] 符号链接改指 → 按新目标重新判定。
- [ ] 工作区外文件未授权 → 标明原因，不可读不可开。

## 5. 证据留存

- **日志**：每平台的 `EB_ASSERT` 完整输出（Linux `/tmp/eb-linux.log`、macOS
  `dist/macos-verify/*.log`、Windows `dist/evobuddy-windows-selftest.log`）；CI 侧是
  `evobuddy-linux-selftest-log` / `evobuddy-windows-selftest-log` 两个 artifact。
- **截图**：放到 `docs/screenshots/step4/`，命名 `<platform>-<NN>-<项目>.png`（例如
  `windows-03-webview2-report.png`）。需要留证的关键帧：预览渲染、选区引用、收起重开前后、
  原生回退。
- **版本表**：§1 那张表填好的版本，连同日志与截图一起贴到 issue #54 的评论里。
- **失败也要留**：某个平台跑不通时，把失败输出原样贴出来并标「未验收」，不要重跑成绿灯。

## 6. 本轮 CI 变更与理由

`check.yml` 新增 `windows-smoke`（既有 `test` / `linux-smoke` 步骤**未改动**）：

| 变更 | 理由 |
| --- | --- |
| `runs-on: windows-latest` | 与 `linux-smoke` 同构：per-push 守卫用 `*-latest`，发布打包用钉住的镜像（`build.yml` 的 windows job 是 `windows-2022`） |
| `targets: x86_64-pc-windows-gnu` | MSYS2 的 GTK 3 是 MinGW-w64，只能用 gnu 目标链接；runner 默认 host 是 msvc |
| `msys2/setup-msys2@v2` + UCRT64 + gcc/gtk3/pkg-config | 与 `build.yml` 的 windows job 同一套依赖获取方式（现成者，不引入 gvsbuild/vcpkg）；MINGW64 已废弃 |
| 缓存 `~/.cargo/*` 与 `target` | 与 `linux-smoke` 同一条 key 规则（`Cargo.lock` 哈希）；冷编译 gtk-rs + wry 的 Windows 依赖是这条 job 的大头 |
| 脚本 CRLF 归一化一步 | 仓库无 `.gitattributes`，Git for Windows 默认 `core.autocrlf=true`，CRLF 脚本在 bash 第一行就退出 |
| `bash -n packaging/windows/*.sh` | `build.yml` 对另两个平台的脚本做同样的语法检查；这条 job 自己拥有这个脚本 |
| 调 `packaging/windows/smoke.sh` | CI 与本机同一条路径（Linux 侧的既定做法：开发者与 CI 走同一条脚本） |
| 日志 artifact | 与 `linux-smoke` 一致；失败时日志是唯一的证据 |
| **不**设 `continue-on-error` | Windows 平台问题是步骤 4 要的发现，软失败等于掩盖 |
| **不**跑 `cargo test --workspace` | 工作区测试未在 Windows 上验证过；Linux 的 `test` job 仍全量跑 |

## 7. 已知限制与未验收项

- **Windows 产物不自包含**：GSettings schema、immodules、gdk-pixbuf loader cache、图标主题、
  字体都仍来自 MSYS2 安装（ui-spec §10-24）；没装 MSYS2 的机器起不来。
- **Windows 7 / 8.1 未验证且文档自相矛盾**（ui-spec §10-23）；UCRT64 目标是 Win10+。
- **Windows gnu 链接从未成功过**，`windows-smoke` 首跑可能直接红在链接或 `WebView2Loader` 上。
  这时如实记录失败输出，按 `docs/codemirror-preview-design.md` §4「Windows gnu 链接
  WebView2Loader 失败」的对策处理（明示切 MSVC 并改 `build-windows.sh`），不要弱化断言。
- **Linux 的 WebView 腿**在 `ubuntu-24.04` 上跑不了（无 `libwebkit2gtk-4.0`），只能在仍带 4.0
  的目标桌面（麒麟 V10 SP1 一类）上验收。
- 本轮**没有**任何产品代码改动，也没有做真机验收；本文档 + CI job 是把验收变成可执行动作，
  不是验收结论。
