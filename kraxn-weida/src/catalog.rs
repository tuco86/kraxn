//! The catalog at [`CATALOG_PATH`](crate::CATALOG_PATH): every session a
//! peer may list, then their changes, until the peer leaves.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

use tokio::io::AsyncWriteExt;
use weida::PeerIdentity;

use crate::server::{Asked, Context, Gate, Reader, Shared, Writer, lock};
use crate::wire::{self, Down, SessionInfo, UP_LIMIT};

/// What a catalog stream last made of a session: which one, at which
/// version, and what it lists of it (`None`: the peer may not list it).
struct Known {
    session: Weak<Shared>,
    version: u64,
    info: Option<SessionInfo>,
}

/// The catalog stream of `peer`: what it may list, then the differences
/// each change of the server's sessions makes.
pub(crate) async fn serve(
    context: Arc<Context>,
    peer: Option<PeerIdentity>,
    gate: Gate,
    mut from: Reader,
    mut to: Writer,
) {
    let writer = async {
        let mut changed = context.catalog.subscribe();
        let mut known = BTreeMap::new();
        let mut sent = BTreeMap::new();
        let mut listed = false;
        loop {
            // Marks what this snapshot covers before it reads.
            changed.borrow_and_update();
            let now = {
                let (context, peer) = (Arc::clone(&context), peer.clone());
                let read = tokio::task::spawn_blocking(move || {
                    let now = snapshot(&context, gate, peer.as_ref(), &mut known);
                    (now, known)
                });
                match read.await {
                    Ok((now, read)) => {
                        known = read;
                        now
                    }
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
    let _ = to.shutdown().await;
}

/// The sessions `peer` may list, by name. Only sessions that are new or
/// changed since `known` are asked about and read again.
fn snapshot(
    context: &Context,
    gate: Gate,
    peer: Option<&PeerIdentity>,
    known: &mut BTreeMap<String, Known>,
) -> BTreeMap<String, SessionInfo> {
    let sessions: Vec<_> = lock(&context.sessions).values().cloned().collect();
    let names: BTreeSet<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
    known.retain(|name, _| names.contains(name.as_str()));
    for session in &sessions {
        let version = session.version.load(Ordering::Relaxed);
        if let Some(k) = known.get(&session.name)
            && std::ptr::eq(k.session.as_ptr(), Arc::as_ptr(session))
            && k.version == version
        {
            continue;
        }
        let info = gate
            .admit(context, peer, &session.name, Asked::List)
            .is_some()
            .then(|| session.info());
        known.insert(
            session.name.clone(),
            Known {
                session: Arc::downgrade(session),
                version,
                info,
            },
        );
    }
    known
        .iter()
        .filter_map(|(name, k)| Some((name.clone(), k.info.clone()?)))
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
