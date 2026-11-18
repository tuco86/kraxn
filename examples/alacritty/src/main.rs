//! A GUI terminal hosting gmerkt: shell -> PTY -> gmerkt Recorder ->
//! alacritty_terminal Term -> iced canvas.
//! Usage: `gmerkt-alacritty [STORE_DIR]`; a directory holding a log is continued.
//! The scrollback is read from the store page by page (`pager`); images of
//! every protocol arrive as gmerkt's kitty output and become placeholder
//! cells in the grid (`images`).
//! Cmd+R (Ctrl+Shift+R elsewhere) rebuilds the screen from `Recorder::restore`;
//! Cmd+V (Ctrl+Shift+V) pastes; Cmd+Home (Ctrl+Shift+Home) shows the log's
//! first row.
//! With the feature `remote`, `--headless --control SOCKET` runs it offscreen
//! and `gmerkt-alacritty ctl SOCKET COMMAND` drives it (iced_impeccable);
//! `goto ROW` shows a row of the log.

mod images;
mod keys;
mod pager;
mod render;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::term::test::TermSize;
use alacritty_terminal::term::{Config, TermMode};
use alacritty_terminal::vte::ansi::Processor;
use gmerkt::{
    Dimensions, DirStore, Options, Output, Reader, Recorder, Signal, Target, TerminalInfo,
};
use iced::widget::canvas;
use iced::{Element, Event, Fill, Size, Subscription, Task, event, keyboard, mouse, window};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use images::Images;
use pager::Pager;

const CELL_WIDTH: u16 = 9;
const CELL_HEIGHT: u16 = 18;
const FONT_SIZE: f32 = 14.0;
const START: Dimensions = Dimensions { cols: 80, rows: 24 };

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

struct App {
    recorder: Recorder<DirStore>,
    target: Target,
    info: TerminalInfo,
    out: Output,
    term: Term<VoidListener>,
    parser: Processor,
    images: Images,
    pager: Pager,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    /// The shell; dropping `master` at exit hangs it up.
    _child: Box<dyn Child + Send + Sync>,
    dims: Dimensions,
    title: String,
    /// Wheel accumulator, in lines.
    scroll: f32,
    cache: canvas::Cache,
}

#[derive(Debug, Clone)]
enum Message {
    Pty(Vec<u8>),
    Exited,
    Key {
        key: keyboard::Key,
        modifiers: keyboard::Modifiers,
        text: Option<String>,
    },
    Paste(Option<String>),
    /// Lines; positive is up into history.
    Scroll(f32),
    Resized(Size),
    Focus(bool),
    /// Shows row N of the log at the top.
    Goto(u64),
}

/// A Term brought to the recorder's current screen. It keeps no scrollback:
/// the pager reads that from the store.
fn restored(
    recorder: &Recorder<DirStore>,
    target: &Target,
) -> gmerkt::Result<(Term<VoidListener>, Processor, Images)> {
    let r = recorder.restore(target, 0)?;
    let size = TermSize::new(r.dims.cols.into(), r.dims.rows.into());
    let config = Config {
        scrolling_history: 0,
        ..Config::default()
    };
    let mut term = Term::new(config, &size, VoidListener);
    let mut parser = Processor::default();
    let mut images = Images::default();
    images.feed(&mut term, &mut parser, &r.bytes);
    Ok((term, parser, images))
}

fn main() -> iced::Result {
    let app = iced::application(boot, update, view)
        .title(|app: &App| app.title.clone())
        .subscription(subscription)
        .window_size((
            f32::from(START.cols * CELL_WIDTH),
            f32::from(START.rows * CELL_HEIGHT),
        ));
    #[cfg(feature = "remote")]
    return iced_impeccable::Remote::new(app)
        .command("goto", "show row N of the log at the top", |arg| {
            arg.trim()
                .parse()
                .map(Message::Goto)
                .map_err(|e| format!("{e}"))
        })
        .run();
    #[cfg(not(feature = "remote"))]
    app.run()
}

fn boot() -> (App, Task<Message>) {
    start().unwrap_or_else(|e| {
        eprintln!("gmerkt-alacritty: {e}");
        std::process::exit(1)
    })
}

