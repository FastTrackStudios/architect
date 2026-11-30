# architect (lean)

The small architect the FastTrackStudios Rust style guide is built on.

| Crate | What it is |
|---|---|
| `architect` | `#[architect::service]` (a service as a native trait, with a generated fake and a `Traced` wrapper), `#[derive(Deps)]`, `#[architect::processor]` (a controller/processor pair), and `architect::rt` (the real-time crossings, meters, `assert_no_alloc`) |
| `architect-macros` | the macros behind it |
| `layout` | `cargo xtask layout`: crate kinds, allowed edges, folders, re-exports, and how much each edit recompiles |

Depend on it by tag:

```toml
architect = { git = "https://github.com/FastTrackStudios/architect", tag = "lean-0.1.0" }
layout    = { git = "https://github.com/FastTrackStudios/architect", tag = "lean-0.1.0" }
```

This branch is the source of truth for these crates. The guide that explains them, and a
copy of them, is `Codys-Wright/rust-best-practices` (`architect/`, `tools/layout/`).

```sh
cargo test --workspace --all-features
```
