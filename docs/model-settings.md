# Native model settings

EvoBuddy Settings has a sidebar with General / Models / Built-in plugins / Agent
presets / About. **Models** keeps only model-related settings; everything ACP
lives on **Agent presets**.

### Agent presets → ACP agents

The agent list is a data table (`crates/eb/data/agents.json`) plus
`~/.evobuddy/agents.d/*.json`, so adding an agent needs no host upgrade.
Settings shows one row per entry — label, description, resolved command,
installed state, `hint` and where the entry came from.

Each entry resolves its own candidates in order: an absolute or `~`-prefixed
path is taken as written, a bare name is looked up on `PATH` (never in the task
workspace). Saving writes `~/.evobuddy/acp.json`; the host reads it at startup
(or `EVOBUDDY_ACP_AGENT=<id>` overrides it).

There are no per-agent environment variables any more — to point an entry
somewhere else, override it in `agents.d` under the same id:

```sh
mkdir -p ~/.evobuddy/agents.d
cat > ~/.evobuddy/agents.d/opencode.json <<'EOF'
{ "id": "opencode", "label": "opencode", "description": "local build",
  "commands": ["/opt/opencode/bin/opencode"], "args": ["acp"],
  "source": { "kind": "user" } }
EOF
```

EvoBuddy never downloads, installs or upgrades an agent: an entry that does not
resolve shows as "not found" together with its `hint`.

The **Custom ACP agent** form at the bottom of the page (Executable, Arguments,
Display name) writes the reserved `custom` slot to `~/.evobuddy/acp.json`
(`custom.command` / `custom.args` / `custom.name`) and selects it with
**Save & Use**. The custom slot only checks that the executable is a file; other
members of `acp.json` are preserved, and a corrupt custom block falls back to
the default slot without clearing the file. See `docs/acp-agent.md` → 自定义 ACP
槽.

**Rescan this machine** (top of the ACP list) re-runs the local scan and redraws
the table in place. The scan is pure `stat` — no process is spawned, nothing is
downloaded, nothing is written — and it looks wider than `PATH` (nvm, fnm,
Homebrew, cargo, bun, pnpm, volta), so an agent that a launcher-launched app
cannot resolve still shows up as `not on PATH` with its real path.

The ACP list is **one table**: every manifest entry — routable agents and
second-tier `candidates` alike — with an `Installed` column (is any part of it on
disk, per the scan) and an `ACP support` column (can EvoBuddy actually start it).
A row gets a radio only when both are `yes`; otherwise the `Select` column says
why (`not installed` / `no ACP entry point`, plus ` · current default` on the row
that is the current default). Rows sort selectable first, then on-disk-without-ACP,
then absent. A candidate whose ACP entry point fully resolves is promoted into
the routable agents, so installing an adapter is all it takes to make it
selectable — EvoBuddy never installs one for you. See `docs/acp-agent.md` →
本机扫描 for the directory list and the measured result on this machine.

### Custom Model

For the dsh path:

- provider id (`AIMUX_PROVIDER`)
- model id (`AIMUX_MODEL`)
- write-only API key, stored under `~/.evobuddy/credentials.json` with mode 0600
- current active provider/model

`Save & Apply` writes `~/.evobuddy/models.json`, mirrors the values into the
process environment, and stops the live dsh bridge. The next turn restarts the
bridge with the new env, so the selected model is used without restarting the
whole app.

The composer model menu is generated from the saved model
(`Auto` + configured model id). Changing the model requires the app to rebuild
that menu, so the selector text refreshes on the next app start; the dsh turn
itself uses the saved env immediately.

Settings has a sidebar with General / Models / Built-in plugins / Agent presets /
About. Models is a grouped list: Default route (dsh / Custom Model), Provider
keys, and Custom Model. Agent presets holds the ACP side: Default route (ACP
agent), the ACP agents list, and the Experts & skills note — no tabs, so the
current default and every option stay visible in one scroll.

![Settings Models](/tmp/settings-group.png)

