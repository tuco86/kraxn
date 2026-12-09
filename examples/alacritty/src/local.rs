//! One process: the shell, its recorder and the window. When the shell
//! exits the log ends; a store whose log ended shows it read-only.

use std::path::PathBuf;

use iced::{Element, Event, Subscription, Task, event, keyboard, window};
use iced_kraxn::{Action, Terminal};
use kraxn::{Input, KeyKind, Output, Reader, Recorder, Signal, Target};
use kraxn_fs::DirStore;

use crate::clipboard;
use crate::desktop;
use crate::keys;
use crate::shell::{self, START, Shell, now};

struct App {
    recorder: Recorder<DirStore>,
    target: Target,
    out: Output,
    view: Terminal<Reader<DirStore>>,
    /// `None` for a log that ended.
    shell: Option<Shell>,
    title: String,
    focused: bool,
}

#[derive(Debug, Clone)]
enum Message {
    Pty(Vec<u8>),
    Exited,
    Term(Action),
    /// One of the window's shortcuts, which the terminal left alone.
    Shortcut(keyboard::Key),
    /// A clipboard read and the clipboard's text.
    Clipboard(Vec<u8>, Option<String>),
    Focus(bool),
    /// Shows row N of the log at the top.
    Goto(u64),
}

pub fn main(store: Option<PathBuf>) -> iced::Result {
    let boot = move || {
        start(store.clone()).unwrap_or_else(|e| {
            eprintln!("kraxn-alacritty: {e}");
            std::process::exit(1)
        })
    };
    let app = iced::application(boot, update, view)
        .title(|app: &App| crate::titled(app.view.progress(), &app.title))
        .subscription(subscription)
        .window_size(crate::window_size());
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

/// Opens or creates the store, restores the screen from it and starts the
/// shell on a new PTY; a log that ended shows without a shell.
fn start(store: Option<PathBuf>) -> Result<(App, Task<Message>), shell::Error> {
    let dir = store.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("kraxn-alacritty-{}", std::process::id()))
    });
    eprintln!("store: {}", dir.display());
    let target = Target::NATIVE;
    let recorder = shell::recorder(&dir)?;
    let history = Reader::open(DirStore::new(dir))?;
    let mut app = App {
        view: if recorder.finished().is_some() {
            let rows = recorder.history_start()..recorder.row_count();
            Terminal::finished(
                history,
                rows,
                recorder.dims(),
                target.clone(),
                shell::info(),
            )?
        } else {
            let restore = recorder.restore(&target, 0)?;
            Terminal::new(
                &restore.bytes,
                restore.dims,
                history,
                target.clone(),
                shell::info(),
            )
        },
        recorder,
        target,
        out: Output::default(),
        shell: None,
        title: "kraxn-alacritty".to_owned(),
        focused: true,
    };
    if app.recorder.finished().is_some() {
        app.title = "kraxn-alacritty (ended)".to_owned();
        return Ok((app, Task::none()));
    }
    let (tx, rx) = iced::futures::channel::mpsc::unbounded::<Message>();
    app.shell = Some(Shell::spawn(START, move |bytes| {
        let message = bytes.map_or(Message::Exited, Message::Pty);
        tx.unbounded_send(message).is_ok()
    })?);
    Ok((app, Task::stream(rx)))
}

fn subscription(_: &App) -> Subscription<Message> {
    event::listen_with(on_event)
}

fn on_event(event: Event, status: event::Status, _: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
            if status == event::Status::Ignored && keys::reserved(&key, modifiers) =>
        {
            Some(Message::Shortcut(key))
        }
        Event::Window(window::Event::Focused) => Some(Message::Focus(true)),
        Event::Window(window::Event::Unfocused) => Some(Message::Focus(false)),
        _ => None,
    }
}

fn update(app: &mut App, message: Message) -> Task<Message> {
    match app.handle(message) {
        Ok(task) => task,
        Err(e) => {
            eprintln!("kraxn: {e}");
            iced::exit()
        }
    }
}

