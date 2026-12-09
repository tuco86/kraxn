//! `view ADDRESS`: a window on session `main` of a runner or a replica
//! server. History comes page by page from the server; input, the pane's
//! size and clipboard answers go back.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use iced::futures::executor::block_on;
use iced::{Element, Event, Subscription, Task, event, keyboard, window};
use iced_kraxn::{Action, History, Terminal};
use kraxn::{Input, KeyKind, Target, clipboard_reply};
use kraxn_weida::{Access, Down, Up, VIEW_PATH, View};
use tokio::sync::mpsc::UnboundedSender;

use crate::clipboard;
use crate::desktop;
use crate::keys;
use crate::net;
use crate::shell::{self, START};

/// Rows asked of the server, and those that arrived.
struct Remote {
    up: UnboundedSender<Up>,
    next: u64,
    asked: HashMap<u64, Range<u64>>,
    waiting: HashSet<(u64, u64)>,
    arrived: HashMap<(u64, u64), Vec<u8>>,
}

impl History for Remote {
    fn rows(&mut self, range: Range<u64>, _: &Target) -> kraxn::Result<Option<Vec<u8>>> {
        let key = (range.start, range.end);
        if let Some(bytes) = self.arrived.remove(&key) {
            return Ok(Some(bytes));
        }
        if self.waiting.insert(key) {
            self.next += 1;
            self.asked.insert(self.next, range.clone());
            let _ = self.up.send(Up::Rows {
                id: self.next,
                range,
            });
        }
        Ok(None)
    }
}

impl Remote {
    fn arrived(&mut self, id: u64, bytes: Vec<u8>) {
        if let Some(range) = self.asked.remove(&id) {
            let key = (range.start, range.end);
            self.waiting.remove(&key);
            self.arrived.insert(key, bytes);
        }
    }
}

struct App {
    _runtime: weida::Runtime,
    _requester: weida::Requester,
    up: UnboundedSender<Up>,
    view: Option<Terminal<Remote>>,
    /// The log's history rows: ED 3 erased those before the start.
    rows: Range<u64>,
    controls: bool,
    focused: bool,
}

#[derive(Debug, Clone)]
enum Message {
    Down(Down),
    Ended,
    Term(Action),
    /// One of the window's shortcuts, which the terminal left alone.
    Shortcut(keyboard::Key),
    /// A clipboard read and the clipboard's text.
    Clipboard(Vec<u8>, Option<String>),
    Focus(bool),
    /// Shows row N of the log at the top.
    Goto(u64),
}

