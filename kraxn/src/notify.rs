//! Desktop notifications a program asks for: OSC 9 (iTerm2), OSC 777
//! `notify` (rxvt, VTE) and kitty's OSC 99, whose title and body may come in
//! chunks, decoded into `Signal::Notification`.

use serde::{Deserialize, Serialize};

use crate::image::base64_decode;
use crate::term::{Engine, Signal, joined};

/// OSC 99 notifications collected at once; a new one drops the oldest.
const PENDING: usize = 16;
/// The longest title or body an OSC 99 notification collects.
const TEXT_LIMIT: usize = 64 << 10;

/// An OSC 99 notification whose chunks are still coming.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pending {
    title: String,
    body: String,
}

impl Engine {
    /// Reports a notification; without a title the body is the title, and
    /// one without either is no notification.
    pub(crate) fn notify(&mut self, title: String, body: String) {
        let (title, body) = if title.is_empty() {
            (body, String::new())
        } else {
            (title, body)
        };
        if !title.is_empty() {
            self.signals.push(Signal::Notification { title, body });
        }
    }

    /// kitty's OSC 99: `params[1]` holds `key=value` pairs split by `:`,
    /// the rest is the payload. `term` ends a reply.
    pub(crate) fn osc99(&mut self, params: &[&[u8]], term: &[u8]) {
        self.drop_sequence();
        let (mut id, mut done, mut base64, mut part) = (String::new(), true, false, &b"title"[..]);
        let metadata = params.get(1).copied().unwrap_or_default();
        for pair in metadata.split(|&b| b == b':') {
            let Some((key, value)) = pair
                .iter()
                .position(|&b| b == b'=')
                .map(|eq| (&pair[..eq], &pair[eq + 1..]))
            else {
                continue;
            };
            match key {
                b"i" => {
                    id = value
                        .iter()
                        .filter(|b| b.is_ascii_alphanumeric() || b"_-+.".contains(b))
                        .map(|&b| char::from(b))
                        .collect();
                }
                b"d" => done = value != b"0",
                b"e" => base64 = value == b"1",
                b"p" => part = value,
                _ => {}
            }
        }
        if part == b"?" {
            let mut reply = format!("\x1b]99;i={id}:p=?;p=title,body,?:o=always").into_bytes();
            reply.extend_from_slice(term);
            self.answer(&reply);
            return;
        }
        let payload = joined(params, 2);
        let text = if base64 {
            match base64_decode(payload.as_bytes()) {
                Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                None => return,
            }
        } else {
            payload
        };
        let k = match self.state.notifications.iter().position(|(i, _)| *i == id) {
            Some(k) => k,
            None => {
                if self.state.notifications.len() == PENDING {
                    self.state.notifications.remove(0);
                }
                self.state.notifications.push((id, Pending::default()));
                self.state.notifications.len() - 1
            }
        };
        let pending = &mut self.state.notifications[k].1;
        let field = match part {
            b"title" => Some(&mut pending.title),
            b"body" => Some(&mut pending.body),
            _ => None,
        };
        if let Some(field) = field
            && field.len() + text.len() <= TEXT_LIMIT
        {
            field.push_str(&text);
        }
        if done {
            let (_, Pending { title, body }) = self.state.notifications.remove(k);
            self.notify(title, body);
        }
    }
}
