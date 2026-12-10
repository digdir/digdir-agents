//! Client-owned connections to ports in agents' guests, each made through agentd with [`Client::dial`].
//!
//! Port forwards follow the k9s model: they live in the client process, accept connections on a local listener, and
//! have agentd connect each one to the guest. They end when the process exits or the forward is stopped.
//! [`relay_guest_port`] is the single-connection form behind `agentctl ssh-proxy`, relayed over a pair of byte streams
//! such as the process's standard input and output.

use std::{cell::RefCell, net::IpAddr, rc::Rc};

use tokio::net::TcpListener;

use crate::{
    Error,
    control_api::{Client, DialTarget},
    sandbox::Assignment,
};

/// One requested local-to-guest port mapping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ForwardSpec {
    /// Local interface address accepting connections.
    pub address: IpAddr,
    /// Local port to bind; zero selects an ephemeral port.
    pub local_port: u16,
    /// Guest port that receives forwarded connections.
    pub guest_port: u16,
}

impl ForwardSpec {
    /// Parses `GUEST`, `LOCAL:GUEST`, or `ADDRESS:LOCAL:GUEST`.
    ///
    /// An empty local port (`:GUEST`) selects an ephemeral local port.
    ///
    /// # Errors
    ///
    /// Returns a message describing the malformed mapping.
    pub fn parse(text: &str) -> Result<Self, String> {
        let parts = text.split(':').collect::<Vec<_>>();
        let (address, local, guest) = match parts.as_slice() {
            [guest] => (None, *guest, *guest),
            [local, guest] => (None, *local, *guest),
            [address, local, guest] => (Some(*address), *local, *guest),
            _ => return Err(format!("{text:?} is not GUEST, LOCAL:GUEST, or ADDRESS:LOCAL:GUEST")),
        };
        let address = match address {
            None => IpAddr::from([127, 0, 0, 1]),
            Some(text) => text
                .parse::<IpAddr>()
                .map_err(|_| format!("{text:?} is not a local IP address"))?,
        };
        let local_port = if local.is_empty() { 0 } else { parse_port(local)? };
        let guest_port = parse_port(guest)?;
        if guest_port == 0 {
            return Err("guest port must not be zero".into());
        }
        Ok(Self {
            address,
            local_port,
            guest_port,
        })
    }
}

fn parse_port(text: &str) -> Result<u16, String> {
    text.parse::<u16>().map_err(|_| format!("{text:?} is not a port"))
}

/// One running forward with its local listener task.
pub struct PortForward {
    spec: ForwardSpec,
    agent: String,
    assignment: Assignment,
    local: std::net::SocketAddr,
    task: tokio::task::JoinHandle<()>,
    status: Rc<RefCell<Option<String>>>,
}

impl PortForward {
    /// Binds the local listener and has agentd connect each connection it accepts to the guest of the agent `agent`,
    /// until stopped. `assignment` is the sandbox the agent had when the forward started. Connections reach only that
    /// sandbox, so an agent made again under the same name gets none, and [`Self::assignment`] returns it, so a client
    /// can stop such a forward.
    ///
    /// # Errors
    ///
    /// Returns an error when the local address cannot be bound.
    pub async fn start(
        client: Client,
        agent: String,
        assignment: Assignment,
        spec: ForwardSpec,
    ) -> Result<Self, Error> {
        let listener = TcpListener::bind((spec.address, spec.local_port))
            .await
            .map_err(Error::from)?;
        let local = listener.local_addr().map_err(Error::from)?;
        let status = Rc::new(RefCell::new(None));
        let task = tokio::task::spawn_local(accept_loop(
            client,
            agent.clone(),
            assignment.id().cloned(),
            spec.guest_port,
            listener,
            Rc::clone(&status),
        ));
        Ok(Self {
            spec,
            agent,
            assignment,
            local,
            task,
            status,
        })
    }

    /// Returns the requested mapping.
    #[must_use]
    pub const fn spec(&self) -> &ForwardSpec {
        &self.spec
    }

    /// Returns the agent the forward connects to.
    #[must_use]
    pub fn agent(&self) -> &str {
        &self.agent
    }

    /// Returns the sandbox the agent had when the forward started.
    #[must_use]
    pub const fn assignment(&self) -> &Assignment {
        &self.assignment
    }

    /// Returns the bound local address, with any ephemeral port resolved.
    #[must_use]
    pub const fn local_address(&self) -> std::net::SocketAddr {
        self.local
    }

