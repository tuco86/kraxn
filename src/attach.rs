//! Which size and terminal info a session shared by several terminals uses.

use crate::term::{Dimensions, TerminalInfo};

/// How the effective size follows the attached terminals. New variants may
/// come in minor versions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SizePolicy {
    /// The terminal attached first, like screen.
    #[default]
    FirstAttached,
    /// The terminal active last, like tmux.
    Latest,
    /// The smallest width and the smallest height among all terminals.
    Smallest,
    /// The largest width and the largest height among all terminals.
    Largest,
    /// A fixed size, whatever is attached.
    Manual(Dimensions),
}

#[derive(Clone, Debug)]
struct Attached {
    id: u64,
    dims: Dimensions,
    info: TerminalInfo,
    active_at: u64,
}

/// The terminals attached to one session, in attach order, and the policy
/// that picks the effective size and [`TerminalInfo`] among them.
///
/// The host applies [`Attachments::effective`] through `Recorder::resize`
/// and `Recorder::set_terminal`. A host whose panes keep their size
/// independent of the attached terminals (many tabs of one size, of which
/// only the active ones render) uses [`SizePolicy::Manual`].
#[derive(Clone, Debug, Default)]
pub struct Attachments {
    policy: SizePolicy,
    terminals: Vec<Attached>,
}

impl Attachments {
    pub fn new(policy: SizePolicy) -> Attachments {
        Attachments {
            policy,
            terminals: Vec::new(),
        }
    }

    pub fn set_policy(&mut self, policy: SizePolicy) {
        self.policy = policy;
    }

    /// Attaches a terminal, active at `at_micros`. A known id is updated in
    /// place and keeps its position.
    pub fn attach(&mut self, id: u64, dims: Dimensions, info: TerminalInfo, at_micros: u64) {
        let attached = Attached {
            id,
            dims,
            info,
            active_at: at_micros,
        };
        match self.terminals.iter_mut().find(|t| t.id == id) {
            Some(t) => *t = attached,
            None => self.terminals.push(attached),
        }
    }

    /// A terminal's new size or info; an unknown id is ignored.
    pub fn update(&mut self, id: u64, dims: Dimensions, info: TerminalInfo) {
        if let Some(t) = self.terminals.iter_mut().find(|t| t.id == id) {
            (t.dims, t.info) = (dims, info);
        }
    }

    /// Input from a terminal; an unknown id is ignored.
    pub fn activity(&mut self, id: u64, at_micros: u64) {
        if let Some(t) = self.terminals.iter_mut().find(|t| t.id == id) {
            t.active_at = at_micros;
        }
    }

    pub fn detach(&mut self, id: u64) {
        self.terminals.retain(|t| t.id != id);
    }

    /// The terminal active last; the later attached one on a tie.
    fn latest(&self) -> Option<&Attached> {
        self.terminals
            .iter()
            .enumerate()
            .max_by_key(|(k, t)| (t.active_at, *k))
            .map(|(_, t)| t)
    }

    /// The size and info the session should use; `None` without terminals
    /// unless the policy is `Manual`.
    pub fn effective(&self) -> Option<(Dimensions, TerminalInfo)> {
        let Some(latest) = self.latest() else {
            return match self.policy {
                SizePolicy::Manual(d) => Some((d, TerminalInfo::default())),
                _ => None,
            };
        };
        let per_axis = |pick: fn(u16, u16) -> u16| {
            self.terminals
                .iter()
                .map(|t| t.dims)
                .reduce(|a, b| Dimensions {
                    cols: pick(a.cols, b.cols),
                    rows: pick(a.rows, b.rows),
                })
                .expect("a latest terminal exists")
        };
        let (dims, info) = match self.policy {
            SizePolicy::FirstAttached => {
                let first = &self.terminals[0];
                (first.dims, &first.info)
            }
            SizePolicy::Latest => (latest.dims, &latest.info),
            SizePolicy::Smallest => (per_axis(u16::min), &latest.info),
            SizePolicy::Largest => (per_axis(u16::max), &latest.info),
            SizePolicy::Manual(d) => (d, &latest.info),
        };
        Some((dims, info.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::tests::dims;

    fn info(cell_width: u16) -> TerminalInfo {
        TerminalInfo {
            cell_width,
            ..TerminalInfo::default()
        }
    }

    #[test]
    fn the_first_attached_wins_until_it_detaches() {
        let mut a = Attachments::default();
        assert_eq!(a.effective(), None);
        a.attach(1, dims(80, 24), info(8), 1);
        a.attach(2, dims(120, 40), info(9), 2);
        a.activity(2, 3);
        assert_eq!(a.effective(), Some((dims(80, 24), info(8))));
        a.detach(1);
        assert_eq!(a.effective(), Some((dims(120, 40), info(9))));
    }

    #[test]
    fn latest_follows_activity() {
        let mut a = Attachments::new(SizePolicy::Latest);
        a.attach(1, dims(80, 24), info(8), 1);
        a.attach(2, dims(120, 40), info(9), 2);
        assert_eq!(a.effective(), Some((dims(120, 40), info(9))));
        a.activity(1, 3);
        assert_eq!(a.effective(), Some((dims(80, 24), info(8))));
    }

    #[test]
    fn smallest_and_largest_work_per_axis() {
        let mut a = Attachments::new(SizePolicy::Smallest);
        a.attach(1, dims(80, 50), info(8), 1);
        a.attach(2, dims(120, 30), info(9), 1);
        assert_eq!(a.effective(), Some((dims(80, 30), info(9))));
        a.set_policy(SizePolicy::Largest);
        assert_eq!(a.effective(), Some((dims(120, 50), info(9))));
    }

    #[test]
    fn manual_without_terminals_uses_the_default_info() {
        let mut a = Attachments::new(SizePolicy::Manual(dims(100, 30)));
        assert_eq!(
            a.effective(),
            Some((dims(100, 30), TerminalInfo::default()))
        );
        a.attach(1, dims(80, 24), info(8), 1);
        assert_eq!(a.effective(), Some((dims(100, 30), info(8))));
    }
}
