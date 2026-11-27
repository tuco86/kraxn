# Agent instructions for gmerkt

A library between a PTY and its terminals: live passthrough, compacted endless
rows, exact restore. `README.md` describes the API, the store layout and the
limits; the crate doc in `gmerkt/src/lib.rs` says the same in short.
`DESIGN.md` holds the roles, products, crates and roadmap; a change that moves
a boundary updates it.

## Boundary

- No I/O outside `DirStore` (crate `gmerkt-fs`), no processes, no clocks: time
  comes in as `at_micros`. `DirStore` holds no logic beyond its `std::fs` calls
  and a cache of open append handles.
- The engine (`gmerkt/src/term.rs`) keeps no scrollback; frozen rows go to a
  sink. Semantics follow xterm's ctlseqs, wezterm decides edge cases.
- A change to what the engine derives from PTY output (screen, rows,
  placements, replies, signals, `shared`) bumps `ENGINE_VERSION` in
  `gmerkt/src/term.rs`: replicas replay the recorder's raw output and must
  refuse a recorder whose engine differs. A change to the keyframe or record
  format bumps `KEYFRAME_VERSION` in `gmerkt/src/log.rs`.
- `gmerkt/src/encode.rs` must bring a fresh terminal to any state the engine
  reaches: `round_trip_from_any_cut` is the contract. A failing case is fixed
  in the engine or the encoder, never by dropping it from the generator.
- The boundary is the library's. `iced_gmerkt` is the widget; it draws and
  pages through a `History`. `gmerkt-weida` carries sessions over weida; its
  `hub` and `wire` modules hold no I/O. `examples/alacritty` is a host: it
  spawns a shell, reads the clock and draws a window.

## Tests

Unit tests only, in `#[cfg(test)] mod tests` of the module they test, on
`MemStore`, each under 1 s (nextest reports slower ones as SLOW). No
integration or end-to-end tests: `gmerkt-weida`'s streams are covered by the
three-process example below. `gmerkt-fs`, `iced_gmerkt` and
`examples/alacritty` have no tests.

## Driving the example

An agent never drives the user's desktop. The feature `remote`
(iced_impeccable) runs the example offscreen behind a control socket; build it
into its own target directory and start the host as a background service:

```
CARGO_TARGET_DIR=target/agent cargo build -p gmerkt-alacritty --features remote
target/agent/debug/gmerkt-alacritty --headless --control /tmp/ga.sock --size 720x432 /tmp/ga-store
target/agent/debug/gmerkt-alacritty ctl /tmp/ga.sock - <<'EOF'
type -e seq 1 50\n
wait-idle
key super+r
screenshot /tmp/ga.png
EOF
```

`ctl <socket> help` lists the commands. The shell is real, so `wait-idle`
waits for its output to settle. The example's shortcuts take Cmd (`super`) on
macOS and Ctrl+Shift elsewhere: `key super+r` restores on macOS, where
`ctrl+shift+r` reaches the shell as ^R and opens its history search.
Screenshots and stores stay in `/tmp`.

The three processes run the same way: a runner and a replica server as
background services, which print their addresses, and a headless viewer.
The sockets' directory must be private (`mkdir -m 700`):

```
target/agent/debug/gmerkt-alacritty run unix:/tmp/gx/run.sock /tmp/gx/run-store
target/agent/debug/gmerkt-alacritty serve weida+unix://%2Ftmp%2Fgx%2Frun.sock unix:/tmp/gx/srv.sock /tmp/gx/srv-store
target/agent/debug/gmerkt-alacritty --headless --control /tmp/gx/view.ctl --size 720x432 view weida+unix://%2Ftmp%2Fgx%2Fsrv.sock
```

## Gate

```
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run
```

## Commits

`~/.omp/agent/CONTRIBUTING.md`: no type prefixes, imperative subject, a
`Changelog` trailer for changes a user of the crate notices.
