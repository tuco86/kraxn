//! The desktop's own programs: opening links, showing notifications.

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

/// Shows a desktop notification; Windows gets none.
pub fn notify(title: &str, body: &str) {
    let mut command = if cfg!(target_os = "macos") {
        let mut c = Command::new("osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
        ]);
        c
    } else if cfg!(windows) {
        return;
    } else {
        let mut c = Command::new("notify-send");
        c.args(["--app-name=kraxn-alacritty", "--"]);
        c
    };
    spawn(command.args([title, body]), "show a notification");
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
