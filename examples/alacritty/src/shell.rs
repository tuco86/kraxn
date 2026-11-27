//! The shell on a PTY, and the recorder of its output.

use std::io::{Read, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use gmerkt::{Dimensions, Options, Recorder, TerminalInfo};
use gmerkt_fs::DirStore;
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

pub const CELL_WIDTH: u16 = 9;
pub const CELL_HEIGHT: u16 = 18;
pub const START: Dimensions = Dimensions { cols: 80, rows: 24 };

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

/// The cell size and colours the example's windows draw with.
pub fn info() -> TerminalInfo {
    let mut info = TerminalInfo::default();
    info.cell_width = CELL_WIDTH;
    info.cell_height = CELL_HEIGHT;
    info
}

/// Opens the log in `dir` or starts one, at `START` and the example's info.
pub fn recorder(dir: &Path) -> Result<Recorder<DirStore>, Error> {
    let options = Options::default();
    let mut recorder = match Recorder::create(DirStore::new(dir), START, now(), options.clone()) {
        Ok(recorder) => recorder,
        Err(gmerkt::Error::Exists) => {
            let mut recorder = Recorder::open(DirStore::new(dir), options)?;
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
        let pair = native_pty_system().openpty(pty_size(dims))?;
        let mut cmd = CommandBuilder::new_default_prog();
        // The inherited TERM is the launching terminal's.
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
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

    pub fn resize(&self, dims: Dimensions) {
        if let Err(e) = self.master.resize(pty_size(dims)) {
            eprintln!("pty: {e}");
        }
    }
}

fn pty_size(dims: Dimensions) -> PtySize {
    PtySize {
        rows: dims.rows,
        cols: dims.cols,
        pixel_width: dims.cols.saturating_mul(CELL_WIDTH),
        pixel_height: dims.rows.saturating_mul(CELL_HEIGHT),
    }
}
