# architect (lean)

The small architect the FastTrackStudios Rust style guide is built on.

| Crate | What it is |
|---|---|
| `architect` | `#[architect::service]` (a service as a native trait, with a generated fake and a `Traced` wrapper), `#[derive(Deps)]`, `#[architect::processor]` (a controller/processor pair), and `architect::rt` (the real-time crossings, `give_back`, meters, `assert_no_alloc`) |
| `architect-macros` | the macros behind it |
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
