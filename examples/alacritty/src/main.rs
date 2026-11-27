//! A GUI terminal hosting gmerkt: shell -> PTY -> gmerkt Recorder ->
//! iced_gmerkt Terminal.
//! Usage: `gmerkt-alacritty [STORE_DIR]`; a directory holding a log is continued.
//! The pager, which reads the scrollback from the store page by page, and the
//! images, which arrive as gmerkt's own records, live in `iced_gmerkt`.
//! Keys, mouse, pastes and focus become gmerkt input, which the recorder
//! encodes with the modes the program set.
//! Cmd+R (Ctrl+Shift+R elsewhere) rebuilds the screen from `Recorder::restore`;
//! Cmd+V (Ctrl+Shift+V) pastes; Cmd+Home (Ctrl+Shift+Home) shows the log's
//! first row.
//! With the feature `remote`, `--headless --control SOCKET` runs it offscreen
//! and `gmerkt-alacritty ctl SOCKET COMMAND` drives it (iced_impeccable);
//! `goto ROW` shows a row of the log.

mod keys;

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gmerkt::{
    Dimensions, Input, KeyKind, MouseButton, MouseKind, Options, Output, Reader, Recorder, Signal,
    Target, TerminalInfo,
};
use gmerkt_fs::DirStore;
use iced::{Element, Event, Point, Size, Subscription, Task, event, keyboard, mouse, window};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

const CELL_WIDTH: u16 = 9;
const CELL_HEIGHT: u16 = 18;
const START: Dimensions = Dimensions { cols: 80, rows: 24 };

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_micros() as u64)
}

struct App {
    recorder: Recorder<DirStore>,
    target: Target,
    out: Output,
    view: iced_gmerkt::Terminal<DirStore>,
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    /// The shell; dropping `master` at exit hangs it up.
    _child: Box<dyn Child + Send + Sync>,
    title: String,
    /// Wheel accumulator, in lines.
    scroll: f32,
    modifiers: keyboard::Modifiers,
    /// The mouse pointer, in the window.
    pointer: Point,
    /// The mouse button held down.
    held: Option<MouseButton>,
}

#[derive(Debug, Clone)]
enum Message {
    Pty(Vec<u8>),
    Exited,
    Keyboard(keyboard::Event),
    Mouse(mouse::Event),
    Paste(Option<String>),
    Resized(Size),
    Focus(bool),
    /// Shows row N of the log at the top.
    Goto(u64),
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

    let target = Target::NATIVE;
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
    let view = iced_gmerkt::Terminal::new(
        &recorder.restore(&target, 0)?,
        Reader::open(DirStore::new(dir))?,
        target.clone(),
        info,
    );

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
        out: Output::default(),
        view,
        master: pair.master,
        writer,
        _child: child,
        title: "gmerkt-alacritty".to_owned(),
        scroll: 0.0,
        modifiers: keyboard::Modifiers::default(),
        pointer: Point::ORIGIN,
        held: None,
    };
    Ok((app, Task::stream(rx)))
}

fn subscription(_: &App) -> Subscription<Message> {
    event::listen_with(on_event)
}