pub fn main(address: String) -> iced::Result {
    let boot = move || {
        start(&address).unwrap_or_else(|e| {
            eprintln!("kraxn-alacritty: {e}");
            std::process::exit(1)
        })
    };
    let app = iced::application(boot, update, view)
        .title(|app: &App| {
            let control = if app.controls { "" } else { " (viewing)" };
            let progress = app.view.as_ref().and_then(Terminal::progress);
            crate::titled(progress, &format!("kraxn-alacritty{control}"))
        })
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

fn start(address: &str) -> Result<(App, Task<Message>), shell::Error> {
    let runtime = weida::Runtime::owned(weida::RuntimeConfig::default())?;
    // weida 0.1.0-alpha.17 dials an AF_UNIX socket with tokio's net types,
    // which need the reactor's context.
    let (requester, view) = {
        let _reactor = runtime.exec().enter();
        let requester = block_on(net::connect(&runtime, address, VIEW_PATH))?;
        let size = Some((START, shell::info()));
        let view = block_on(View::join(
            &runtime,
            &requester,
            "main",
            Target::NATIVE,
            0,
            size,
            Access::Control,
        ))?;
        (requester, view)
    };
    let up = view.sender();
    let downs = iced::futures::stream::unfold(view, |mut view| async move {
        view.next().await.map(|down| (Message::Down(down), view))
    });
    let ended = iced::futures::stream::once(async { Message::Ended });
    let app = App {
        _runtime: runtime,
        _requester: requester,
        up,
        view: None,
        rows: 0..0,
        controls: false,
        focused: true,
    };
    Ok((
        app,
        Task::stream(iced::futures::StreamExt::chain(downs, ended)),
    ))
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
            Message::Down(down) => return self.down(down),
            Message::Ended => {
                eprintln!("kraxn-alacritty: the server ended the session");
                return Ok(iced::exit());
            }
            Message::Term(action) => return self.action(action),
            Message::Shortcut(key) => match key.as_ref() {
                keyboard::Key::Named(keyboard::key::Named::Home) => {
                    return self.handle(Message::Goto(0));
                }
                keyboard::Key::Named(keyboard::key::Named::Space) => {
                    if let Some(view) = &mut self.view {
                        view.quick_select();
                    }
                }
                _ => {}
            },
            Message::Clipboard(query, text) => {
                let text = text.unwrap_or_default();
                self.send(Up::ClipboardReply(clipboard_reply(&query, text.as_bytes())));
            }
            Message::Goto(row) => {
                if let Some(view) = &mut self.view {
                    view.goto(row, self.rows.end)?;
                }
            }
            Message::Focus(focused) => {
                self.focused = focused;
                self.send(Up::Input(Input::Focus(focused)));
            }
        }
        Ok(Task::none())
    }

    /// What the user did in the terminal.
    fn action(&mut self, action: Action) -> kraxn::Result<Task<Message>> {
        let Some(view) = &mut self.view else {
            return Ok(Task::none());
        };
        match action {
            Action::Input(input) => {
                let typed = match &input {
                    Input::Key(key) => key.kind != KeyKind::Release,
                    Input::Paste(_) => true,
                    _ => false,
                };
                if typed {
                    view.follow();
                }
                self.send(Up::Input(input));
            }
            Action::Scroll(lines) => view.scroll(lines, self.rows.end)?,
            Action::Resize(dims, info) => {
                view.set_info(info.clone());
                self.send(Up::Size(dims, info));
            }
            Action::Copy(text) => return Ok(iced::clipboard::write(text)),
            Action::OpenLink(uri) => desktop::open(&uri),
            // The window has the keyboard while it has the focus.
            Action::Focused(_) => {}
            Action::TakeControl => self.send(Up::TakeControl),
            Action::ReleaseControl => self.send(Up::ReleaseControl),
        }
        Ok(Task::none())
    }

    fn down(&mut self, down: Down) -> kraxn::Result<Task<Message>> {
        match down {
            Down::Restore {
                bytes, dims, rows, ..
            } => {
                let view = match &mut self.view {
                    Some(view) => {
                        view.restore(&bytes, dims);
                        view
                    }
                    None => {
                        let remote = Remote {
                            up: self.up.clone(),
                            next: 0,
                            asked: HashMap::new(),
                            waiting: HashSet::new(),
                            arrived: HashMap::new(),
                        };
                        let view =
                            Terminal::new(&bytes, dims, remote, Target::NATIVE, shell::info());
                        self.view.insert(view)
                    }
                };
                view.set_history_start(rows.start);
                self.rows = rows;
            }
            Down::Live { bytes, rows } => {
                if let Some(view) = &mut self.view {
                    view.set_history_start(rows.start);
                    view.feed(&bytes, rows.end)?;
                }
                self.rows = rows;
            }
            Down::Resize(dims) => {
                if let Some(view) = &mut self.view {
                    view.resize(dims, self.rows.end)?;
                }
            }
            Down::Rows { id, bytes, .. } => {
                if let Some(view) = &mut self.view {
                    view.history().arrived(id, bytes);
                    view.refresh(self.rows.end)?;
                }
            }
            Down::Control(controls) => self.controls = controls,
            Down::ClipboardRead(query) => {
                return Ok(clipboard::read(&query)
                    .map(move |text| Message::Clipboard(query.clone(), text)));
            }
            Down::ClipboardWrite(sequence) => return Ok(clipboard::write(&sequence)),
            Down::Notification { title, body } => desktop::notify(&title, &body),
            Down::Lagged => {
                eprintln!("kraxn-alacritty: fell behind the session");
                return Ok(iced::exit());
            }
            Down::Refused(refusal) => {
                eprintln!("kraxn-alacritty: the server refused: {refusal:?}");
                return Ok(iced::exit());
            }
            _ => {}
        }
        Ok(Task::none())
    }

    fn send(&self, up: Up) {
        let _ = self.up.send(up);
    }
}

fn view(app: &App) -> Element<'_, Message> {
    match &app.view {
        Some(view) => view
            .view()
            .font_size(crate::FONT_SIZE)
            .focused(app.focused)
            .controlling(app.controls)
            .reserved(keys::reserved)
            .on_action(Message::Term)
            .into(),
        None => iced::widget::text("joining...").into(),
    }
}
