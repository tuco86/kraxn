//! The desktop's own programs: opening links.

use std::process::{Command, Stdio};

/// Opens `uri` with the desktop's handler for it.
pub fn open(uri: &str) {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    spawn(Command::new(program).arg(uri), &format!("open {uri}"));
}

/// Starts `command` and reaps it on a thread of its own; `what` names it in
/// an error.
fn spawn(command: &mut Command, what: &str) {
    let started = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match started {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => eprintln!("kraxn-alacritty: cannot {what}: {e}"),
    }
}
