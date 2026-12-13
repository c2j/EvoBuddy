# Kylin / glibc-2.28 aarch64 打包与点验

这里的文件**不参与 CI**：CI 用的是上层的 `Dockerfile.build` / `Dockerfile.test` /
`package.sh` / `verify.sh`，它们保持原样。本目录只解决一件事——**在国内网络 + Apple Silicon
这台开发机上**，把 0.7.39 的 aarch64 包（宿主 + 插件示例）复现出来，并留下真机能跑的复验脚本。
版本、包集合、工具链与 CI 完全一致，差异只在传输方式。

## 文件

| 文件 | 作用 |
| :-- | :-- |
| `Dockerfile.build.kit` | `../Dockerfile.build` 的等价替身：NJU 的 buster 归档 + `Acquire::GzipIndexes` 等传输修正 |
| `Dockerfile.test.kit` | `../Dockerfile.test` 的替身，带 apt 重试环（503 时不用从头再来） |
| `provision.sh` | 把上面那套装进**长命容器**里分批装：失败的下载留在 `/var/cache/apt/archives`，重试只需几秒 |
| `compile.sh` | 在容器里编宿主与示例后端；`cargo` 全量日志写 `/compile-*.log`，只把 error 段打出来 |
| `make-kit.sh` | 把 `dist/` + 示例仓库 + 下面的脚本装配成一个可 scp 走的验证包 |
| `kylin228-run.sh` | 无显示环境的腿：依赖闭包、符号版本、后端握手、状态文件 |
| `kylin-run.sh` | 有 Xvfb 的腿：欢迎页自检 + `EB_PLUGIN_FLOW` 九步截图（末步打开工作台页面）+ 树/AppImage 渲染比对 |
| `kit-README.md` | `make-kit.sh` 装到包根部的 `README.md`（点验清单与已知缺口） |

## 完整复现

```sh
root=/path/to/EvoBuddy-step1                 # 工作树根
kit=/path/to/evobuddy-kylin-kit              # 输出目录

# 1. 源码与依赖： crates 在宿主上 vendor，容器里一个字节都不走 crates.io
tar czf /tmp/eb-src.tar.gz      -C "$root" --exclude .git --exclude target --exclude dist .
tar czf /tmp/example-src.tar.gz -C "$root/../evobuddy-ext-workbench-example" \
    --exclude .git --exclude target --exclude node_modules --exclude web-dist .
(cd "$root" && cargo vendor /tmp/vendor-crates > /tmp/vendor-config.toml)

# 2. 起容器并装环境（装坏了就 docker rm -f kitbuild 重来，缓存还在卷上）
docker run -d --name kitbuild --platform linux/arm64 \
  -v /tmp/vendor-crates:/vendor-crates -v /tmp:/io:ro debian:10 sleep infinity
docker cp packaging/linux/kylin/provision.sh kitbuild:/
docker exec kitbuild bash /provision.sh
#    rsproxy 拉不到工具链时，从本机已有的镜像里搬（版本一致即可，别改包集合）：
#    id=$(docker create --platform linux/arm64 ccsafeenv-linux-builder:kylinv10)
#    docker cp "$id:/root/.cargo"  kitbuild:/usr/local/cargo
#    docker cp "$id:/usr/local/rustup" kitbuild:/usr/local/rustup ; docker rm "$id"

# 3. 编译（Linux-only 模块在这里才会被编译，见下面的坑）
docker cp /tmp/eb-src.tar.gz /tmp/example-src.tar.gz compile.sh kitbuild:/
docker exec kitbuild bash /compile.sh

# 4. 打包：bundle.sh 会同时产出 tar.gz 与 type-2 AppImage
docker exec kitbuild bash -c 'bash /src/packaging/linux/bundle.sh \
  /src/target/release/evobuddy evobuddy 0.7.39 aarch64'
docker cp kitbuild:/out/. "$root/dist/"
docker cp kitbuild:/example/target/release/evobuddy-ext-workbench-example /tmp/

# 5. 裸环境自检（宿主无 GTK / 无字体）
docker build -f packaging/linux/kylin/Dockerfile.test.kit --platform linux/arm64 \
  -t evobuddy-test-aarch64 "$root"
docker run --rm --platform linux/arm64 --user "$(id -u):$(id -g)" -e HOME=/tmp \
  -v "$root/dist:/out" evobuddy-test-aarch64 \
  bash /src/test.sh evobuddy EB_SELFTEST=1 EB_ASSERT=1

# 6. 组验证包（约 63 MB，排除 app/ 去重）
LINUX_BACKEND=/tmp/evobuddy-ext-workbench-example \
  bash packaging/linux/kylin/make-kit.sh "$kit"
tar czf ../evobuddy-kylin-kit.tar.gz --exclude app -h "$(basename "$kit")"

# 7. 两条腿在真机或本地麒麟镜像里跑
docker run --rm --platform linux/arm64 -v "$kit:/kit" macrosan/kylin:v10-sp3-2403 bash /kit/scripts/kylin228-run.sh
docker run --rm --platform linux/arm64 -v "$kit:/kit" kylin-arm64:v10sp1          bash /kit/scripts/kylin-run.sh
```