/// Opens or creates the store, restores the screen from it and starts the
/// shell on a new PTY.
fn start() -> Result<(App, Task<Message>), Box<dyn std::error::Error>> {
    #[cfg(feature = "remote")]
    let args = iced_impeccable::app_args();
    #[cfg(not(feature = "remote"))]
    let args: Vec<_> = std::env::args_os().collect();
    let dir = args.get(1).map_or_else(
        || std::env::temp_dir().join(format!("gmerkt-alacritty-{}", std::process::id())),
        PathBuf::from,
    );
    eprintln!("store: {}", dir.display());

    let target = Target::FULL;
    let mut info = TerminalInfo::default();
    info.cell_width = CELL_WIDTH;
    info.cell_height = CELL_HEIGHT;
    let options = Options::default();

    let mut recorder =
        match Recorder::create(DirStore::new(dir.clone()), START, now(), options.clone()) {
            Ok(recorder) => recorder,
            Err(gmerkt::Error::Exists) => {
                let mut recorder = Recorder::open(DirStore::new(dir.clone()), options)?;
                if recorder.dims() != START {
                    recorder.resize(now(), START)?;
                }
                recorder
            }
            Err(e) => return Err(e.into()),
        };
    recorder.set_terminal(now(), info.clone())?;
    let (term, parser, images) = restored(&recorder, &target)?;
    let pager = Pager::new(Reader::open(DirStore::new(dir))?, target.clone());

    let pair = native_pty_system().openpty(PtySize {
        rows: START.rows,
        cols: START.cols,
        pixel_width: START.cols * CELL_WIDTH,
        pixel_height: START.rows * CELL_HEIGHT,
    })?;
    let mut cmd = CommandBuilder::new_default_prog();
    // The inherited TERM is the launching terminal's.
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor");
    let child = pair.slave.spawn_command(cmd)?;
    // Without the slave here, the reader sees EOF once the shell exits.
    drop(pair.slave);
    let mut reader = pair.master.try_clone_reader()?;
    let writer = pair.master.take_writer()?;

    let (tx, rx) = iced::futures::channel::mpsc::unbounded::<Message>();
    std::thread::spawn(move || {
        let mut buf = vec![0; 64 * 1024];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.unbounded_send(Message::Pty(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
        // The receiver may be gone at shutdown.
        let _ = tx.unbounded_send(Message::Exited);
    });

    let app = App {
        recorder,
        target,
        info,
        out: Output::default(),
        term,
        parser,
        images,
        pager,
        master: pair.master,
        writer,
        _child: child,
        dims: START,
        title: "gmerkt-alacritty".to_owned(),
        scroll: 0.0,
        cache: canvas::Cache::new(),
    };
    Ok((app, Task::stream(rx)))
}

fn subscription(_: &App) -> Subscription<Message> {
    event::listen_with(on_event)
}

fn on_event(event: Event, _: event::Status, _: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            text,
            ..
        }) => Some(Message::Key {
            key,
            modifiers,
            text: text.map(|t| t.to_string()),
        }),
        Event::Mouse(mouse::Event::WheelScrolled { delta }) => Some(Message::Scroll(match delta {
            mouse::ScrollDelta::Lines { y, .. } => y,
            mouse::ScrollDelta::Pixels { y, .. } => y / f32::from(CELL_HEIGHT),
        })),
        Event::Window(window::Event::Resized(size)) => Some(Message::Resized(size)),
        Event::Window(window::Event::Focused) => Some(Message::Focus(true)),
        Event::Window(window::Event::Unfocused) => Some(Message::Focus(false)),
        _ => None,
    }
}

fn update(app: &mut App, message: Message) -> Task<Message> {
    match app.handle(message) {
        Ok(task) => task,
        Err(e) => {
            eprintln!("gmerkt: {e}");
            iced::exit()
        }
    }
}

