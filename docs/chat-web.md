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
`--params.model`. The [browser smoke test](#development) exercises this flow without credentials.

Refresh reconnects to the active workbench; after restarting the host, use **Switch session** to
reopen saved history. Stop the host with Ctrl+C **in the terminal**.

`mf run runner --chat` alone keeps the terminal surface; `--web` replaces it for that launch. Only run trusted Flow definitions. The server binds exclusively to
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
| Cancel the active turn | Ctrl+C or the stop button |

The host, not the browser poller, releases queued inputs after a **committed success**. On a stop,
unclaimed input goes back to the editor. Retry runs a fresh turn; **Save reply** only retries
storage of a retained terminal result. A partial stream is never a save candidate. A revision
check rejects stale commands, and a rejected submission does not clear the editor. Drafts are
window-local; only committed chat history is durable. While an input method composes, its keys stay with the
IME: Enter accepts a candidate instead of inserting a line break. Use one browser tab per host.

The browser shows the latest 40 transcript records and clips long display bodies at 16 KiB; this
does not truncate SQLite history or model context. Assistant replies use Ely's Markdown renderer
for both live and saved text; user input and tool output stay literal. Only absolute HTTP(S) links
open, in a separate tab. If a Flow exports the optional `answer` stream, direct sends, retries and
queued follow-ups show a best-effort preview as fragments arrive. Each model call keeps its own
Markdown block until settlement, even when fragments from different calls interleave. Flows with
only `append` show their result on settlement. New fragments follow the bottom unless you scroll up to read.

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
- `crates/mf-web/` runs the workbench behind an Axum router. The loopback transport allows up to
  32 Hyper connections, each with a 60-second lifetime. `crates/mf-web-protocol/` defines the
  Serde wire contract shared with the browser; the server never links GPUI.
- `mf-tui` owns the runner backend for both surfaces: `ChatLaunch::open_host` prepares the same
  executable and parameters for the browser, so terminal and web share one chat contract.
- The browser smoke test runs the two-call loop Flow against a local provider fixture and a
  disposable database. It checks that a link from the first call remains clickable during the
  second call, queues a follow-up, and reopens the saved Markdown.

```sh
nix develop --command cargo nextest run -p mf-web -p mf-tui -p mf-cli
nix develop .#web --command scripts/build-chat-web.sh
nix develop --command cargo run --locked -p mf-cli --features development-support -- \
  compile examples/chat-loop-flow.json --output target/chat-loop --build-dir target/chat-loop-build
npm ci --prefix web/tests --ignore-scripts
npm test --prefix web/tests
```

Set `CHROMIUM_PATH` to use a particular local Chromium binary instead of the installed Chrome channel.
