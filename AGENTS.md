# Agent instructions for gmerkt

A library between a PTY and its terminals: live passthrough, compacted endless
rows, exact restore. `README.md` describes the API, the store layout and the
limits; the crate doc in `src/lib.rs` says the same in short.

## Boundary

- No I/O outside `DirStore` (`src/store.rs`), no processes, no clocks: time
  comes in as `at_micros`. `DirStore` holds no logic beyond its `std::fs` calls
  and a cache of open append handles.
- The engine (`src/term.rs`) keeps no scrollback; frozen rows go to a sink.
  Semantics follow xterm's ctlseqs, wezterm decides edge cases.
- `src/encode.rs` must bring a fresh terminal to any state the engine reaches:
  `round_trip_from_any_cut` is the contract. A failing case is fixed in the
  engine or the encoder, never by dropping it from the generator.
- The boundary is the library's. `examples/alacritty` is a host: it spawns a
  shell, reads the clock and draws a window.

## Tests

Unit tests only, in `#[cfg(test)] mod tests` of the module they test, on
`MemStore`, each under 1 s (nextest reports slower ones as SLOW). No
integration or end-to-end tests. The one example, the workspace member
`examples/alacritty`, has no tests.

## Gate

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run
```

## Commits

`~/.omp/agent/CONTRIBUTING.md`: no type prefixes, imperative subject, a
`Changelog` trailer for changes a user of the crate notices.