## 会踩的坑（都实际踩过）

- **必须真的编译一次 Linux**。`crates/eb/src/preview_linux.rs` 这类文件在 macOS 上根本不进编译单元，
  `cargo check` 全绿也照样过不去 Linux：本次就撞了 `error[E0015]`（`const { RefCell::new(HashSet::new()) }`）。
- **apt 传输**：buster 的 apt 1.8 默认请求 60 MB **未压缩**索引并流水线化，这条网络路径会掐断它
  （`Connection failed`）。`Acquire::GzipIndexes "true"` 是必需的，不是调优。
- **https 不可用**：`debian:10` 里没有可用的 CA 包，apt 只能用 `http://`，装完 `ca-certificates` 也一样。
- **AppImage 与模拟执行**：type-2 runtime 的 `EI_ABIVERSION` 是 "AI"，qemu/Rosetta 下直接拒；
  Apple Silicon 上 `--platform linux/arm64` 是原生跑，所以本机能验 AppImage，x86 镜像里不能。
- **容器里 `pkill`/`pgrep` 不存在**（buster 精简版），扫 `/proc/*/cmdline`；写 kill 环时记得把自己的
  命令行排除掉，否则自杀。
- **`make-kit.sh` 拒绝打包 macOS 后端**：示例仓库的 `bin/evobuddy-ext-workbench-example` 是 Mach-O，
  拿去麒麟一定 `cannot execute`。Linux 后端必须来自第 4 步那个容器。

## 平台缺口（已在 `9df6f21` 之后收口，别照抄旧结论）

上面那套命令重打出来的 kit 就是**合并 #46/#47 之后**的版本：Linux 的工作台面板在
`preview_defaults_to_webview() && preview_linux::x11_display()` 为真时挂 `gtk::Socket`，由内嵌的
WebKitGTK helper 收养，helper 接受 2.28 及以上（2.28 是麒麟下限，麒麟桌面的 2.38.6 现在会被接受）。
`EB_PREVIEW=native` 或纯 Wayland 会话仍走提示文字，不出宿主。

`EB_PLUGIN_FLOW` 的第九步（`9-workbench`）就是这条路径的自动点验：它点侧栏里插件自己那一行，
断言 stack 子页变成 `workbench:<id>`，并打印 `host_expected=` 与 `helper_children=`（XEmbed helper
是否作为宿主的子进程在跑）。麒麟桌面 V10 SP1 容器里两版（树/AppImage）都是
`route=workbench:hello-workbench … helper_children=1` + `assertions passed (9 steps)`。
**采集上的坑**：kit 自带的流程截图走 GTK 侧快照，拍不到外来 XEmbed 子窗口的像素——要证明"页面画出来了"
得用 `import -window root` 这类 X11 根窗口抓取（见 `evidence/kylin-x11-frame-workbench.png`）。

两条历史结论要带着这个前提读：

- 早先那句「Linux 上插件页面停在 `route=unbuilt`，因为没有页面宿主」——**归因是错的**。
  `EB_PLUGIN_FLOW` 前八步走的是「插件」管理页，而那一页本来就画在 `unbuilt` 占位面板里
  （`shell.rs:2154`），所以 `route=unbuilt` 只是 stack 子页名字，证明不了页面有没有宿主。
  要验页面得点侧栏里插件自己的那一行，看是否出现 `workbench:<id>`。
- 同一步看到的 `Dead("plugin closed stdout")` 也不是插件自己退出，而是 §2 的 C1：
  `PR_SET_PDEATHSIG` 绑在发起 `clone()` 的短命启动线程上。`cce37b8` 起所有 fork 走长命
  `evobuddy-spawner` 线程，`9df6f21` 的麒麟桌面腿里 warm 之后是 `Ready` 且子进程持续存活。

详见 `kit-README.md` 的"已知缺口"与 `docs/plugin-protocol.md` §6。