The host now mounts an `AgentRouter` as its single answer source. Every new turn
resolves the current route, so switching ACP / dsh / custom model does not restart
EvoBuddy. A running turn keeps its old source and finishes; the next message uses
the new route.

Settings' Default route is global, and split across the two pages: the model
side (dsh / Custom Model) on Models, the ACP side on Agent presets — both write
the same default. Only Agent presets shows a `Current:` line (it refreshes from
the router every second); Models shows just its two chips, and the active chip
follows the router, so a click on either page restyles the chips on both.
The composer model menu also offers:

- `Default` — follow the current global route
- one `ACP · <label>` row per manifest entry
- `dsh`
- `Custom Model`

Selecting one writes `Task.agent_route`, so that conversation keeps its own route
across sends and restarts while other conversations keep the global default.

When an existing conversation switches routes (or a task without an override
follows a changed global default), EvoBuddy injects a bounded plain-text
transcript of the prior visible turns into the next prompt. ACP cannot export its
session, so this is a best-effort context migration: text and tool names are
preserved, but the old agent's internal session, token cache, and exact tool
state are not.

### Custom Model

The custom route takes a display name, an OpenAI-compatible Base URL, model id,
and write-only API key. It posts to `<base>/chat/completions` through `curl`
(one non-streaming request per turn). The base URL is expected to carry its own
version segment (`.../v1`, `.../api/paas/v4`): nothing is inserted for it, and a
base that already spells out `/chat/completions` is accepted as is.

**Picking a model.** The model id is a combo with an entry. **Load models**
reads `GET {base}/models` and fills the dropdown with the ids the endpoint lists,
in server order and deduplicated; an id the endpoint does not advertise can still
be typed. An empty model field is filled with the first listed id; a field the
user already filled is left alone. Listing and testing use the effective key —
the key field when it is non-blank, otherwise the stored key, exactly what
`router::set_custom` would save (`router::custom_key()`).

**Save & Use tests first.** It sends one `chat/completions` request (`ping`,
`stream: false`) with the chosen model and the effective key, and only a passing
test reaches `router::set_custom`. A failure reports
`Test failed: <reason> — not saved.` and writes neither `~/.evobuddy/router.json`
nor `~/.evobuddy/credentials.json`. A test passes only on a 2xx status whose body
— one JSON object, or the SSE `data:` payloads of a server that streams anyway —
carries non-empty `choices` and no `error.message` anywhere, so a gateway that
answers HTTP 200 with an error payload fails. Both calls run off the GTK thread,
so the window keeps painting while curl runs.

**Credential hygiene.** The `Authorization` header is fed to curl on stdin
(`-H @-`), so the key never appears in argv or the process list. The streaming
turn path still passes that header on argv.

## Why not mount the dsh Models plugin directly?

`@deepseek-ai/dsh-client-ui-settings-models` is a **dsh Web client plugin**:
it is React, injects `@deepseek-ai/dsh-client-ui-settings`,
`@deepseek-ai/dsh-client-locale`, and `@deepseek-ai/dsh-api-remotes`, and renders
through dsh's `settings.models.*` slots. EvoBuddy is a Rust/GTK application with
no dsh Web client runtime or slot registry, so the package cannot be mounted
as-is.

A future integration could either:

1. embed the dsh Web client and this plugin in a WebKit view, or
2. call dsh's `settings`/`credentials` remotes from a native adapter.

The Models page now exposes **Open dsh Models**, which opens the real dsh Web
client (and therefore the real `ui-settings-models` plugin) in EvoBuddy's WKWebView
host on macOS, or in the system browser elsewhere. It uses
`EVOBUDDY_DSH_WEB_URL` and defaults to `http://127.0.0.1:3080`; the dsh web host
must already be running.

The current section is the native equivalent, not a reimplementation of the
full provider catalog editor (model lists, reasoning levels, OAuth accounts,
and custom pi-ai routes remain in the dsh Web Models page).
