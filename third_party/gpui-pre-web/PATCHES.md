# Vendored `gpui-pre-web`

`third_party/gpui-pre-web` is the `gpui-pre-web` 0.3.8 registry package with one
input fix. `Cargo.toml` patches the crate to this copy so the chat workbench runs
it in the browser; the package name, version and dependency set are unchanged, so
`Cargo.lock` only drops the registry source for that entry.

## Keep IME composition keys out of the app

`register_key_down` dispatched every key to the application before checking
`isComposing`. While an IME composes, Enter accepts a candidate and the arrow
keys move inside the preedit; the workbench received those as its own keystrokes,
so accepting a candidate also inserted a line break or submitted the prompt. The
composition handlers already own the preedit text, so a key pressed during
composition is now consumed with `preventDefault()` instead of reaching the
application.

Remove this copy once upstream `gpui-pre-web` carries the same guard: delete the
directory, the `[patch.crates-io]` entry in the root `Cargo.toml`, and the
`./third_party` entry in the `flake.nix` source fileset.
