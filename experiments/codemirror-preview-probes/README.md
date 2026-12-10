# CodeMirror 预览方案的隐患探针

对照 `docs/codemirror-preview-design.md`。这里只验证，不实现预览迁移。

重跑：

```sh
sh experiments/codemirror-preview-probes/run.sh
```

Linux 部分使用本机已有的 `evobuddy-build-aarch64`（Debian 10 / arm64，和 Linux 包同一套构建镜像），里面临时安装 `xvfb`。结果在 `results/`。

这次跑下来，下面几条被探针打中。没有在这台机器上跑的，列在末尾。

- 预览服务是单线程、一次最多读 2048 字节。先连上但不把请求写完，下一条请求收不到响应。`POST` 的正文如果晚到，循环已经按第一次读到的内容回了包。同一地址第二次 `bind` 失败，生产代码用 `else { return }` 把这个错误丢掉。任意本机 TCP 客户端都能读到响应，没有令牌。
- `packaging/linux/run.sh` 把 `LD_LIBRARY_PATH` 指到包内 `lib/` 再 `exec` 应用。Debian 10 里一个链了系统 GTK 的子进程，只要继承这个变量，动态链接器就会改去加载目录里的假 `libgtk-3.so.0`，打印 `STUB_LIBGTK_LOADED`，然后 `undefined symbol: gtk_init_check`（退出 127）。子进程在 `exec` 前清掉该变量，则加载 `/usr/lib/aarch64-linux-gnu/libgtk-3.so.0` 并正常 `gtk_init`。构建镜像的 `pkg-config webkit2gtk-4.0` 不存在。目标 Linux 桌面的 WebKitGTK 锁在 2.28（`webkit2gtk-4.0` / libsoup2），这是硬约束。Debian 10 镜像源里的候选包是 `2.38.6-0+deb10u1`，比目标桌面新，不能拿来代替 2.28 做验收，也不能按它给 helper 定符号版本。
- `GDK_BACKEND` 必须在 `gtk_init` 之前生效。Debian 10 上初始化之后再 `g_setenv(GDK_BACKEND, wayland)`，显示保持 `GdkX11Display`。初始化之前设成 `wayland`，`gtk_init_check` 失败。这台 Mac 上初始化之后设成 `x11`，显示保持 `GdkQuartzDisplay`；初始化之前设成 `x11`，`gtk_init_check` 直接失败。`main.rs` 在 `gtk::Application::new` 之前没有设置这个变量。
- XEmbed：`gtk_plug_get_id` 返回 2097155，和普通顶层窗口的 XID 2097159 不是同一个数。`gtk_socket_add_id` 用 plug id 能嵌进去；用 0 嵌不进。用普通顶层窗口的 XID，GTK 警告 `Can't add non-GtkPlug to GtkSocket`，随后进程在 GDK 的 X 错误陷阱里 abort。
- `tool_preview` 和 `task.artifacts` 不是一摞。写入文件会清掉 Read 预览，但留下已写文件。`begin_task` 换路线时不清除预览字段。`open_task` 和 `new_task` 清预览、不清已写文件。关单个标签只改 `task.artifacts`。
- `theme_view.rs` 标了 validation-only，只 `loadRequest`，会 `activateIgnoringOtherApps(true)`，没有 `size-allocate` 或 `configure-event`。
- wry 0.57.1 的创建入口是 `WebViewBuilder::build_as_child<W: HasWindowHandle>`。`SetParent` 出现在 `WebViewExtWindows::reparent` 内部，不是给应用自己拿 HWND 去挂的公开步骤。`set_bounds` 只对 child webview 有效。默认 features 是 `os-webview` 和 `x11`，会在 Linux target 上打开可选的 `gtk` 0.18 和 `webkit2gtk` 2.0.2。设计把 `wry` 放在 Windows-only 依赖里时，不会把这套 gtk 编进 macOS/Linux 构建。`linux-body` 要求 `webkit2gtk/v2_40`，不能当作 WebKitGTK 2.28 的后端。
- 当前 `objc2-web-kit` 依赖没有关 default features，解析结果里已经包含 `WKUserContentController`。关掉 default features、只留 `WKSnapshotConfiguration` 和 `block2` 时，这个类型才消失。设计把 Rust→JS 写成 `WKUserContentController` 仍然不对：绑定自己的说明是 JavaScript 向原生发消息，而 `theme_view.rs` 没有调用 `evaluateJavaScript`。

