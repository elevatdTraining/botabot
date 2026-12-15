# Botabot

A native desktop app (Rust + [GPUI](https://gpui.rs)) for running and supervising a
fleet of Claude agents side by side: start sessions, watch their transcripts and tool
calls, answer permission prompts, interrupt, stop, and resume them later.

Each session can run on one of three backends:

| Backend | How it runs | Permission prompts |
| --- | --- | --- |
| **Claude Code CLI** | Spawns `claude -p --input-format stream-json --output-format stream-json --permission-prompt-tool stdio` and speaks the SDK control protocol directly | Routed to the UI (`can_use_tool`) |
| **Agent SDK** | Spawns `sidecar/sdk-bridge.mjs`, which runs `@anthropic-ai/claude-agent-sdk`'s `query()` with a `canUseTool` callback | Routed to the UI |
| **kagent (A2A)** | Talks A2A JSON-RPC (`message/stream` over SSE) to an Agent hosted by [kagent](https://kagent.dev) in Kubernetes | Handled by kagent |

## Architecture

```
            ┌────────────────────────── GPUI (main thread) ───────────────────────────┐
            │ Fleet view ── sidebar, composer, permission cards, transcript           │
            │   └─ Entity<Session> × N  (status, transcript, pending approvals, cost) │
            └───────────────▲─────────────────────────────────────────┬───────────────┘
                 SessionEvent (async-channel)              SessionCommand (async-channel)
            ┌───────────────┴─────────────────────────────────────────▼───────────────┐
            │ backend::spawn(SessionConfig)                                            │
            │   stream_json.rs ── claude CLI   ─┐ same NDJSON + control_request       │
            │                  └─ node sdk-bridge┘ protocol, one translator           │
            │   kagent.rs     ── HTTP A2A client (ureq, SSE), contextId = resume id   │
            └──────────────────────────────────────────────────────────────────────────┘
```

* `src/backend/` turns each transport into the same `SessionEvent` stream
  (`AssistantText`, `ToolUse`, `ToolResult`, `PermissionRequest`, `TurnFinished`, …), so the UI never
  branches on backend. Adding a backend means one new file.
* Blocking I/O lives on plain threads; events reach GPUI through `async-channel` and
  `cx.spawn`.
* The fleet (configs plus resumable session ids or kagent contextIds) is saved to
  `fleet.json` in Botabot's config folder (override with `BOTABOT_FLEET_FILE`). The folder is
  `~/Library/Application Support/botabot/` on macOS, `~/.config/botabot/` on Linux and
  `%APPDATA%\botabot\` on Windows. Restored sessions
  start stopped, and **Resume** continues the same conversation.
* **Resuming Claude Code sessions:** Claude Code (both the CLI and the Agent SDK) saves each
  conversation as `~/.claude/projects/<cwd with non-alphanumerics → '-'>/<session-id>.jsonl`
  (or under `$CLAUDE_CONFIG_DIR`). It doesn't use `<cwd>/.claude`; that folder holds project
  settings. The new-session form lists the past sessions for the chosen folder (title,
  last prompt, age, branch) and resumes one with `--resume <id>`. `src/history.rs` also
  replays the saved transcript into the UI, so you see the earlier conversation.
* **Browse…** opens the native folder picker (XDG desktop portal on Linux, NSOpenPanel on
  macOS, the shell dialog on Windows).
* `src/text_input.rs` is GPUI's input example, extended with submit, Tab focus, and
  horizontal scrolling.

## Running

```sh
nix develop                 # toolchain + native libs + node
(cd sidecar && npm ci)      # only needed for the Agent SDK backend
cargo run
```

or just `nix run`.

**macOS:** the build compiles GPUI's Metal shaders with Xcode's `metal` tool, which Xcode 26 ships as a
separate download: `xcodebuild -downloadComponent MetalToolchain`. Until that's installed, add
`--features runtime-shaders` to any cargo command. To run it as a real app with its icon in the Dock:

```sh
cargo build --release --features runtime-shaders
scripts/macos-bundle.sh target/release/botabot dist && scripts/macos-sign.sh dist/Botabot.app
open dist/Botabot.app
```

Keys (⌘ on macOS, Ctrl elsewhere; the full list is in Settings, ⌘/Ctrl-/):

| Keys | Does |
| --- | --- |
| **⌘/Ctrl-N** | New session |
| **Alt-↑ / Alt-↓** | Previous / next session |
| **⌘/Ctrl-1 to 8** | Jump to that conversation in the sidebar |
| **⌘/Ctrl-9** | Jump to the last conversation |
| **⌘/Ctrl-I** | Show or hide the conversation's Info |
| **⌘/Ctrl-D** | Star or unstar the conversation |
| **⌘/Ctrl-.** | Interrupt the running turn |
| **Enter** / **Shift-Enter** | Send / new line |
| **⌘/Ctrl-,** | Settings |
| **⌘/Ctrl-/** | Keyboard shortcuts |
| **⌘/Ctrl-Q** | Quit |

Holding ⌘ (or Ctrl, after a short pause) shows the numbers 1 to 9 beside the sidebar rows.
**Tab** moves to the next field.

### Conversations and Info

Conversations on the kagent backend get a short name from Haiku after the first
exchange. **Rename** (in the Info pane) sets your own name, and **Name These for Me** names
the ones that have none. **+ New conversation** is at the bottom of the sidebar.
A ☆ on a sidebar row (shown on hover), **Star** in the header, or ⌘/Ctrl-D stars a
conversation: it moves to a **Starred** section at the top of the sidebar (⌘1–9 follow that
order). Stars are kept in `meter`, so they follow you to your other devices. Read-only views
of another agent's work can't be starred.

The Info pane (ⓘ in the header, or ⌘/Ctrl-I) shows, for the conversation you are in:
usage (models, calls, tokens and an estimated cost, not a bill), what the agents did, how
many calls waited for your OK and what you decided, which accounts were used, and what
protected the conversation. Usage comes from the `meter` service and names from `namer`;
both are described in `docs/wiki/Architecture.md`.

The icon is `assets/icon.svg`. After editing it, run `scripts/make-icons.sh` to regenerate the
`.icns` and `.ico` files, and commit them.

### Charts

When an agent shows a chart (`show_chart`), the app draws it itself in the transcript:
line, area, bar, candlestick and pie, with a y axis and tooltips. Both `assistant`
and `coder` can show charts. The data lives in the tool call, so a chart is still there when
you reopen the conversation. A chart the app can't draw shows "This chart couldn't be drawn",
with a toggle that shows its values as a table.

The `coder` makes charts from computed or large data. It passes them to the assistant as a
chart reference (a conversation id and a call id, never the numbers), and the assistant shows
the reference. The app loads a reference only from one of the conversation's own coder
conversations, with your own sign-in, and checks the chart again; anything else shows "This
chart couldn't be loaded". The tool and its limits are in
[`connectors/charts/README.md`](connectors/charts/README.md).

To see every chart type without a cluster, start the app with `BOTABOT_CHART_DEMO=1`. It adds
a read-only "Chart demo" conversation with made-up data; it isn't saved.

### kagent

```sh
kubectl -n kagent port-forward svc/kagent-controller 8083
```

Then create a session with backend *kagent*, URL `http://127.0.0.1:8083`, and agent
`kagent/k8s-agent` (namespace/name). Botabot speaks A2A 1.0 to kagent 1.x, and falls back to 0.x paths.

**Conversations.** A conversation can hold several agents, each its own kagent session, shown as
one transcript. Pick several agents in New Session, or use **+ Add agent** (or `/add ns/name`) in a
conversation. Click an agent's chip, or start a message with `@coder`, to choose who you're talking
to.

**Slash commands** expand into a prompt for the agent that has them: type `/` to see them.
Built in: `/clone <org>/<repo>` and `/status` for `coder`, and `/kubectx <namespace>` for
`k8s-helper`. Add your own per agent in `commands.json` in Botabot's config folder:

```json
{ "kagent/coder": [ { "name": "review", "usage": "<pr url>",
    "description": "Review a pull request",
    "prompt": "Review {args}: correctness first, then tests." } ] }
```

**Schedules** (sidebar) send an agent the same prompt on a cron schedule, through kagent's
scheduled runs. Each run is a new session you own; open it from the schedule's runs. `/schedule
<prompt>` in a conversation starts one for the agent you're talking to.

For a gateway-protected setup with **Entra ID sign-in** (agentgateway in front of kagent on kind,
Entra apps via OpenTofu), see [`lab/README.md`](lab/README.md). When
`auth.json` exists in Botabot's config folder, the sidebar shows **Sign in with Entra ID**, and kagent
requests carry a token for that agent's API scope. `BOTABOT_KAGENT_TOKEN` still overrides it.

### Environment overrides

| Variable | Purpose |
| --- | --- |
| `BOTABOT_CLAUDE_BIN` | Path to the `claude` executable |
| `BOTABOT_NODE` / `BOTABOT_SDK_BRIDGE` | Node binary / bridge script for the SDK backend |
| `BOTABOT_KAGENT_TOKEN` | Bearer token for kagent |
| `BOTABOT_FLEET_FILE` | Where the fleet is persisted |
| `RUST_LOG=debug` | Also logs CLI stderr |

## Signed release builds

GitHub Actions builds portable, signed zips on every `v*` tag: a notarized `Botabot.app` for Apple
Silicon, and a signed `botabot.exe` for Windows (no installer, no admin). CI runs the tests on macOS and
Windows for every push and PR. Setup for the signing secrets: [docs/release-signing.md](docs/release-signing.md).

## Nix builds and cross-compiling

| Output | Built on | Notes |
| --- | --- | --- |
| `packages.x86_64-linux.default` | Linux | Wrapped binary with Vulkan/Wayland/X11 libs on `LD_LIBRARY_PATH`, bundled Node, and the SDK sidecar |
| `packages.aarch64-linux.default` | Linux arm64 (or a remote builder) | Same |
| `packages.x86_64-linux.windows` | **Linux → Windows** (mingw-w64) | `botabot.exe` plus `sidecar/` sources (`npm ci` there for the SDK backend) |
| `packages.aarch64-darwin.default` | **macOS** (Apple Silicon), or a darwin remote builder | `bin/botabot` + `Applications/Botabot.app`, built with `--features runtime-shaders` |

```sh
nix build            # native
nix build .#windows  # cross: result/bin/botabot.exe
```

**Non-NixOS Linux (e.g. Arch/CachyOS with NVIDIA):** the Nix-built binary uses Nix's Vulkan
loader, which can't load the distro's GPU driver (`Unable to init GPU context:
NoSupportedDeviceFound`). Either run it through nixGL:

```sh
nix run --impure github:nix-community/nixGL#nixVulkanNvidia -- ./result/bin/botabot   # NVIDIA
nix run --impure github:nix-community/nixGL#nixVulkanIntel  -- ./result/bin/botabot   # Mesa
```

or just `cargo build --release` against your system libraries. On NixOS it works as-is.

**Windows status:** the mingw cross-build below predates the move to `gpui-pre` (now 0.3.16, for gpui-component) and may need
rework, since gpui-pre moved Windows support into `gpui-pre-windows`. Release `.exe`s are built natively on
GitHub's Windows runners instead. Under gpui 0.2, the cross-built `.exe` linked and started. Under Wine it creates a D3D11.1
device, then stops at "Error creating DirectWriteTextSystem", a Wine DirectWrite limitation.
It hasn't been run on real Windows yet.

Why macOS isn't cross-compiled from Linux: GPUI links Apple frameworks (Metal, AppKit,
CoreText), and nixpkgs doesn't support Linux → Darwin cross. The flake still builds the
Mac app on any Apple Silicon Mac or [nix-darwin linux-builder / remote builder](https://nixos.org/manual/nix/stable/advanced-topics/distributed-builds)
setup, and uses GPUI's `runtime_shaders` feature so it doesn't need Xcode's `metal` compiler.
Intel Macs aren't covered because nixpkgs 26.11 dropped `x86_64-darwin`.

Why the Windows release is built natively: gpui-pre's `gpui-pre-windows` precompiles its HLSL
shaders in its build script on a Windows host, and the library expects those precompiled bytes in
release builds. The old cross-build trick (turning on `debug-assertions` for gpui so shaders compile
at runtime) breaks that pairing under gpui-pre, so it was removed.

## Known gaps / next steps

* Transcript text isn't selectable yet (code blocks have a copy button).
* Assistant text appears per content block. Streaming deltas
  (`--include-partial-messages`) would make it feel live.
* "Allow always" (send `permission_suggestions` back as `updatedPermissions`), a model
  switcher (`set_model` control request), and worktree-per-session would make fleets
  safer and easier to run.
* kagent human-in-the-loop (`input-required` tasks) is shown but can't be answered from
  the UI yet.
