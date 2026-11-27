//! `serve UPSTREAM LISTEN STORE`: a replica of the runner's session `main`,
//! served as `main` to viewers and further replicas. Prints the address to
//! join at.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use gmerkt::{Replica, SizePolicy};
use gmerkt_fs::DirStore;
use gmerkt_weida::{Access, REPLICATE_PATH, Server, follow};

use crate::net;
use crate::shell;

pub fn main(upstream: &str, listen: &str, store: PathBuf) -> Result<(), shell::Error> {
    tokio::runtime::Runtime::new()?.block_on(run(upstream, listen, store))
}

async fn run(upstream: &str, listen: &str, store: PathBuf) -> Result<(), shell::Error> {
    let runtime = weida::Runtime::new(weida::RuntimeConfig::default())?;
    let listener = runtime.listener();
    let server = Server::new(&runtime, &listener, |_, _| Some(Access::Control))?;
    let bound = net::bind(&listener, listen).await?;
    println!("{}", bound.base);
    let replica = Arc::new(Mutex::new(Replica::open(DirStore::new(store))?));
    let requester = net::connect(&runtime, upstream, REPLICATE_PATH).await?;
    let mut following = follow(
        &server,
        "main",
        replica,
        requester,
        "main",
        SizePolicy::FirstAttached,
    );
    match following.ended().await {
        Some(e) => Err(e.into()),
        None => Ok(()),
    }
}
