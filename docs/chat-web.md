# Local web chat

The browser runs [Ely GPUI Components](https://github.com/ZacharyZhang-NY/Ely-GPUI-Components/tree/5d6efd46ec0c93b381ec7578561a1273c366025b)
as Rust/WebAssembly. `PromptInput`, `MessageBubble`, `ToolCallCard`, `CommandPalette`, the toolbar,
status bar and inspector are Ely components, not HTML copies. The HTML page only boots GPUI.
A native process owns the [embedded chat host](chat.md#embedded-conversation-host), the workflow's
parameters and the SQLite database. No provider credentials are needed to try the echo workflow.

## Run it

From the repository root:

```sh
nix develop .#web --command scripts/build-chat-web.sh
nix develop --command cargo run --locked -p mf-web -- \
  --flow examples/chat-echo-flow.json --database target/chat-web-demo.sqlite
```

Open the printed `http://127.0.0.1:<port>/` address in a current GPU-enabled browser. Type two
lines, then press **Alt+Enter**. The reply should contain `Echo:` followed by both lines. Start a
new conversation, open **Switch session** and select the first line to revisit the saved exchange.
Refresh reconnects to the active workbench; after restarting the host, use the session picker to
reopen history. Stop the host with Ctrl+C **in the terminal**.

For a provider-backed flow, pass `--flow examples/chat-flow.json` and a different database or
`--profile` for its sessions. `--inputs <file>` accepts a JSON object of workflow arguments, e.g.
`{"params.model":"your-provider-model"}`. Set `OPENAI_API_KEY` in the **host process** environment
when the provider requires it. Only run trusted Flow definitions. The server binds exclusively to
IPv4 loopback, validates the Host and Origin on chat requests and serves only the packaged assets.
It is a single local workbench, not an authenticated network service. Do not publish it through a
proxy or open the same database with a second owning CLI/TUI process.

## Behavior

| Intent | Control |
| --- | --- |
| Insert a line break | Enter in the editor |
| Submit, or queue a separate turn while running | Send button or Alt+Enter |
| Steer a supporting active Flow | Alt+S |
| Return the last unclaimed follow-up / steering input to the editor | Alt+Up / Alt+Down |
| Browse / resume editing | Esc / i |
| Commands / new chat / saved sessions | Ctrl+P / Ctrl+N / Ctrl+S, or toolbar buttons |
| Read execution facts | Ctrl+E or the execution button |
| Cancel the active turn | Ctrl+C or the stop button |

The host, not the browser poller, releases queued inputs after a **committed success**. On a stop,
unclaimed input goes back to the editor. Retry runs a fresh turn; **Save reply** only retries
storage of a retained terminal result. A partial stream is never a save candidate. A revision
check rejects stale commands, and a rejected submission does not clear the editor. Drafts are
window-local; only committed chat history is durable. Use one browser tab per host.

The browser shows the latest 40 transcript records and clips long display bodies at 16 KiB; this
does not truncate SQLite history or model context. Live previews are best effort, and queued
successors show their authoritative result on settlement. The inspector shows the real workflow,
turn, timing, queues and reported model names, not a simulated execution graph. Executable runners,
node telemetry, model discovery/switching, attachments and voice input are not part of this surface.

## Development

- `web/` is a separate Cargo workspace with its own lockfile. Ely, GPUI, fonts and icons stay out
  of native CLI and generated runners. The web shell supplies the wasm target and matching
  `wasm-bindgen` CLI. `scripts/build-chat-web.sh --debug` trades download size for faster rebuilds.
  Built assets are local development outputs under `target/chat-web/`, not CLI release artifacts.
- `crates/mf-web/` hosts the Flow. `crates/mf-web-protocol/` is the Serde wire contract shared
  with the browser; it has no database, file execution or provider API.
- The browser smoke test uses a disposable database and Chrome. It starts the host, drives the
  actual canvas, switches sessions and reloads. It does not mock the renderer or the chat API.

```sh
nix develop --command cargo nextest run -p mf-web
nix develop .#web --command scripts/build-chat-web.sh
nix develop --command cargo build --locked -p mf-web
npm ci --prefix web/tests --ignore-scripts
npm test --prefix web/tests
```

Set `CHROMIUM_PATH` to use a particular local Chromium binary instead of the installed Chrome channel.