fn on_event(event: Event, _: event::Status, _: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(event) => Some(Message::Keyboard(event)),
        Event::Mouse(
            event @ (mouse::Event::WheelScrolled { .. }
            | mouse::Event::ButtonPressed(_)
            | mouse::Event::ButtonReleased(_)
            | mouse::Event::CursorMoved { .. }),
        ) => Some(Message::Mouse(event)),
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
                self.view
                    .feed(&self.out.shared, self.recorder.row_count())?;
                for signal in self.out.signals.drain(..) {
                    if let Signal::Title { window, .. } = signal {
                        self.title = window;
                    }
                }
            }
            Message::Exited => return Ok(iced::exit()),
            Message::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                self.modifiers = modifiers;
            }
            Message::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if keys::shortcut(modifiers) =>
            {
                match key.as_ref() {
                    keyboard::Key::Character(c) if c.eq_ignore_ascii_case("r") => {
                        self.view.restore(&self.recorder.restore(&self.target, 0)?);
                    }
                    keyboard::Key::Named(keyboard::key::Named::Home) => {
                        return self.handle(Message::Goto(0));
                    }
                    keyboard::Key::Character(c) if c.eq_ignore_ascii_case("v") => {
                        return Ok(iced::clipboard::read().map(Message::Paste));
                    }
                    _ => {}
                }
            }
            Message::Keyboard(keyboard::Event::KeyReleased { modifiers, .. })
                if keys::shortcut(modifiers) => {}
            Message::Keyboard(event) => {
                if let Some(key) = iced_gmerkt::key_event(&event) {
                    let typed = key.kind != KeyKind::Release;
                    self.input(&Input::Key(key));
                    if typed {
                        self.view.follow();
                    }
                }
            }
            Message::Paste(Some(text)) => {
                self.input(&Input::Paste(text));
                self.view.follow();
            }
            Message::Paste(None) => {}
            Message::Mouse(event) => self.mouse(event)?,
            Message::Goto(row) => {
                let count = self.recorder.row_count();
                self.view.goto(row, count)?;
            }
            Message::Resized(size) => {
                let dims = Dimensions {
                    cols: ((size.width / f32::from(CELL_WIDTH)) as u16).max(2),
                    rows: ((size.height / f32::from(CELL_HEIGHT)) as u16).max(1),
                };
                if dims == self.view.dims() {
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
                let count = self.recorder.row_count();
                self.view.resize(dims, count)?;
            }
            Message::Focus(focused) => {
                self.recorder.focus(now(), focused)?;
                self.input(&Input::Focus(focused));
            }
        }
        Ok(Task::none())
    }

    /// Writes what `input` means to the program to the PTY.
    fn input(&mut self, input: &Input) {
        let mut bytes = Vec::new();
        self.recorder.encode_input(input, &mut bytes);
        if !bytes.is_empty() {
            self.send(&bytes);
        }
    }

    /// The program gets the mouse when it asked for it; otherwise the wheel
    /// scrolls back through the log.
    fn mouse(&mut self, event: mouse::Event) -> gmerkt::Result<()> {
        let tracking = self.view.mouse_tracking();
        let mods = iced_gmerkt::modifiers(self.modifiers);
        let (kind, button) = match event {
            mouse::Event::CursorMoved { position } => {
                self.pointer = position;
                (MouseKind::Motion, self.held)
            }
            mouse::Event::ButtonPressed(b) => {
                self.held = iced_gmerkt::button(b);
                (MouseKind::Press, self.held)
            }
            mouse::Event::ButtonReleased(b) => {
                self.held = None;
                (MouseKind::Release, iced_gmerkt::button(b))
            }
            mouse::Event::WheelScrolled { delta } => {
                self.scroll += match delta {
                    mouse::ScrollDelta::Lines { y, .. } => y,
                    mouse::ScrollDelta::Pixels { y, .. } => y / f32::from(CELL_HEIGHT),
                };
                let n = self.scroll.trunc();
                self.scroll -= n;
                if !tracking {
                    if n != 0.0 {
                        let count = self.recorder.row_count();
                        self.view.scroll(n as i64, count)?;
                    }
                    return Ok(());
                }
                let wheel = if n > 0.0 {
                    MouseButton::WheelUp
                } else {
                    MouseButton::WheelDown
                };
                for _ in 0..n.abs() as u32 {
                    let event =
                        self.view
                            .mouse_event(MouseKind::Press, Some(wheel), self.pointer, mods);
                    self.input(&Input::Mouse(event));
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        if tracking {
            let event = self.view.mouse_event(kind, button, self.pointer, mods);
            self.input(&Input::Mouse(event));
        }
        Ok(())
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
}

fn view(app: &App) -> Element<'_, Message> {
    app.view.view()
}
