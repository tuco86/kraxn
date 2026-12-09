//! `run LISTEN STORE`: the shell and its recorder without a window, serving
//! session `main` to viewers and replicas. Prints the address to join at.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use kraxn::{Input, Output, Signal, SizePolicy};
use kraxn_weida::{Access, Event, Server};
use tokio::sync::mpsc;

use crate::net;
use crate::shell::{self, START, Shell, now};

pub fn main(listen: &str, store: PathBuf) -> Result<(), shell::Error> {
    tokio::runtime::Runtime::new()?.block_on(run(listen, store))
}

async fn run(listen: &str, store: PathBuf) -> Result<(), shell::Error> {
    let runtime = weida::Runtime::new(weida::RuntimeConfig::default())?;
    let listener = runtime.listener();
    // The example lets everyone in.
    let server = Server::new(&runtime, &listener, |_, _, _| Some(Access::Control))?;
    let bound = net::bind(&listener, listen).await?;
    println!("{}", bound.base);

    let recorder = Arc::new(Mutex::new(shell::recorder(&store)?));
    let mut session = server.publish("main", Arc::clone(&recorder), SizePolicy::FirstAttached);
    let (tx, mut pty) = mpsc::unbounded_channel();
    let mut shell = Shell::spawn(START, move |bytes| tx.send(bytes).is_ok())?;
    let mut out = Output::default();
    let lock = || recorder.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        tokio::select! {
            bytes = pty.recv() => {
                let Some(Some(bytes)) = bytes else { return Ok(()) };
                let (from, rows) = {
                    let mut recorder = lock();
                    let from = recorder.position();
                    recorder.output(now(), &bytes, &mut out)?;
                    (from, recorder.history_start()..recorder.row_count())
                };
                session.output(from, &out, rows);
                shell.send(&out.reply);
                for signal in out.signals.drain(..) {
                    match signal {
                        Signal::ClipboardRead { bytes } => session.clipboard_read(&bytes),
                        Signal::ClipboardWrite { bytes } => session.clipboard_write(&bytes),
                        Signal::Notification { title, body } => session.notify(&title, &body),
                        _ => {}
                    }
                }
            }
            Some(event) = session.event() => match event {
                Event::Input(input) => {
                    let mut bytes = Vec::new();
                    {
                        let mut recorder = lock();
                        if let Input::Focus(focused) = input {
                            recorder.focus(now(), focused)?;
                        }
                        recorder.encode_input(&input, &mut bytes);
                    }
                    shell.send(&bytes);
                }
                Event::Size(dims, info) => {
                    {
                        let mut recorder = lock();
                        // The cell size may change alone: the PTY reports it.
                        shell.resize(dims.unwrap_or(recorder.dims()), &info);
                        if let Some(dims) = dims.filter(|&d| d != recorder.dims()) {
                            recorder.resize(now(), dims)?;
                            session.resized(dims);
                        }
                        recorder.set_terminal(now(), info)?;
                    }
                    session.changed();
                }
                Event::Reply(bytes) => shell.send(&bytes),
                Event::Replicated { rows, .. } => eprintln!("replicated before row {rows}"),
                _ => {}
            },
        }
    }
}
