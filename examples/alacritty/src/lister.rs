//! `list ADDRESS`: the sessions a runner or a replica serves, then their
//! changes, one line each, until the server goes away.

use kraxn_weida::{CATALOG_PATH, Catalog, Down};

use crate::net;
use crate::shell;

pub fn main(address: &str) -> Result<(), shell::Error> {
    tokio::runtime::Runtime::new()?.block_on(run(address))
}

async fn run(address: &str) -> Result<(), shell::Error> {
    let runtime = weida::Runtime::new(weida::RuntimeConfig::default())?;
    let requester = net::connect(&runtime, address, CATALOG_PATH).await?;
    let mut catalog = Catalog::open(&runtime, &requester).await?;
    while let Some(down) = catalog.next().await {
        match down {
            Down::Session(s) => {
                let dims = s
                    .dims
                    .map_or("-".into(), |d| format!("{}x{}", d.cols, d.rows));
                let state = match (s.finished, s.controlled) {
                    (Some(_), _) => "ended",
                    (None, true) => "controlled",
                    (None, false) => "open",
                };
                let progress = s
                    .progress
                    .as_deref()
                    .map(String::from_utf8_lossy)
                    .unwrap_or_default();
                println!(
                    "session {} {dims} {state} title={:?} icon={:?} cwd={:?} progress={progress:?} vars={:?} annotations={:?}",
                    s.name,
                    s.title,
                    s.icon,
                    s.cwd.as_deref().unwrap_or(""),
                    s.user_vars,
                    s.annotations,
                );
            }
            Down::Listed => println!("listed"),
            Down::Withdrawn { name } => println!("withdrawn {name}"),
            _ => {}
        }
    }
    Ok(())
}
