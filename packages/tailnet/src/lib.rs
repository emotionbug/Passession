//! Process-local Tailscale. Transports consume a proxy handle without starting
//! or linking a node. GUI owners enable `node` and run blocking work off-thread.
#[cfg(feature = "node")]
mod native;
#[cfg(feature = "node")]
mod node;
#[cfg(feature = "node")]
pub use node::*;

use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

struct ProxyInner {
    endpoint: SocketAddr,
    username: String,
    password: Zeroizing<String>,
    generation: u64,
    cancelled: CancellationToken,
}
#[derive(Clone)]
pub struct Proxy(Arc<ProxyInner>);
impl fmt::Debug for Proxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Proxy")
            .field("generation", &self.generation())
            .field("valid", &self.is_valid())
            .finish_non_exhaustive()
    }
}
impl Proxy {
    pub fn endpoint(&self) -> SocketAddr {
        self.0.endpoint
    }
    pub fn username(&self) -> &str {
        &self.0.username
    }
    pub fn password(&self) -> &str {
        &self.0.password
    }
    pub fn generation(&self) -> u64 {
        self.0.generation
    }
    pub fn is_valid(&self) -> bool {
        !self.0.cancelled.is_cancelled()
    }
    pub async fn invalidated(&self) {
        self.0.cancelled.cancelled().await
    }
    /// An unreachable loopback route for embedders' tests; cancelling `node` closes it.
    #[cfg(feature = "test-support")]
    pub fn unconnected(node: CancellationToken) -> Self {
        Self(Arc::new(ProxyInner {
            endpoint: SocketAddr::from(([127, 0, 0, 1], 9)),
            username: String::new(),
            password: Zeroizing::new(String::new()),
            generation: 0,
            cancelled: node,
        }))
    }
}