impl App {
    fn handle(&mut self, message: Message) -> gmerkt::Result<Task<Message>> {
        match message {
            Message::Pty(bytes) => {
                self.recorder.output(now(), &bytes, &mut self.out)?;
                if !self.out.reply.is_empty() {
                    let reply = std::mem::take(&mut self.out.reply);
                    self.send(&reply);
                    self.out.reply = reply;
                }
                self.images
                    .feed(&mut self.term, &mut self.parser, &self.out.shared);
                for signal in self.out.signals.drain(..) {
                    if let Signal::Title { window, .. } = signal {
                        self.title = window;
                    }
                }
                // A view scrolled back stays where it is; its last page may
                // have gained rows.
                self.prepare()?;
                self.cache.clear();
            }
            Message::Exited => return Ok(iced::exit()),
            Message::Key {
                key,
                modifiers,
                text,
            } => {
                if keys::shortcut(modifiers) {
                    match key.as_ref() {
                        keyboard::Key::Character(c) if c.eq_ignore_ascii_case("r") => {
                            (self.term, self.parser, self.images) =
                                restored(&self.recorder, &self.target)?;
                            self.cache.clear();
                        }
                        keyboard::Key::Named(keyboard::key::Named::Home) => {
                            return self.handle(Message::Goto(0));
                        }
                        keyboard::Key::Character(c) if c.eq_ignore_ascii_case("v") => {
                            return Ok(iced::clipboard::read().map(Message::Paste));
                        }
                        _ => {}
                    }
                } else if let Some(bytes) = keys::encode(
                    &key,
                    modifiers,
                    text.as_deref(),
                    self.term.mode().contains(TermMode::APP_CURSOR),
                ) {
                    self.send(&bytes);
                    self.scroll_to_bottom();
                }
            }
            Message::Paste(Some(text)) => {
                let bytes = if self.term.mode().contains(TermMode::BRACKETED_PASTE) {
                    format!("\x1b[200~{text}\x1b[201~")
                } else {
                    text.replace("\r\n", "\r").replace('\n', "\r")
                };
                self.send(bytes.as_bytes());
                self.scroll_to_bottom();
            }
            Message::Paste(None) => {}
            Message::Scroll(lines) => {
                self.scroll += lines;
                let n = self.scroll.trunc();
                self.scroll -= n;
                if n != 0.0 {
                    let count = self.recorder.row_count();
                    self.pager.scroll(n as i64, self.dims.cols, count)?;
                    self.prepare()?;
                    self.cache.clear();
                }
            }
            Message::Goto(row) => {
                let count = self.recorder.row_count();
                self.pager.goto(row, self.dims.cols, count)?;
                self.prepare()?;
                self.cache.clear();
            }
            Message::Resized(size) => {
                let dims = Dimensions {
                    cols: ((size.width / f32::from(CELL_WIDTH)) as u16).max(2),
                    rows: ((size.height / f32::from(CELL_HEIGHT)) as u16).max(1),
                };
                if dims == self.dims {
                    return Ok(Task::none());
                }
                if let Err(e) = self.master.resize(PtySize {
                    rows: dims.rows,
                    cols: dims.cols,
                    pixel_width: dims.cols.saturating_mul(CELL_WIDTH),
                    pixel_height: dims.rows.saturating_mul(CELL_HEIGHT),
                }) {
                    eprintln!("pty: {e}");
                }
                self.recorder.resize(now(), dims)?;
                self.term
                    .resize(TermSize::new(dims.cols.into(), dims.rows.into()));
                self.dims = dims;
                // Pages are laid out for a width.
                self.pager.clear();
                self.prepare()?;
                self.cache.clear();
            }
            Message::Focus(focused) => {
                self.recorder.focus(now(), focused)?;
                // gmerkt only records focus; the host reports it to the program.
                if self.term.mode().contains(TermMode::FOCUS_IN_OUT) {
                    self.send(if focused { b"\x1b[I" } else { b"\x1b[O" });
                }
            }
        }
        Ok(Task::none())
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Err(e) = self
            .writer
            .write_all(bytes)
            .and_then(|()| self.writer.flush())
        {
            // A dead shell is reported by `Exited`.
            eprintln!("pty: {e}");
        }
    }

    fn scroll_to_bottom(&mut self) {
        self.pager.follow();
        self.cache.clear();
    }

    fn prepare(&mut self) -> gmerkt::Result<()> {
        let count = self.recorder.row_count();
        self.pager
            .prepare(self.dims.cols, self.dims.rows.into(), count)
    }
}

fn view(app: &App) -> Element<'_, Message> {
    canvas(render::Screen {
        lines: app.pager.view(&app.term, &app.images, app.dims.rows.into()),
        live: &app.term,
        info: &app.info,
        cache: &app.cache,
    })
    .width(Fill)
    .height(Fill)
    .into()
}