没有跑到的部分：一台 Windows 上的真实 HWND 嵌套。WebKitGTK 2.28.1 上的 XEmbed 清单见下面的「步骤 ④a 结论」。2.28 本身不是待确认项。

## 步骤 ④a 结论

设计的验收是整张清单：socket/plug 收养、鼠标、键盘、fcitx(XIM) 中文、HiDPI、`ResizeObserver`、`web-process-crashed`。任一失败就放弃 XEmbed，Linux 保持原生，Linux 部分终止。

2026-11-04 在本机 Docker 镜像 `kylin-arm64:v10sp1`（Kylin V10 SP1，KYLIN_RELEASE_ID=2403，aarch64，glibc 2.31，GTK 3.24.23）里跑了 `linux-webkit228/`。镜像里已经装着 WebKit 2.38.6。探针只在这个临时容器里把库降到归档包 `libwebkit2gtk-4.0-37=2.28.1-1kylin1k7`（JSC 同版本）。运行时 `webkit_get_*_version` 打印 `2.28.1`，映射文件是 `libwebkit2gtk-4.0.so.37.44.3`，链接的是 `libsoup-2.4`。这是 2403 用户空间加上归档库。容器加了 `seccomp=unconfined` 和 `apparmor=unconfined`，WebKit 的 bubblewrap 才能启动。没有设置 `WEBKIT_DISABLE_SANDBOX_THIS_IS_DANGEROUS`。Web 进程命令行是 `WebKitWebProcess`。显示是 Xvfb `:98`，`GDK_BACKEND=x11` 在 `gtk_init` 之前，`GDK_SCALE=2`，`GTK_IM_MODULE=xim`，`XMODIFIERS=@im=fcitx`。fcitx 4.2.9.8 的拼音数据在。`fcitx-vk.so` 和三个 sogou 模块被移开，否则这个无头 Xvfb 上 fcitx 会在 `fcitx-vk.so` 里收到信号 11。

`results/linux-webkit228.txt` 里这一轮的结果：

- 收养：通过。plug id `8388611`，`plug-added` 时 plug window 非空，X 错误陷阱为 0，页面 `LOADED`。
- 鼠标：通过。页面收到 `360,386`。
- 键盘：通过。页面收到 `a`。
- fcitx(XIM) 中文：失败。fcitx 状态是 2。输入 `zhong` 时候选窗宽度从 80 增到 240，再增到 400。随后的空格和回车没有把它关掉，宽度回到 240，高度仍是 54。同一个 plug 里的 `GtkEntry` 没有 `insert-text`，文本为空。页面文本停在键盘测试留下的 `a`，`composition` 为空，按键记录是 `aUnidentifiedEnter`。
- HiDPI：通过。socket 的 scale 是 2，页面 `devicePixelRatio` 是 2，socket 和 plug 都是 1440×1120。
- `ResizeObserver`：通过。构造函数存在。窗口缩到 480×360 之后，记录从 `720x526` 变成 `480x326`。
- `web-process-crashed`：通过。对 `WebKitWebProcess` 发送 `SIGKILL` 后，helper 先打印 `web-process-crashed` 和 `web-process-terminated reason=0`，当时进程还在，然后以状态 3 退出（`wait` 状态 768）。更早一轮里对同一进程发 `SIGSEGV`，8 秒内没有这组信号。

无头清单在 fcitx 中文上失败，记录留在上面。v0.7.39 在真机 X11 上用 `EB_PREVIEW=webview` 跑通之后，未设置变量的默认改为 WebView。失败仍在这次进程回到文本视图。`EB_PREVIEW=native` 强制文本视图。`main.rs` 仍不设置 `GDK_BACKEND`，`packaging/linux/run.sh`、`Dockerfile.build`、`bundle.sh` 没有为 helper 改环境。Debian 10 上更早的最小收养、`gtk_init_check` 失败，以及子进程继承包内 `LD_LIBRARY_PATH` 后加载假 `libgtk`（退出 127），仍记在 `results/linux.txt`。
