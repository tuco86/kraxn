//! The catalog at [`CATALOG_PATH`](crate::CATALOG_PATH): every session a
//! peer may list, then their changes, until the peer leaves.

use std::collections::BTreeMap;
use std::sync::Arc;

use weida::{IncomingTransfer, OutgoingTransfer, PeerIdentity};

use crate::server::{Asked, Context, lock};
use crate::wire::{self, Down, SessionInfo, UP_LIMIT};

/// The catalog stream of `peer`: what it may list, then the differences
/// each change of the server's sessions makes.
pub(crate) async fn serve(
    context: Arc<Context>,
    peer: Option<PeerIdentity>,
    mut from: IncomingTransfer,
    mut to: OutgoingTransfer,
) {
    let writer = async {
        let mut changed = context.catalog.subscribe();
        let mut sent = BTreeMap::new();
        let mut listed = false;
        loop {
            // Marks what this snapshot covers before it reads.
            changed.borrow_and_update();
            let now = {
                let (context, peer) = (Arc::clone(&context), peer.clone());
                match tokio::task::spawn_blocking(move || snapshot(&context, peer.as_ref())).await {
                    Ok(now) => now,
                    Err(_) => return,
                }
            };
            for down in differences(&sent, &now, !listed) {
                if wire::write(&mut to, &down).await.is_err() {
                    return;
                }
            }
            (sent, listed) = (now, true);
            if changed.changed().await.is_err() {
                return;
            }
        }
    };
    // The peer sends nothing yet; its stream ends when it leaves.
    let reader = async { while let Ok(Some(_)) = wire::read_frame(&mut from, UP_LIMIT).await {} };
    tokio::select! {
        () = writer => {}
        () = reader => {}
    }
    let _ = to.finish();
}

/// The sessions `peer` may list, by name.
fn snapshot(context: &Context, peer: Option<&PeerIdentity>) -> BTreeMap<String, SessionInfo> {
    let sessions: Vec<_> = lock(&context.sessions).values().cloned().collect();
    sessions
        .into_iter()
        .filter(|s| (context.authorize)(peer, &s.name, Asked::List).is_some())
        .map(|s| (s.name.clone(), s.info()))
        .collect()
}

/// The frames that take a peer from `sent` to `now`; `first` ends them with
/// `Down::Listed`.
fn differences(
    sent: &BTreeMap<String, SessionInfo>,
    now: &BTreeMap<String, SessionInfo>,
    first: bool,
) -> Vec<Down> {
    let withdrawn = sent
        .keys()
        .filter(|name| !now.contains_key(*name))
        .map(|name| Down::Withdrawn { name: name.clone() });
    let changed = now
        .iter()
        .filter(|(name, info)| sent.get(*name) != Some(info))
        .map(|(_, info)| Down::Session(info.clone()));
    let mut downs: Vec<Down> = withdrawn.chain(changed).collect();
    if first {
        downs.push(Down::Listed);
    }
    downs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(name: &str, title: &str) -> SessionInfo {
        SessionInfo {
            name: name.to_owned(),
            log: None,
            dims: None,
            replays: true,
            title: title.to_owned(),
            icon: String::new(),
            cwd: None,
            user_vars: BTreeMap::new(),
            progress: None,
            controlled: false,
            annotations: BTreeMap::new(),
            finished: None,
        }
    }

    fn sessions(list: &[SessionInfo]) -> BTreeMap<String, SessionInfo> {
        list.iter().map(|s| (s.name.clone(), s.clone())).collect()
    }

    fn names(downs: &[Down]) -> Vec<String> {
        downs
            .iter()
            .map(|d| match d {
                Down::Session(s) => format!("+{}:{}", s.name, s.title),
                Down::Withdrawn { name } => format!("-{name}"),
                Down::Listed => "listed".to_owned(),
                _ => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn a_catalog_sends_everything_once_then_only_what_changed() {
        let empty = BTreeMap::new();
        let first = sessions(&[info("a", "x"), info("b", "y")]);
        assert_eq!(
            names(&differences(&empty, &first, true)),
            ["+a:x", "+b:y", "listed"]
        );
        assert!(differences(&first, &first, false).is_empty());
        let next = sessions(&[info("b", "z"), info("c", "w")]);
        assert_eq!(
            names(&differences(&first, &next, false)),
            ["-a", "+b:z", "+c:w"]
        );
        // An empty catalog is listed too.
        assert_eq!(names(&differences(&empty, &empty, true)), ["listed"]);
    }
}
