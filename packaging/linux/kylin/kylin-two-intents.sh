#!/bin/bash
# 麒麟真机上的两条意图，一条命令跑完并留下可回传的证据：
#   意图 1  干净、无插件的 EvoBuddy 能启动
#   意图 2  加载模拟 EvoQA 的插件（hello-workbench / 「Hello台」）：能起页面、能看到
#           后端推来的消息、能卸载
#
#   bash scripts/kylin-two-intents.sh [app-prefix]      # 默认 <kit>/app
#
# 在你自己的桌面会话里跑（不要 Xvfb）：脚本要的就是真机 UKUI + fcitx + 显卡字体这条路。
# 证据落在 <kit>/out-<时间>/，把整个目录 tar 回来即可。
set -uo pipefail
kit=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
prefix=${1:-}
if [ -z "$prefix" ]; then
  # 整包 tar.gz 里不含 app/，解出来是 evobuddy-0.7.39/；两种布局都认。
  for cand in "$kit/app" "$kit"/evobuddy-0.7.39; do
    [ -x "$cand/bin/evobuddy" ] && prefix=$cand && break
  done
  prefix=${prefix:-$kit/app}
fi
out=$kit/out-$(date +%m%d-%H%M)
mkdir -p "$out/frames"
fail() { echo "two-intents: $*" >&2; exit 1; }
[ -x "$prefix/bin/evobuddy" ] || fail "找不到宿主可执行文件：先 tar xzf $kit/evobuddy-0.7.39-linux-aarch64.tar.gz（解出 evobuddy-0.7.39/），或把树的路径当第一个参数传进来"


have() { command -v "$1" >/dev/null 2>&1; }
grab() { # grab <name>：抓 X11 根窗口，GTK 侧快照拍不到 XEmbed 子窗口，像素只能这么取
  # 麒麟上不一定有 ImageMagick，退而求其次用 xwd（x11-utils）转 PNG；两个都没有就只留宿主线上的 PNG。
  local name=$1
  if have import; then import -window root "$out/frames/$name.png" 2>/dev/null
  elif have xwd && have convert; then
    xwd -root -silent 2>/dev/null | convert xwd:- "$out/frames/$name.png" 2>/dev/null
  fi
}

leftovers() { # 任何还活着的插件后端 / preview helper（宿主已退出时应当为空）
  ps -eo pid=,command= 2>/dev/null | grep -E 'evobuddy-ext-workbench-example|eb-preview-helper' \
    | grep -v grep | cut -c1-160
}
run_flow() { # run_flow <tag> <shots-dir> [burst]
  # burst=1 才连拍 X11 根窗口：只有真正挂了页面宿主的那条腿值得拍，别的腿拍回来是桌面。
  local tag=$1 dir=$2 burst=${3:-0} rc
  mkdir -p "$dir"
  env EB_PLUGIN_FLOW="$dir" EB_ASSERT=1 "$prefix/run" >"$out/$tag-flow.log" 2>&1 &
  local host=$!
  # 等流程走到第 8 步再连拍：第 9 步的窗口只有几秒，靠固定 sleep 在真机上会错过。
  for _ in $(seq 1 120); do
    grep -q '8-rescan-back' "$out/$tag-flow.log" 2>/dev/null && break
    kill -0 "$host" 2>/dev/null || break
    sleep 0.5
  done
  if [ "$burst" = 1 ]; then
    ( for i in $(seq -w 1 12); do grab "$tag-workbench-$i"; sleep 0.4; done ) &
  fi
  wait "$host"
  rc=$?
  grep -E '^plugin: ' "$out/$tag-flow.log" | sed 's/^/  /'
  echo "  flow exit=$rc  (EB_ASSERT=1：路由没切就是 1)"
  echo "  宿主线上的 PNG（$dir/*.png）是 GTK 侧快照，工作台那块本来就可能发白；像素只看 $out/frames/。"
  return $rc
}

echo "== 环境 =="
grep -E '^(NAME|VERSION)=' /etc/os-release 2>/dev/null | tr '\n' ' '; echo
echo "  glibc          $(ldd --version 2>/dev/null | head -1)"
echo "  arch           $(uname -m)"
echo "  DISPLAY        ${DISPLAY:-<未设置>}   XDG_SESSION_TYPE=${XDG_SESSION_TYPE:-<未设置>}"
echo "  webkit2gtk     $(pkg-config --modversion webkit2gtk-4.0 2>/dev/null || pkg-config --modversion webkit2gtk-4.1 2>/dev/null || echo '没有 pkg-config 条目')"
echo "  fonts          $(find /usr/share/fonts -type f 2>/dev/null | wc -l) files"
case "${XDG_SESSION_TYPE:-}" in
  wayland) echo "  注意：纯 Wayland 会话下 XEmbed 宿主用不了，工作台面板会给提示文字而不是页面。"
           echo "        麒麟桌面若同时有 XWayland，请用 DISPLAY=:0 的 X 会话重跑一遍。" ;;
