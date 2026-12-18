# Windows 冒烟与本地验收（MSYS2 UCRT64）

`smoke.sh` 在 MSYS2 UCRT64 shell 里构建 `evobuddy`（MinGW-w64 / `x86_64-pc-windows-gnu`），
把 `WebView2Loader.dll` 放到二进制旁边，然后以 `EB_SELFTEST=1 EB_ASSERT=1` 跑几何自检并
grep 断言 harness 真的挂上了。`.github/workflows/check.yml` 的 `windows-smoke` job 调用的
就是它，所以本机跑与 CI 跑是同一条路径。

发行打包（release + DLL 集合 + zip）是 `.github/scripts/build-windows.sh`，两者不要混用：
`smoke.sh` 不做 bundle，也不写 zip。

## 本机准备

```sh
# MSYS2（https://www.msys2.org/）里装三样，和 CI 完全一致
pacman -S --needed mingw-w64-ucrt-x86_64-gcc mingw-w64-ucrt-x86_64-gtk3 mingw-w64-ucrt-x86_64-pkg-config

# rustup 侧：MSYS2 的 GTK 是 MinGW-w64，只能用 gnu 目标链接
rustup target add x86_64-pc-windows-gnu
```

仓库没有 `.gitattributes`，Git for Windows 默认 `core.autocrlf=true` 会把脚本检出成 CRLF，
bash 会在第一行就退出。检出后先确认：

```sh
git config core.autocrlf false && git checkout -f -- .   # 或手工把 packaging/windows/*.sh 转成 LF
```

## 跑

在 **MSYS2 UCRT64** shell 里（不是 PowerShell，GTK 的 DLL 在 `/ucrt64/bin`）：

```sh
bash packaging/windows/smoke.sh                    # debug 构建
EB_PROFILE=release bash packaging/windows/smoke.sh  # 发行构建，issue #54 步骤 4 要的是这个
```

日志默认写到 `dist/evobuddy-windows-selftest.log`（`dist/` 已被 gitignore），可用
`EB_SMOKE_LOG` 改；超时默认 600 秒，可用 `EB_SMOKE_TIMEOUT` 改。

成功的判据是三行都在日志里，且退出码为 0：

```
css: parsed <n> bytes
selftest: window <w>x<h> (want 1440x868)
selftest: assertions passed
```

## 已知限制（不要当成已验收）

- **gnu 目标在本仓库从未完成过链接**（`docs/codemirror-preview-design.md` 文首「实现与本文的
  偏差」），`.github/scripts/build-windows.sh` 也从未被跑过。首次 CI / 本机运行即是证据。
- 产物**不自包含**：GSettings schema、immodules、gdk-pixbuf loader cache、图标主题、字体都
  仍来自 MSYS2 安装（ui-spec §10-24）。没装 MSYS2 的机器起不来。
- `WebView2Loader.dll` 是 `webview2-com-sys` 自带的**加载器**，不是 Evergreen Runtime；预览
  要真跑还需要机器上装了 WebView2 Runtime。
- Windows 7/8.1 未验证且文档自相矛盾（ui-spec §10-23）；UCRT64 目标是 Win10+。
- CI 的 `windows-smoke` 不跑 `cargo test --workspace`（工作区测试未在 Windows 上验证过，
  Linux 的 `test` job 仍然全量跑）。

人工交互验收（焦点/选区/复制/滚动/收起重开/原生回退）见 `docs/step4-acceptance.md`。
