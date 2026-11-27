//! Where the processes meet: `unix:PATH` for a socket, `HOST:PORT` for QUIC
//! with a key generated at start, named in the address clients get.

use std::any::Any;
use std::net::SocketAddr;

use weida::{Identity, Listener, Requester, Runtime, Trust};

use crate::shell::Error;

/// A binding, kept alive, and the address it serves under, without a path.
pub struct Bound {
    _binding: Box<dyn Any + Send>,
    pub base: String,
}

pub async fn bind(listener: &Listener, spec: &str) -> Result<Bound, Error> {
    if let Some(path) = spec.strip_prefix("unix:") {
        let binding = listener.bind_unix(path)?;
        return Ok(Bound {
            _binding: Box::new(binding),
            base: format!("weida+unix://{}", percent(path)),
        });
    }
    let addr: SocketAddr = spec.parse()?;
    let identity = Identity::generate()?;
    let fingerprint = identity.fingerprint()?;
    let binding = listener.bind_quic(addr, identity).await?;
    let addr = binding.local_addr();
    Ok(Bound {
        _binding: Box::new(binding),
        base: format!("weida://{fingerprint}@{addr}"),
    })
}

/// A requester connected to endpoint `path` of the server at `base`, which
/// it trusts by the key its address names.
pub async fn connect(runtime: &Runtime, base: &str, path: &str) -> Result<Requester, Error> {
    let requester = runtime.requester(Trust::by_address());
    requester.connect(&format!("{base}{path}")).await?;
    Ok(requester)
}

/// A socket path as an address authority: every byte but `A-Za-z0-9._-`
/// percent-encoded.
fn percent(path: &str) -> String {
    let mut out = String::new();
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
