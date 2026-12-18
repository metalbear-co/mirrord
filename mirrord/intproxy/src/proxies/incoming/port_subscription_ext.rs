//! Utilities for handling toggleable `steal` feature in [`IncomingProxy`](super::IncomingProxy).

use mirrord_intproxy_protocol::PortSubscription;
use mirrord_protocol::{
    ClientMessage, Port,
    tcp::{LayerTcp, LayerTcpSteal, MIRROR_HTTP_FILTER_VERSION, MirrorType, StealType},
};

/// Retrieves subscribed port from the given [`StealType`].
fn get_port(steal_type: &StealType) -> Port {
    match steal_type {
        StealType::All(port) => *port,
        StealType::FilteredHttp(port, _) => *port,
        StealType::FilteredHttpEx(port, _) => *port,
    }
}

/// Trait for [`PortSubscription`] that handles differences in [`mirrord_protocol::tcp`] between the
/// `steal` and the `mirror` flow. Allows to unify logic for both flows.
pub trait PortSubscriptionExt {
    /// Returns the subscribed port.
    fn port(&self) -> Port;

    /// Returns a subscribe request to be sent to the agent, [`None`] for
    /// [`PortSubscription::ShareOnly`], which the agent never sees.
    fn agent_subscribe(&self, protocol_version: Option<&semver::Version>) -> Option<ClientMessage>;

    /// Returns an unsubscribe request to be sent to the agent, [`None`] for
    /// [`PortSubscription::ShareOnly`].
    fn wrap_agent_unsubscribe(&self) -> Option<ClientMessage>;

    /// The mode the session monitor shows for this subscription, and for each request or
    /// connection it takes. The session monitor replaces a port's mode with that of its latest
    /// hit, so a hit must report the subscription's mode, not the channel it came on.
    fn monitor_mode(&self) -> &'static str;
}

impl PortSubscriptionExt for PortSubscription {
    fn port(&self) -> Port {
        match self {
            Self::Mirror(mirror_type) => mirror_type.get_port(),
            Self::Steal(steal_type) => get_port(steal_type),
            Self::ShareOnly(port) => *port,
        }
    }

    fn monitor_mode(&self) -> &'static str {
        match self {
            Self::Steal(..) => "steal",
            Self::Mirror(..) => "mirror",
            Self::ShareOnly(..) => "share-only",
        }
    }

    /// [`LayerTcp::PortSubscribe`], [`LayerTcp::PortSubscribeFilteredHttp`], or
    /// [`LayerTcpSteal::PortSubscribe`].
    fn agent_subscribe(&self, protocol_version: Option<&semver::Version>) -> Option<ClientMessage> {
        let message = match self {
            Self::Mirror(mirror_type) => match mirror_type {
                MirrorType::FilteredHttp(port, filter) => {
                    // Check if the agent supports filtered HTTP mirroring
                    if protocol_version
                        .is_some_and(|version| MIRROR_HTTP_FILTER_VERSION.matches(version))
                    {
                        ClientMessage::Tcp(LayerTcp::PortSubscribeFilteredHttp(
                            *port,
                            filter.clone(),
                        ))
                    } else {
                        // For older agents or when protocol version is unknown, fall back to
                        // regular mirroring without filter
                        tracing::warn!(
                            ?protocol_version,
                            "Negotiated mirrord-protocol version does not allow for using an HTTP filter when mirroring incoming traffic. \
                            The filter will be ignored."
                        );
                        ClientMessage::Tcp(LayerTcp::PortSubscribe(*port))
                    }
                }
                MirrorType::All(_) => {
                    ClientMessage::Tcp(LayerTcp::PortSubscribe(mirror_type.get_port()))
                }
            },
            Self::Steal(steal_type) => {
                ClientMessage::TcpSteal(LayerTcpSteal::PortSubscribe(steal_type.clone()))
            }
            Self::ShareOnly(..) => return None,
        };
        Some(message)
    }

    /// [`LayerTcp::PortUnsubscribe`] or [`LayerTcpSteal::PortUnsubscribe`].
    fn wrap_agent_unsubscribe(&self) -> Option<ClientMessage> {
        match self {
            Self::Mirror(mirror_type) => Some(ClientMessage::Tcp(LayerTcp::PortUnsubscribe(
                mirror_type.get_port(),
            ))),
            Self::Steal(steal_type) => Some(ClientMessage::TcpSteal(
                LayerTcpSteal::PortUnsubscribe(get_port(steal_type)),
            )),
            Self::ShareOnly(..) => None,
        }
    }
}
