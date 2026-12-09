//! The shell on a PTY, and the recorder of its output.

use std::io::{Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use kraxn::{Dimensions, LogId, Options, Recorder, TerminalInfo};
use kraxn_fs::DirStore;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// The cell a session starts with, until a window measured its font.
pub const CELL_WIDTH: u16 = 9;
pub const CELL_HEIGHT: u16 = 18;
pub const START: Dimensions = Dimensions { cols: 80, rows: 24 };

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// The cell size a session starts with, and the colours the example's
/// windows draw with.
pub fn info() -> TerminalInfo {
    let mut info = TerminalInfo::default();
    info.cell_width = CELL_WIDTH;
    info.cell_height = CELL_HEIGHT;
    info
}

/// Opens the log in `dir` or starts one under a random id, at `START` and
/// the example's info. A log that ended is opened as it is: it records
/// nothing more.
pub fn recorder(dir: &Path) -> Result<Recorder<DirStore>, Error> {
    let options = Options::default();
    let mut log = LogId::default();
    getrandom::fill(&mut log.0)?;
    let created = Recorder::create(DirStore::new(dir), log, START, now(), options.clone());
    let mut recorder = match created {
        Ok(recorder) => recorder,
        Err(kraxn::Error::Exists) => {
            let mut recorder = Recorder::open(DirStore::new(dir), options)?;
            if recorder.finished().is_some() {
                return Ok(recorder);
            }
            if recorder.dims() != START {
                recorder.resize(now(), START)?;
            }
            recorder
        }
        Err(e) => return Err(e.into()),
    };
    recorder.set_terminal(now(), info())?;
    Ok(recorder)
}

/// The shell on its PTY. Dropping it hangs the shell up.
pub struct Shell {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    _child: Box<dyn Child + Send + Sync>,
}

impl Shell {
    /// Starts the default shell; a thread hands its output to `output`, then
    /// `None` once it exited, and stops when `output` returns false.
    pub fn spawn(
        dims: Dimensions,
        mut output: impl FnMut(Option<Vec<u8>>) -> bool + Send + 'static,
    ) -> Result<Shell, Error> {
        let pair = native_pty_system().openpty(pty_size(dims, &info()))?;
        let mut cmd = CommandBuilder::new_default_prog();
        // The shell runs in kraxn, not in the terminal or multiplexer that
        // launched this host: programs must not recognise those.
        for (name, _) in std::env::vars_os() {
            if name.to_str().is_some_and(foreign) {
                cmd.env_remove(name);
            }
        }
        // The inherited TERM is the launching terminal's. TERM_PROGRAM and
        // its version name kraxn, as XTVERSION does.
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "kraxn");
        cmd.env("TERM_PROGRAM_VERSION", kraxn::VERSION);
        // omp knows kraxn by no name and detects SIXEL, which quantizes its
        // images to a palette; its only switch to Kitty graphics is this.
        cmd.env("PI_FORCE_IMAGE_PROTOCOL", "kitty");
        // omp sends OSC 8 links only to terminals it knows.
        cmd.env("PI_FORCE_HYPERLINKS", "1");
        let child = pair.slave.spawn_command(cmd)?;
        // Without the slave here, the reader sees EOF once the shell exits.
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader()?;
        let writer = pair.master.take_writer()?;
        std::thread::spawn(move || {
            let mut buf = vec![0; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if !output(Some(buf[..n].to_vec())) {
                            return;
                        }
                    }
                }
            }
            output(None);
        });
        Ok(Shell {
            master: pair.master,
            writer,
            _child: child,
        })
    }

    pub fn send(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Err(e) = self
            .writer
            .write_all(bytes)
            .and_then(|()| self.writer.flush())
        {
            // A dead shell shows as the end of its output.
            eprintln!("pty: {e}");
        }
    }

    /// The PTY's size for `dims` cells of `info`'s size.
    pub fn resize(&self, dims: Dimensions, info: &TerminalInfo) {
        if let Err(e) = self.master.resize(pty_size(dims, info)) {
            eprintln!("pty: {e}");
        }
    }
}

/// Whether the variable `name` names the terminal or multiplexer this host
/// was launched in, as programs detect them.
fn foreign(name: &str) -> bool {
    const PREFIXES: [&str; 7] = [
        "KITTY_",
        "WEZTERM_",
        "GHOSTTY_",
        "ITERM_",
        "ALACRITTY_",
        "KONSOLE_",
        "TMUX",
    ];
    const NAMES: [&str; 10] = [
        "TERM_SESSION_ID",
        "TERM_FEATURES",
        "LC_TERMINAL",
        "LC_TERMINAL_VERSION",
        "VTE_VERSION",
        "VSCODE_PID",
        "WT_SESSION",
        "TERMINAL_EMULATOR",
        "STY",
        "WINDOWID",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p)) || NAMES.contains(&name)
}

fn pty_size(dims: Dimensions, info: &TerminalInfo) -> PtySize {
    PtySize {
        rows: dims.rows,
        cols: dims.cols,
        pixel_width: dims.cols.saturating_mul(info.cell_width),
        pixel_height: dims.rows.saturating_mul(info.cell_height),
    }
}
