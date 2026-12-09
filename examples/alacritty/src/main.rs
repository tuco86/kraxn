//! A GUI terminal hosting kraxn, in one process or three.
//!
//! - `kraxn-alacritty [STORE]`: shell -> PTY -> kraxn Recorder ->
//!   iced_kraxn Terminal in one window. A directory holding a log is
//!   continued; the pager reads the scrollback from it page by page. When
//!   the shell exits the log ends, and a log that ended shows read-only.
//! - `kraxn-alacritty run LISTEN STORE`: the shell and its recorder without
//!   a window, serving session `main` over kraxn-weida.
//! - `kraxn-alacritty serve UPSTREAM LISTEN STORE`: a replica of `UPSTREAM`'s
//!   session, served on.
//! - `kraxn-alacritty view ADDRESS`: a window on a runner's or a replica's
//!   session; history comes from the server page by page.
//! - `kraxn-alacritty list ADDRESS`: the sessions a runner or a replica
//!   serves, then their changes, one line each.
//!
//! `LISTEN` is `unix:PATH` or `HOST:PORT` (QUIC); `run` and `serve` print the
//! address to give `serve` and `view`. The iced_kraxn widget turns keys,
//! the mouse and pastes into kraxn input, which the recorder encodes with the
//! modes the program set; images arrive as kraxn's own records.
//!
//! Cmd+R (Ctrl+Shift+R elsewhere) rebuilds the local window's screen from
//! `Recorder::restore`; Cmd+V (Ctrl+Shift+V) pastes; Cmd+C (Ctrl+Shift+C)
//! copies the selection; Cmd+T (Ctrl+Shift+T) takes the lease in a viewer
//! and Cmd+Escape (Ctrl+Shift+Escape) gives it up; Cmd+Shift+Space
//! (Ctrl+Shift+Space) labels what may be worth copying (quick select);
//! Cmd+Home (Ctrl+Shift+Home) shows the log's first row; Shift+PageUp and
//! Shift+PageDown page through it. The mouse selects (Shift while the
//! program reports it; two clicks a word, three a line, Alt a block), the
//! middle button pastes the selection, Cmd+click (Ctrl+click) opens an OSC 8
//! link. OSC 52 reaches the window in control, notifications every window.
//! With the feature `remote`, `--headless --control SOCKET` runs a window
//! offscreen and `kraxn-alacritty ctl SOCKET COMMAND` drives it
//! (iced_impeccable); `goto ROW` shows a row of the log.

mod clipboard;
mod desktop;
mod follower;
mod keys;
mod lister;
mod local;
mod net;
mod runner;
mod shell;
mod viewer;

use std::ffi::OsString;
use std::path::PathBuf;

use iced::Font;

use shell::START;

/// The text size of the windows; their font is `Font::MONOSPACE`.
const FONT_SIZE: f32 = 14.0;

fn main() {
    #[cfg(feature = "remote")]
    let args: Vec<OsString> = iced_impeccable::app_args();
    #[cfg(not(feature = "remote"))]
    let args: Vec<OsString> = std::env::args_os().collect();
    let text = |k: usize| args.get(k).and_then(|a| a.to_str()).map(str::to_owned);
    let path = |k: usize| args.get(k).map(PathBuf::from);
    let usage = "usage: kraxn-alacritty [STORE] | run LISTEN STORE | serve UPSTREAM LISTEN STORE | view ADDRESS | list ADDRESS";
    let result: Result<(), shell::Error> = match text(1).as_deref() {
        Some("run") => match (text(2), path(3)) {
            (Some(listen), Some(store)) => runner::main(&listen, store),
            _ => Err(usage.into()),
        },
        Some("serve") => match (text(2), text(3), path(4)) {
            (Some(upstream), Some(listen), Some(store)) => {
                follower::main(&upstream, &listen, store)
            }
            _ => Err(usage.into()),
        },
        Some("view") => match text(2) {
            Some(address) => viewer::main(address).map_err(Into::into),
            None => Err(usage.into()),
        },
        Some("list") => match text(2) {
            Some(address) => lister::main(&address),
            None => Err(usage.into()),
        },
        _ => local::main(path(1)).map_err(Into::into),
    };
    if let Err(e) = result {
        eprintln!("kraxn-alacritty: {e}");
        std::process::exit(1);
    }
}

/// The window's size for `START` cells of its font.
fn window_size() -> (f32, f32) {
    let cell = iced_kraxn::cell_size(Font::MONOSPACE, FONT_SIZE);
    (
        f32::from(START.cols) * cell.width.round(),
        f32::from(START.rows) * cell.height.round(),
    )
}

/// A window title with the program's progress in front.
fn titled(progress: Option<iced_kraxn::Progress>, title: &str) -> String {
    use iced_kraxn::Progress::{Error, Indeterminate, Normal, Paused};
    match progress {
        Some(Normal(pct) | Error(pct) | Paused(pct)) => format!("[{pct}%] {title}"),
        Some(Indeterminate) => format!("[...] {title}"),
        None => title.to_owned(),
    }
}