impl App {
    fn handle(&mut self, message: Message) -> kraxn::Result<Task<Message>> {
        match message {
            Message::Pty(bytes) => {
                self.recorder.output(now(), &bytes, &mut self.out)?;
                if let Some(shell) = &mut self.shell {
                    shell.send(&self.out.reply);
                }
                self.view.set_history_start(self.recorder.history_start());
                self.view
                    .feed(&self.out.shared, self.recorder.row_count())?;
                let mut tasks = Vec::new();
                for signal in self.out.signals.drain(..) {
                    match signal {
                        Signal::Title { window, .. } => self.title = window,
                        // The window is always in control.
                        Signal::ClipboardWrite { bytes } => tasks.push(clipboard::write(&bytes)),
                        Signal::ClipboardRead { bytes } => tasks.push(
                            clipboard::read(&bytes)
                                .map(move |text| Message::Clipboard(bytes.clone(), text)),
                        ),
                        Signal::Notification { title, body } => desktop::notify(&title, &body),
                        _ => {}
                    }
                }
                return Ok(Task::batch(tasks));
            }
            Message::Clipboard(query, text) => {
                let text = text.unwrap_or_default();
                self.send(&kraxn::clipboard_reply(&query, text.as_bytes()));
            }
            Message::Exited => {
                self.recorder.finish(now())?;
                return Ok(iced::exit());
            }
            Message::Term(action) => return self.action(action),
            Message::Shortcut(key) => match key.as_ref() {
                keyboard::Key::Character(c)
                    if c.eq_ignore_ascii_case("r") && self.shell.is_some() =>
                {
                    let restore = self.recorder.restore(&self.target, 0)?;
                    self.view.restore(&restore.bytes, restore.dims);
                }
                keyboard::Key::Named(keyboard::key::Named::Home) => {
                    return self.handle(Message::Goto(0));
                }
                keyboard::Key::Named(keyboard::key::Named::Space) => {
                    self.view.quick_select();
                }
                _ => {}
            },
            Message::Goto(row) => {
                let count = self.recorder.row_count();
                self.view.goto(row, count)?;
            }
            Message::Focus(focused) => {
                self.focused = focused;
                if self.shell.is_some() {
                    self.recorder.focus(now(), focused)?;
                    self.input(&Input::Focus(focused));
                }
            }
        }
        Ok(Task::none())
    }

    /// What the user did in the terminal.
    fn action(&mut self, action: Action) -> kraxn::Result<Task<Message>> {
        match action {
            Action::Input(input) => {
                let typed = match &input {
                    Input::Key(key) => key.kind != KeyKind::Release,
                    Input::Paste(_) => true,
                    _ => false,
                };
                self.input(&input);
                if typed {
                    self.view.follow();
                }
            }
            Action::Scroll(lines) => {
                let count = self.recorder.row_count();
                self.view.scroll(lines, count)?;
            }
            Action::Resize(dims, info) => {
                let count = self.recorder.row_count();
                // A log that ended is laid out for the window.
                if let Some(shell) = &self.shell {
                    shell.resize(dims, &info);
                    if dims != self.recorder.dims() {
                        self.recorder.resize(now(), dims)?;
                    }
                    self.recorder.set_terminal(now(), info.clone())?;
                }
                if dims != self.view.dims() {
                    self.view.resize(dims, count)?;
                }
                self.view.set_info(info);
            }
            Action::Copy(text) => return Ok(iced::clipboard::write(text)),
            Action::OpenLink(uri) => desktop::open(&uri),
            // The window always controls its shell, and has the keyboard
            // while it has the focus.
            Action::Focused(_) | Action::TakeControl | Action::ReleaseControl => {}
        }
        Ok(Task::none())
    }

    /// Writes what `input` means to the program to the PTY.
    fn input(&mut self, input: &Input) {
        let mut bytes = Vec::new();
        self.recorder.encode_input(input, &mut bytes);
        self.send(&bytes);
    }

    fn send(&mut self, bytes: &[u8]) {
        if let Some(shell) = &mut self.shell {
            shell.send(bytes);
        }
    }
}

fn view(app: &App) -> Element<'_, Message> {
    // A log that ended has no program to control; its view follows the
    // window's size.
    app.view
        .view()
        .font_size(crate::FONT_SIZE)
        .focused(app.focused)
        .controlling(app.shell.is_some())
        .sizing(true)
        .reserved(keys::reserved)
        .on_action(Message::Term)
        .into()
}
