# Local web chat

The browser runs [Ely GPUI Components](https://github.com/ZacharyZhang-NY/Ely-GPUI-Components/tree/5d6efd46ec0c93b381ec7578561a1273c366025b)
as Rust/WebAssembly. `PromptInput`, `MessageBubble`, `ToolCallCard`, `CommandPalette`, the toolbar and
status bar are Ely components, not HTML copies. The HTML page only boots GPUI.
A native process owns the [embedded chat host](chat.md#embedded-conversation-host), the workflow's
parameters and the SQLite database. Provider credentials stay in the native process.

## Run it

`--web` is a launch mode of the executable chat: it reads the same runner, `--chat-db`,
`--chat-profile` and `--node.port` arguments as the terminal surface. From the repository root:

```sh
nix develop .#web --command scripts/build-chat-web.sh
nix develop --command cargo run --locked -p mf-cli --features development-support -- \
  compile examples/chat-title-flow.json --output target/chat-title --build-dir target/chat-title-build
# Set OPENAI_API_KEY in the host environment if your provider requires it.
./target/debug/mf run ./target/chat-title --chat --web --chat-db ./target/chat-title.sqlite \
  --params.model your-provider-model
```

The browser assets resolve relative to the `mf` executable (`share/miniflow/chat-web` beside its
`bin` directory), never from the caller's working directory. `scripts/build-chat-web.sh` writes
them to `target/share/miniflow/chat-web` for `target/debug/mf`; an installed `mf` without packaged
assets reports that the surface needs them. Release archives do not include the browser bundle yet.

Open the printed `http://127.0.0.1:<port>/` address in a current GPU-enabled browser. Ask for a
Markdown list and press **Alt+Enter**. With a streaming provider, the list takes shape before the
turn finishes. To use a different OpenAI-compatible endpoint, pass `--params.base_url` alongside
`--params.model`. The [browser smoke test](#development) exercises chat without credentials.

Refresh reconnects to the active workbench; after restarting the host, use **Switch session** to
reopen saved history. Stop the host with Ctrl+C **in the terminal**.

`mf run runner --chat` alone keeps the terminal surface; `--web` mounts the browser workbench on the
unified `mf-cli` chat server (`/api/v1/*` REST + WebSocket push). By default `--web` binds
exclusively to IPv4 loopback without a bearer token and enforces exact `Host` and same-`Origin`
validation to block DNS rebinding and cross-site requests. Combine `--chat --serve --web` with
`--listen` and `--token` / `--generate-token` to share the same server with both browsers and
remote `mf attach` terminal clients. Only run trusted Flow definitions, and do not open the same
SQLite database with a second owning CLI process.

## Behavior

| Intent | Control |
| --- | --- |
| Insert a line break | Enter in the editor |
| Submit, or queue a separate turn while running | Send button or Alt+Enter |
| Steer a supporting active Flow | Alt+S |
| Return the last unclaimed follow-up / steering input to the editor | Alt+Up / Alt+Down |
| Browse / resume editing | Esc / i |
| Select conversation text | Left-drag across messages, Markdown blocks, code blocks, or tool outputs (double-click word, triple-click block, Shift+click extend, Esc clear) |
| Copy selected conversation text | Right-click selection, or Cmd+C / Ctrl+C |
| Commands / new chat / saved sessions | Ctrl+P / Ctrl+N / Ctrl+S, or toolbar buttons |
| Browse a long transcript | Scroll up; Ctrl+P offers **Jump to the latest messages** |
| Cancel the active turn | Ctrl+C or the stop button |

The host, not the browser poller, releases queued inputs after a **committed success**. On a stop,
unclaimed input goes back to the editor. Retry runs a fresh turn; **Save reply** only retries
storage of a retained terminal result. A partial stream is never a save candidate. A revision
check rejects stale commands, and a rejected submission does not clear the editor. Drafts are
window-local; only committed chat history is durable. The IME candidate window follows the text
being composed. Enter or Space used to choose a candidate does not also insert a newline or space;
a separate Space still inserts one. Use one browser tab per host.

The browser opens at the latest reply. Stored records arrive in fixed blocks of 40; scrolling up
loads the next older block automatically, above the records being read, so the transcript can be
followed back to its first message without paging controls. A **Load earlier messages** row stands
in for a block that has not arrived yet and loads it on a press as well. While reading older
records, live polls neither reload a loaded block nor move the reader; **Latest** returns to the
live tail and reports how many records arrived meanwhile. If a block starts inside a tool
exchange, the call's card shows the result once the block holding the call is loaded; until then
the result keeps a **Tool output** card of its own. The 16 KiB display limit per body does not
truncate SQLite history or model context.

The footer at the end of a turn shows first-token latency (FTT) and output throughput: **Gen**
excludes time to first token, and **E2E** includes it. A turn with several conversation calls shows
mean FTT. Each rate divides the sum of reported output tokens by the sum of the matching time
windows, excluding tool execution time. Missing rates show as `—`; the browser never estimates
them from streamed text. The terminal and the browser read one formatter in
`crates/mf-chat/src/performance.rs`, so the text is identical on both surfaces: the native side
sends both the wide form and the form without **E2E** that a narrow column uses, and the browser
only picks the variant that fits its column. See
[usage statistics](chat.md#usage-statistics) for the underlying measurements.

Assistant replies use Ely's Markdown renderer for both live and saved text; user input and tool output stay literal. Only absolute HTTP(S) links
open, in a separate tab. Direct sends, retries and queued follow-ups show a best-effort preview
from whichever streams the Flow exports: `answer` for assistant text, `tool_call_delta` for raw
arguments and `tool_output` for the latest output snapshot. Each appears in the conversation as it
arrives; a later model call does not replace an earlier one. Live `tool_output` snapshots stay
unfolded as literal monospace text so rolling stdout and stderr tails remain visible while a command
runs, and are not a completion signal. Flows with only `append` show their result on settlement. New
fragments follow the bottom unless you scroll up to read.

This surface is the conversation only: the
workflow, turn and queue state live in the status bar, the heading and the pending strip, not in a
separate execution panel. The browser does not expose runner inspection, a model picker,
attachments or voice input.

## Development

- `web/` is the `miniflow-chat-ui` workspace member. It uses the root `Cargo.lock`. Its
  dependencies target `wasm32-unknown-unknown`, so native builds do not compile Ely or GPUI.
  The web shell supplies the wasm target and matching
  `wasm-bindgen` CLI. `scripts/build-chat-web.sh --debug` trades download size for faster rebuilds,
  and its output under `target/share/miniflow/chat-web` is a local development artifact.
- `crates/mf-web/` provides `WebAssets` and a static-asset Axum router with strict CSP (`ws:`/`wss:`
  allowed for live updates), `nosniff`, and `no-store` headers. `mf-cli` hosts the unified `/api/v1/*`
  HTTP + WebSocket API (`ChatHub`) and merges `WebAssets::router()` when `--web` is enabled.
  `crates/mf-protocol/` defines the pure Serde wire contract shared across `mf-cli`, `mf-tui`, and
  the WASM browser client; the server never links GPUI.
- Terminal (`mf run --chat` / `mf attach`) and browser (`mf run --chat --web` / `--serve --web`)
  connect to the exact same `ChatHub` server and protocol, streaming live previews over WebSocket
  via single-use `/api/v1/ws-ticket` credentials instead of polling.
- The browser smoke test drives composition and candidate selection in Chrome. It runs the coding
  Flow against a local provider fixture in a disposable workspace, copies streamed tool arguments
  and output from the live UI, checks single- and multi-call footers, and scrolls a reopened
  conversation back through several stored blocks without leaving the newest reply on screen.

```sh
nix develop --command cargo nextest run -p mf-web -p mf-tui -p mf-cli
nix develop .#web --command scripts/build-chat-web.sh
nix develop --command cargo run --locked -p mf-cli --features development-support -- \
  compile examples/chat-coding-flow.json --output target/chat-coding --build-dir target/chat-coding-build
npm ci --prefix web/tests --ignore-scripts
npm test --prefix web/tests
```

Set `CHROMIUM_PATH` to use a particular local Chromium binary instead of the installed Chrome channel.