esac

echo
echo "== 意图 1：干净、无插件 =="
export HOME=$out/home-clean
rm -rf "$HOME"; mkdir -p "$HOME/.evobuddy"
unset EVOBUDDY_PLUGIN_DIRS
env EB_SELFTEST=1 EB_ASSERT=1 EB_SHOT="$out/10-clean-welcome.png" "$prefix/run" \
  >"$out/clean-selftest.log" 2>&1
echo "  selftest exit=$? : $(grep -E 'assertions (passed|FAILED)' "$out/clean-selftest.log" | tail -1)"
run_flow clean "$out/clean-flow" 0 || echo "  干净腿的九步只该在末步打印 plugin_absent=true，不该报别的断言"
echo "  plugin-state.json 存在？ $([ -e "$HOME/.evobuddy/plugin-state.json" ] && echo '是（不该）' || echo '否（预期）')"
echo "  残留：$(leftovers | wc -l | tr -d ' ') 行（预期 0）"
leftovers | grep -v grep | sed 's/^/    /'

echo
echo "== 意图 2：加载 hello-workbench =="
export HOME=$out/home-plugin
rm -rf "$HOME"; mkdir -p "$HOME/.evobuddy/plugins"
cp -r "$kit/plugins/hello-workbench" "$HOME/.evobuddy/plugins/" || fail "拷贝示例插件失败"
chmod +x "$HOME/.evobuddy/plugins/hello-workbench/bin/"* || fail "后端不可执行"
file "$HOME/.evobuddy/plugins/hello-workbench/bin/evobuddy-ext-workbench-example" | sed 's/^/  /'
run_flow plugin "$out/plugin-flow" 1
echo "  末步要看到：route=workbench:hello-workbench host_expected=true helper_children=1"
echo "  若 helper_children=0 而 route 正确：页面走的是别的宿主或被拒，看 $out/plugin-flow.log 里"
echo "    有没有 [evobuddy] …Showing the native view 这类行，那行会写明拒绝原因。"

echo
echo "== 剩下必须人手点的（脚本替不了）=="
echo "  1) 侧栏 ◆ Hello台 → 页面正文应出现「外部独立插件参考工作台」+ 六个按钮。"
echo "     截图：$out/frames/plugin-workbench-0*.png（X11 根窗口连拍，能看到 XEmbed 里的像素；"
echo "     第 07 张之后可能全黑——那是宿主已经退出，取有内容的那张就行）"
echo "  2) 触发后台推流任务 → 黑色日志区应依次出现 [event] job.progress 25/50/75/100。"
echo "     这就是「看消息」：它走的是后端 event.emit → 宿主 SSE → 页面。"
echo "  3) 预填到对话助手 → 回主对话，输入框里应带上插件塞进去的草稿。"
echo "  4) 上传 4 MiB 参数 / 回传 12 MiB 结果 → 日志区给出字节数与是否经引用送达（file-ref）。"
echo "  5) 后端发起跳转 / 发一个未知动作 → 前者跳转，后者日志里出现 plugin.action_rejected。"
echo "  6) 侧栏「插件」→ 关掉开关：Hello台 行应立刻消失、ps 里后端进程应没了；"
echo "     再打开、再点「卸载」：行消失且子进程为 0；点「重新扫描」应回到“扫描：新增 hello-workbench”。"
echo "     自动腿跑过后半串（卸载/重扫）：$out/plugin-flow/7-unload.png、$out/plugin-flow/8-rescan-back.png。"
echo "     **拨开关那一下要点验**：容器里合成点击没能翻动 gtk::Switch（macOS 上能），所以关→拒绝拉起、"
echo "     开→恢复这两步只有真机能定论。"

echo
echo "== 退出后回收 =="
pkill -f "$prefix/bin/evobuddy" 2>/dev/null || true; sleep 3
echo "  插件后端 evobuddy-ext-workbench-example：$(leftovers | grep -c workbench-example) 个（**必须是 0**）"
echo "  preview helper eb-preview-helper：$(leftovers | grep -c eb-preview-helper) 个"
echo "  helper 若残留是已知缺口（本机 2026-12-13 复现过）：宿主退出后它被 init 收养，直到 X 连接断开才走；"
echo "  它不是插件后端，别记成「插件没回收」。"
echo "  （空 = 宿主退出把插件后端和 preview helper 都带走了）"
echo
echo "回传：tar czf $(basename "$out").tar.gz -C \"$kit\" \"$(basename "$out")\"  —— 整个 $out 目录，"
echo "      含 frames/ 里的 X11 截图和各 *-flow.log。"
