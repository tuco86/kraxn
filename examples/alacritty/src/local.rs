//! One process: the shell, its recorder and the window.

use std::path::PathBuf;

use iced::{Element, Event, Size, Subscription, Task, event, keyboard, mouse, window};
use iced_kraxn::Hint;
use kraxn::{Input, KeyKind, Output, Reader, Recorder, Signal, Target};
use kraxn_fs::DirStore;

use crate::clipboard;
use crate::desktop;
use crate::input::{Mouse, Pointer};
use crate::keys;
use crate::shell::{self, START, Shell, now};

struct App {
    recorder: Recorder<DirStore>,
    target: Target,
    out: Output,
    view: iced_kraxn::Terminal<Reader<DirStore>>,
    shell: Shell,
    title: String,
    pointer: Pointer,
}

#[derive(Debug, Clone)]
enum Message {
    Pty(Vec<u8>),
    Exited,
    Keyboard(keyboard::Event),
    Mouse(mouse::Event),
    Paste(Option<String>),
    /// A clipboard read and the clipboard's text.
    Clipboard(Vec<u8>, Option<String>),
    Resized(Size),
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
/// shell on a new PTY.
fn start(store: Option<PathBuf>) -> Result<(App, Task<Message>), shell::Error> {
    let dir = store.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("kraxn-alacritty-{}", std::process::id()))
    });
    eprintln!("store: {}", dir.display());
    let target = Target::NATIVE;
    let recorder = shell::recorder(&dir)?;
    let restore = recorder.restore(&target, 0)?;
    let view = iced_kraxn::Terminal::new(
        &restore.bytes,
        restore.dims,
        Reader::open(DirStore::new(dir))?,
        target.clone(),
        shell::info(),
    );
    let (tx, rx) = iced::futures::channel::mpsc::unbounded::<Message>();
    let shell = Shell::spawn(START, move |bytes| {
        let message = bytes.map_or(Message::Exited, Message::Pty);
        tx.unbounded_send(message).is_ok()
    })?;
    let app = App {
        recorder,
        target,
        out: Output::default(),
        view,
        shell,
        title: "kraxn-alacritty".to_owned(),
        pointer: Pointer::default(),
    };
    Ok((app, Task::stream(rx)))
}

fn subscription(_: &App) -> Subscription<Message> {
    event::listen_with(on_event)
}

fn on_event(event: Event, _: event::Status, _: window::Id) -> Option<Message> {
    match event {
        Event::Keyboard(event) => Some(Message::Keyboard(event)),
        Event::Mouse(event) => Some(Message::Mouse(event)),
        // The window may open at another size than asked for (a tiling
        // window manager, `--size` headless): its first size counts too.
        Event::Window(window::Event::Opened { size, .. } | window::Event::Resized(size)) => {
            Some(Message::Resized(size))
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
                self.shell.send(&self.out.reply);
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
                self.shell
                    .send(&kraxn::clipboard_reply(&query, text.as_bytes()));
            }
            Message::Exited => return Ok(iced::exit()),
            Message::Keyboard(keyboard::Event::ModifiersChanged(modifiers)) => {
                self.pointer.modifiers = modifiers;
            }
            Message::Keyboard(event) if self.view.quick_selecting() => {
                return Ok(self.quick_select(event));
            }
            Message::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if keys::shortcut(modifiers) =>
            {
                match key.as_ref() {
                    keyboard::Key::Character(c) if c.eq_ignore_ascii_case("r") => {
                        let restore = self.recorder.restore(&self.target, 0)?;
                        self.view.restore(&restore.bytes, restore.dims);
                    }
                    keyboard::Key::Named(keyboard::key::Named::Home) => {
                        return self.handle(Message::Goto(0));
                    }
                    keyboard::Key::Character(c) if c.eq_ignore_ascii_case("v") => {
                        return Ok(iced::clipboard::read().map(Message::Paste));
                    }
                    keyboard::Key::Character(c) if c.eq_ignore_ascii_case("c") => {
                        if let Some(text) = self.view.selection_text() {
                            return Ok(iced::clipboard::write(text));
                        }
                    }
                    keyboard::Key::Named(keyboard::key::Named::Space) if modifiers.shift() => {
                        self.view.quick_select();
                    }
                    _ => {}
                }
            }
            Message::Keyboard(keyboard::Event::KeyReleased { modifiers, .. })
                if keys::shortcut(modifiers) => {}
            Message::Keyboard(event) => {
                if let Some(key) = iced_kraxn::key_event(&event) {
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
            Message::Mouse(event) => {
                let count = self.recorder.row_count();
                match self.pointer.mouse(&mut self.view, event, count)? {
                    Mouse::Input(inputs) => {
                        for input in &inputs {
                            self.input(input);
                        }
                    }
                    Mouse::Open(uri) => desktop::open(&uri),
                    Mouse::Selected(text) => return Ok(iced::clipboard::write_primary(text)),
                    Mouse::PastePrimary => {
                        return Ok(iced::clipboard::read_primary().map(Message::Paste));
                    }
                    Mouse::None => {}
                }
            }
            Message::Goto(row) => {
                let count = self.recorder.row_count();
                self.view.goto(row, count)?;
            }
            Message::Resized(size) => {
                let dims = crate::dims_of(size);
                if dims == self.view.dims() {
                    return Ok(Task::none());
                }
                self.shell.resize(dims);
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

    /// A key while quick select shows its labels.
    fn quick_select(&mut self, event: keyboard::Event) -> Task<Message> {
        let keyboard::Event::KeyPressed { key, .. } = event else {
            return Task::none();
        };
        match self.view.quick_select_key(&key) {
            Hint::Copy(text) => return iced::clipboard::write(text),
            Hint::Paste(text) => {
                self.input(&Input::Paste(text));
                self.view.follow();
            }
            Hint::Pending | Hint::Cancelled => {}
        }
        Task::none()
    }

    /// Writes what `input` means to the program to the PTY.
    fn input(&mut self, input: &Input) {
        let mut bytes = Vec::new();
        self.recorder.encode_input(input, &mut bytes);
        self.shell.send(&bytes);
    }
}

fn view(app: &App) -> Element<'_, Message> {
    app.view.view()
}