    /// Returns the most recent connection failure, when one occurred.
    #[must_use]
    pub fn status(&self) -> Option<String> {
        self.status.borrow().clone()
    }

    /// Reports whether the listener task has ended and stopped serving.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.task.is_finished()
    }

    /// Whether the forward dials the sandbox the agent named `agent` has now, among `agents`. An agent whose sandbox
    /// is not materialized yet keeps what it has.
    #[must_use]
    pub fn dials_current_sandbox(&self, agents: &[crate::Agent], agent: &str) -> bool {
        agents.iter().any(|listed| {
            listed.metadata.name == agent
                && listed
                    .status
                    .sandbox
                    .as_ref()
                    .and_then(Assignment::id)
                    .is_none_or(|id| Some(id) == self.assignment.id())
        })
    }

    /// Stops the listener and drops in-flight relays.
    pub fn stop(&self) {
        self.task.abort();
    }
}

impl Drop for PortForward {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Connects each connection `listener` accepts to `guest_port` in the agent `agent`'s guest, while the agent runs in
/// `sandbox`, the one it ran in when the forward started. Another agent of the same name is another guest.
async fn accept_loop(
    client: Client,
    agent: String,
    sandbox: Option<::sandbox::SandboxId>,
    guest_port: u16,
    listener: TcpListener,
    status: Rc<RefCell<Option<String>>>,
) {
    let client = Rc::new(client);
    // Relays live in the accept task's JoinSet, so aborting the accept task drops the set and aborts every in-flight
    // connection with it.
    let mut relays = tokio::task::JoinSet::new();
    loop {
        while relays.try_join_next().is_some() {}
        let mut stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(error) => {
                *status.borrow_mut() = Some(format!("accept failed: {error}"));
                return;
            }
        };
        let client = Rc::clone(&client);
        let agent = agent.clone();
        let sandbox = sandbox.clone();
        let status = Rc::clone(&status);
        // Connecting waits for agentd and the guest, which must not hold up the next connection.
        relays.spawn_local(async move {
            let relayed = async {
                let mut guest = client
                    .dial(&agent, DialTarget::Tcp { port: guest_port }, sandbox.as_ref())
                    .await?;
                *status.borrow_mut() = None;
                tokio::io::copy_bidirectional(&mut stream, &mut guest).await?;
                Ok::<(), Error>(())
            };
            if let Err(error) = relayed.await {
                *status.borrow_mut() = Some(error.to_string());
            }
        });
    }
}

/// Has agentd connect to `guest_port` in the guest of the agent `agent`, and relays the connection over `reader` and
/// `writer` until both ways have ended, passing on the end of each as it comes.
///
/// # Errors
///
/// Returns an error when the agent cannot be reached, the guest refuses the connection, or the relay fails.
pub async fn relay_guest_port<R, W>(
    client: &Client,
    agent: &str,
    guest_port: u16,
    reader: R,
    writer: W,
) -> Result<(), Error>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut guest = client.dial(agent, DialTarget::Tcp { port: guest_port }, None).await?;
    tokio::io::copy_bidirectional(&mut tokio::io::join(reader, writer), &mut guest).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use super::*;

    #[test]
    fn specs_follow_kubectl_shapes() {
        assert_eq!(
            ForwardSpec::parse("80").expect("guest-only spec"),
            ForwardSpec {
                address: IpAddr::from([127, 0, 0, 1]),
                local_port: 80,
                guest_port: 80,
            }
        );
        assert_eq!(
            ForwardSpec::parse("9090:80").expect("local and guest spec"),
            ForwardSpec {
                address: IpAddr::from([127, 0, 0, 1]),
                local_port: 9090,
                guest_port: 80,
            }
        );
        assert_eq!(
            ForwardSpec::parse("0.0.0.0:80:80").expect("address spec"),
            ForwardSpec {
                address: IpAddr::from([0, 0, 0, 0]),
                local_port: 80,
                guest_port: 80,
            }
        );
        assert_eq!(
            ForwardSpec::parse(":80").expect("ephemeral local port"),
            ForwardSpec {
                address: IpAddr::from([127, 0, 0, 1]),
                local_port: 0,
                guest_port: 80,
            }
        );
        assert!(ForwardSpec::parse("web:80").is_err());
        assert!(ForwardSpec::parse("1:2:3:4").is_err());
        assert!(ForwardSpec::parse("8080:0").is_err());
    }
}
