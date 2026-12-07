# architect (lean)

The small architect the FastTrackStudios Rust style guide is built on.

| Crate | What it is |
|---|---|
| `architect` | `#[architect::service]` (a service as a native trait, with a generated fake and a `Traced` wrapper), `#[derive(Deps)]`, `#[architect::processor]` (a controller/processor pair), and `architect::rt` (the real-time crossings, `give_back`, meters, `assert_no_alloc`) |
| `architect-macros` | the macros behind it |
| `architect-surface` | what an app can be asked to do, as data: `Surface` (named ops with schemas and effects, one `call`, undo grouping, subscriptions) and typed `Fault`s. `#[architect::service(surface)]` (feature `surface`) makes one from any service trait |
| `architect-mcp` | an MCP server for any surface: generic tools (`actions`, `describe`, `run`, `batch`, `watch`, `tools`, `script`), one tool per op in tool sets, resources for reads, prompts, faults as structured content; stdio and streamable HTTP |
| `architect-luau` | Luau scripts over any surface (mlua): a table per module, faults as Lua errors with their line, sandboxed, step/memory/time budgets, cancel, one undo step a run |
| `architect-process-view` | another program's GPU frames in an app's pane, without a UI: the wire, the socket, shared memory, `IOSurface`s and dma-bufs, the app's sessions and per-device frame importer (`host`), and the program's frame ring for any wgpu renderer (`guest-frames`) |
| `layout` | `cargo xtask layout`: crate kinds, allowed edges, folders, re-exports, conformance suites, and how much each edit recompiles (with an optional cap per implementation); `layout::check_all` for an xtask that adds rules of its own |

Depend on it by tag:

```toml
architect = { git = "https://github.com/FastTrackStudios/architect", tag = "lean-0.1.1" }
layout    = { git = "https://github.com/FastTrackStudios/architect", tag = "lean-0.1.1" }
```

This branch is the source of truth for these crates. The guide that explains them, and a
copy of them, is `Codys-Wright/rust-best-practices` (`architect/`, `tools/layout/`).

```sh
cargo test --workspace --all-features
```
