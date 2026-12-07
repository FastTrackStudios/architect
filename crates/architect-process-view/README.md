# architect-process-view

Process views without a UI: a pane of an app's window drawn by another
program, its own wgpu device and its own crash domain. The program renders
each frame into memory the app's GPU reads in place, or into shared memory
the app uploads; the app forwards the pane's input and size and draws the
newest frame.

This is architect `main`'s `features/process-view` (at 7e36656) on the lean
line, where there is no UI. The design is main's
`docs/content/architecture/process-views.md`.

## What is here

| Module | What it is |
|---|---|
| `wire` | the messages (`ToGuest`, `ToHost`), byte for byte as on main |
| `view` | `Button`, `ThemeTokens`, `ViewInput`: on main, `architect-workspace`'s; here, the same variants and fields, so the encoding is identical |
| `sock` | the socket pair the messages travel on, with descriptors beside them |
| `shm` | shared memory, where the GPU can't share a frame |
| `surface` (macOS) | `IOSurface`s and the Mach-port rendezvous they travel on |
| `gpu` | sharing a texture between two processes' wgpu devices: dma-buf export/import (Linux), `IOSurface` textures (macOS), the shared-memory upload texture |
| `host` (feature `host`) | the app's side: `Session` (a program started, read, restarted with backoff, stopped), the sessions by key (`session`, `find`, `park`, `unpark`, `end`, `retire`, `reap`), and `Importer`, which a widget calls from its paint to get the newest frame as a texture of the painting window's device |
| `guest` (feature `guest-frames`) | the program's side for any renderer (a Bevy app, not only Vello): `Ring`, the frames it exports, the hello, the adapter to render on |

wgpu is 30. The macOS `IOSurface` path, dma-bufs and shared memory are
unchanged from main: the same transports, the same synchronisation (the
program waits for its GPU before saying a frame is ready, and writes only a
slot the app released), the same environment (`ARCHITECT_VIEW_FD`,
`ARCHITECT_VIEW_SURFACES`, `ARCHITECT_PROCESS_VIEW_TRANSPORT`), so programs
built against main and apps built on this crate talk to each other.

## What stayed on main, and why

Lean has no UI, so nothing here depends on Dioxus, Blitz, vello, anyrender
or `architect-workspace`:

- **The Blitz widget (`ProcessViewWidget`) and the Dioxus pane
  (`ProcessViewPane`).** The app's own widget draws the texture
  `host::Importer::paint` returns. Where main's session asked the window
  for a redraw (`attach_window`), a session here calls a plain callback
  (`Session::attach_wake`).
- **`guest::serve`** (a `PaintView` drawn with Vello): it needs the
  workspace's paint views and Vello. `guest::Ring` is the renderer-agnostic
  part a program uses instead.
- **Extensions' `kind = "process"` views (`extension`)**: they need
  `architect-extensions`.
- **The demo (`demo::Orbits`, `process-view-demo`)**: it is a Vello guest.

Two things are new: the importer keeps its imports per device (two
windows are two devices, and a texture of one is never handed to the
other), and the ring has a CPU path (`Ring::cpu`, `present_pixels`) for a
program with no GPU.

## Tests

```sh
cargo test -p architect-process-view                          # no GPU needed
cargo test -p architect-process-view --test it -- --ignored   # by hand: draws on the GPU
```

The session tests run the test binary itself as their view program.
