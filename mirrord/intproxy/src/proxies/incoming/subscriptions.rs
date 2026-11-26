use std::collections::{HashMap, hash_map::Entry};

use futures::future::Either;
use mirrord_intproxy_protocol::{
    IncomingResponse, LayerId, ListeningOn, MessageId, PortSubscribe, PortUnsubscribe,
    ProxyToLayerMessage,
};
use mirrord_protocol::{BlockedAction, ClientMessage, Port, RemoteResult, ResponseError};
use semver::Version;
use tracing::Level;

use super::{IncomingProxyError, port_subscription_ext::PortSubscriptionExt};
use crate::{
    main_tasks::{ProxyMessage, ToLayer},
    remote_resources::RemoteResources,
};

/// Represents a source of subscription - a `listen` call in the layer.
#[derive(Debug)]
struct Source {
    layer: LayerId,
    message: MessageId,
    request: PortSubscribe,
}

/// Represents a port subscription in the agent.
#[derive(Debug)]
pub struct Subscription {
    /// Previous sources of this subscription. Each of these was at some point active, but was
    /// later overwritten.
    queued_sources: Vec<Source>,
    /// Latest source of this subscription.
    active_source: Source,
    /// Whether this subscription is confirmed.
    confirmed: bool,
    /// Deliveries accepted during this subscription lifetime.
    hit_count: u64,
}

impl Subscription {
    /// Creates a new subscription from the given [`Source`].
    /// Additionally returns a message to be sent to the agent.
    fn new(source: Source, protocol_version: Option<&Version>) -> (Self, ClientMessage) {
        let message = source
            .request
            .subscription
            .agent_subscribe(protocol_version);

        (
            Self {
                queued_sources: Default::default(),
                active_source: source,
                confirmed: false,
                hit_count: 0,
            },
            message,
        )
    }

    /// Overwrites the active subscription [`Source`].
    /// Returns a message to be sent to the layer.
    /// Returns [`None`] if this subscription is still waiting for confirmation.
    fn push_source(&mut self, source: Source) -> Option<ToLayer> {
        let message = if self.confirmed {
            // Agent already confirmed this subscription.
            Some(ToLayer {
                message_id: source.message,
                layer_id: source.layer,
                message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(()))),
            })
        } else {
            // Waiting for agent confirmation.
            None
        };

        let previous_source = std::mem::replace(&mut self.active_source, source);
        self.queued_sources.push(previous_source);

        message
    }

    /// Confirms this subscription.
    /// Returns messages to be sent to the layers.
    fn confirm(&mut self) -> Vec<ToLayer> {
        if self.confirmed {
            return vec![];
        }

        self.confirmed = true;

        self.queued_sources
            .iter()
            .chain(std::iter::once(&self.active_source))
            .map(|source| ToLayer {
                layer_id: source.layer,
                message_id: source.message,
                message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(()))),
            })
            .collect()
    }

    /// Rejects this subscription, which the agent hasn't confirmed, with the given `reason`.
    /// Returns messages to be sent to the layers.
    fn reject(self, reason: ResponseError) -> Vec<ToLayer> {
        self.queued_sources
            .into_iter()
            .chain(std::iter::once(self.active_source))
            .map(|source| ToLayer {
                layer_id: source.layer,
                message_id: source.message,
                message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Err(
                    reason.clone(),
                ))),
            })
            .collect()
    }

    /// The listening addresses of all the sources of this subscription.
    fn listening_addresses(&self) -> impl Iterator<Item = &ListeningOn> {
        self.queued_sources
            .iter()
            .chain(std::iter::once(&self.active_source))
            .map(|source| &source.request.listening_on)
    }

    /// Removed a source from this subscription.
    /// If this source is the last one, returns [`Err`] with a message to be sent to the agent.
    fn remove_source(mut self, listening_on: &ListeningOn) -> Result<Self, Box<ClientMessage>> {
        let queue_size = self.queued_sources.len();
        self.queued_sources
            .retain(|source| source.request.listening_on != *listening_on);
        if queue_size != self.queued_sources.len() {
            return Ok(self);
        }

        if self.active_source.request.listening_on != *listening_on {
            return Ok(self);
        }

        match self.queued_sources.pop() {
            Some(next_in_queue) => {
                self.active_source = next_in_queue;
                Ok(self)
            }
            None => Err(Box::new(
                self.active_source
                    .request
                    .subscription
                    .wrap_agent_unsubscribe(),
            )),
        }
    }

    pub fn resubscribe_message(&mut self, protocol_version: Option<&Version>) -> ClientMessage {
        self.confirmed = false;

        self.active_source
            .request
            .subscription
            .agent_subscribe(protocol_version)
    }

    pub fn add_new_hit(&mut self) -> u64 {
        self.hit_count = self.hit_count.saturating_add(1);
        self.hit_count
    }

    pub fn hit_count(&self) -> u64 {
        self.hit_count
    }
}

/// Manages port subscriptions across all connected layers.
/// Logic of this struct is a bit complicated for several reasons:
/// 1. Layer can subscribe to a single port multiple times (e.g. with `port_mapping`)
/// 2. Layer can fork, thus duplicating the OS listener socket related to a subscription
/// 3. Layer can be connected to multiple agents, each of which idependently responds to
///    subscription requests
/// 4. Subscription response from the agent most of the time cannot be tracked down to its
///    subscription request
///
/// Because of 4, a subscription whose last source is removed before the agent responds stays in
/// [`PortSubscriptions::released`] until the agent responds, see
/// [`PortSubscriptions::release_source`].
#[derive(Default)]
pub struct SubscriptionsManager {
    remote_ports: RemoteResources<(Port, ListeningOn)>,
    subscriptions: PortSubscriptions,
}

/// The port subscriptions of a [`SubscriptionsManager`].
#[derive(Default)]
struct PortSubscriptions {
    by_port: HashMap<Port, Subscription>,

    /// The unsubscribe messages of the subscriptions whose last source was removed before the
    /// agent responded, by port. Each message waits here for the agent's response, and is sent to
    /// the agent with the first response, whether it confirms or rejects the subscription: when
    /// the layer is connected to several agents, another agent may still confirm it.
    ///
    /// The agent's response doesn't say which subscribe it answers, so a response that rejects the
    /// released subscription would be taken for the response to a later subscription of the port.
    /// So a later subscription of the port takes over the subscription here instead of sending
    /// another subscribe, see [`SubscriptionsManager::layer_subscribed`].
    released: HashMap<Port, ClientMessage>,
}

impl PortSubscriptions {
    /// Removes the source with `listening_on` from the subscription of `port`.
    ///
    /// Returns the unsubscribe message for the agent when the source was the subscription's last
    /// one and the agent has confirmed the subscription. When the agent hasn't confirmed it yet,
    /// the message waits in [`Self::released`] for the agent's response.
    fn release_source(&mut self, port: Port, listening_on: &ListeningOn) -> Option<ClientMessage> {
        let subscription = self.by_port.remove(&port)?;
        let confirmed = subscription.confirmed;

        match subscription.remove_source(listening_on) {
            Ok(subscription) => {
                self.by_port.insert(port, subscription);
                None
            }
            Err(message) if confirmed => Some(*message),
            Err(message) => {
                self.released.insert(port, *message);
                None
            }
        }
    }
}

impl SubscriptionsManager {
    /// Returns active [`PortSubscribe`] request for the given [`Port`].
    pub fn get(&self, port: Port) -> Option<&PortSubscribe> {
        self.subscriptions
            .by_port
            .get(&port)
            .map(|sub| &sub.active_source.request)
    }

    /// Returns where the local application listens for each subscribed [`Port`].
    pub fn listeners(&self) -> impl Iterator<Item = (Port, &ListeningOn)> + '_ {
        self.subscriptions
            .by_port
            .iter()
            .map(|(port, subscription)| (*port, &subscription.active_source.request.listening_on))
    }

    pub fn hit_count(&self, port: Port) -> Option<u64> {
        self.subscriptions
            .by_port
            .get(&port)
            .map(Subscription::hit_count)
    }

    pub fn count_hit(&mut self, port: Port) -> Option<u64> {
        self.subscriptions
            .by_port
            .get_mut(&port)
            .map(Subscription::add_new_hit)
    }

    /// Registers a new port subscription in this struct.
    /// Optionally returns a message to be sent.
    ///
    /// Subsequent subscriptions of the same port will take precedence over previous ones, meaning
    /// that new connections will be routed to the listener from the most recent [`PortSubscribe`]
    /// request.
    #[tracing::instrument(level = Level::INFO, skip(self), ret)]
    pub fn layer_subscribed(
        &mut self,
        layer_id: LayerId,
        message_id: MessageId,
        request: PortSubscribe,
        protocol_version: Option<&Version>,
    ) -> Option<Either<ProxyMessage, ClientMessage>> {
        self.remote_ports.add(
            layer_id,
            (request.subscription.port(), request.listening_on.clone()),
        );

        let port = request.subscription.port();
        let source = Source {
            layer: layer_id,
            message: message_id,
            request,
        };

        match self.subscriptions.by_port.entry(port) {
            Entry::Occupied(mut e) => e
                .get_mut()
                .push_source(source)
                .map(|m| Either::Left(ProxyMessage::ToLayer(m))),
            Entry::Vacant(e) => {
                let (subscription, message) = Subscription::new(source, protocol_version);
                e.insert(subscription);

                // The agent's response to the subscription in `PortSubscriptions::released`
                // answers this one.
                self.subscriptions
                    .released
                    .remove(&port)
                    .is_none()
                    .then_some(Either::Right(message))
            }
        }
    }

    /// Unregisters a subscription from this struct.
    /// Optionally returns a message to be sent to the agent.
    #[tracing::instrument(level = Level::INFO, skip(self), ret)]
    pub fn layer_unsubscribed(
        &mut self,
        layer_id: LayerId,
        request: PortUnsubscribe,
    ) -> Option<ClientMessage> {
        let closed_in_all_forks = self
            .remote_ports
            .remove(layer_id, (request.port, request.listening_on.clone()));
        if !closed_in_all_forks {
            return None;
        }

        self.subscriptions
            .release_source(request.port, &request.listening_on)
    }

    /// Notifies this struct about agent's response.
    /// Returns messages to be sent to the layers, and optionally a message to be sent to the
    /// agent.
    #[tracing::instrument(level = Level::TRACE, ret, skip(self))]
    pub fn agent_responded(
        &mut self,
        result: RemoteResult<Port>,
    ) -> Result<(Vec<ToLayer>, Option<ClientMessage>), IncomingProxyError> {
        match result {
            Ok(port) => {
                // No layer uses the subscription anymore, see `PortSubscriptions::released`.
                if let Some(unsubscribe) = self.subscriptions.released.remove(&port) {
                    return Ok((vec![], Some(unsubscribe)));
                }

                let Some(subscription) = self.subscriptions.by_port.get_mut(&port) else {
                    return Ok((vec![], None));
                };

                Ok((subscription.confirm(), None))
            }

            Err(ResponseError::PortAlreadyStolen(port)) => {
                // No layer uses the subscription anymore, see `PortSubscriptions::released`.
                if let Some(unsubscribe) = self.subscriptions.released.remove(&port) {
                    return Ok((vec![], Some(unsubscribe)));
                }

                let Some(subscription) = self.subscriptions.by_port.remove(&port) else {
                    return Ok((vec![], None));
                };

                Ok((
                    self.reject(port, subscription, ResponseError::PortAlreadyStolen(port)),
                    None,
                ))
            }

            Err(
                ref response_error @ (ResponseError::Forbidden {
                    ref blocked_action, ..
                }
                | ResponseError::ForbiddenWithReason {
                    ref blocked_action, ..
                }),
            ) => {
                tracing::warn!(%response_error, "Port subscribe blocked by policy");

                let port = match blocked_action {
                    BlockedAction::Steal(steal_type) => steal_type.get_port(),
                    BlockedAction::Mirror(port) => *port,
                    BlockedAction::OutgoingTcp(addr) | BlockedAction::OutgoingUdp(addr) => {
                        tracing::error!(
                            ?addr,
                            "This code is handling incoming policies - the operator shouldn't produce an outgoing blocked action at this point"
                        );
                        return Ok((vec![], None));
                    }
                };

                // No layer uses the subscription anymore, see `PortSubscriptions::released`.
                if let Some(unsubscribe) = self.subscriptions.released.remove(&port) {
                    return Ok((vec![], Some(unsubscribe)));
                }

                let Some(subscription) = self.subscriptions.by_port.remove(&port) else {
                    return Ok((vec![], None));
                };

                if subscription.confirmed {
                    tracing::error!(
                        ?subscription,
                        "Subscription was confirmed before, then requested again and blocked by a policy."
                    );
                    return Err(IncomingProxyError::SubscriptionFailed(
                        response_error.clone(),
                    ));
                }

                Ok((
                    self.reject(port, subscription, response_error.clone()),
                    None,
                ))
            }

            Err(err) => Err(IncomingProxyError::SubscriptionFailed(err)),
        }
    }

    /// Rejects the subscription of `port` with `reason`, unless the agent confirmed it before, and
    /// returns the messages to be sent to the layers.
    ///
    /// The layers don't unsubscribe a rejected subscription, so this forgets its sources in
    /// [`Self::remote_ports`]. Otherwise a later subscription of the same listener would share
    /// their entries, and its unsubscribe would never reach the agent.
    fn reject(
        &mut self,
        port: Port,
        subscription: Subscription,
        reason: ResponseError,
    ) -> Vec<ToLayer> {
        if subscription.confirmed {
            self.subscriptions.by_port.insert(port, subscription);
            return vec![];
        }

        for listening_on in subscription.listening_addresses() {
            self.remote_ports.forget(&(port, listening_on.clone()));
        }
        subscription.reject(reason)
    }

    /// Notifies this struct about layer closing.
    /// Returns messages to be sent to the agent.
    pub fn layer_closed(&mut self, layer_id: LayerId) -> Vec<ClientMessage> {
        self.remote_ports
            .remove_all(layer_id)
            .filter_map(|(port, listening_on)| {
                self.subscriptions.release_source(port, &listening_on)
            })
            .collect()
    }

    /// Restores the subscriptions in a new connection to the agent, and returns the messages to
    /// send to it.
    ///
    /// The agent of the old connection never responds to the subscriptions in
    /// [`PortSubscriptions::released`], so this forgets them. It can't forget them when the old
    /// connection closes, because until the subscriptions are restored, a layer can still release a
    /// subscription that the old agent didn't answer. A later subscription of the port would then
    /// take over a subscription that no agent answers.
    pub fn resubscribe_all<'a>(
        &'a mut self,
        protocol_version: Option<&'a Version>,
    ) -> impl Iterator<Item = ClientMessage> + 'a {
        self.subscriptions.released.clear();

        self.subscriptions
            .by_port
            .values_mut()
            .map(move |subscription| {
                tracing::info!(?subscription, "Resubscribing after connection refresh");
                subscription.resubscribe_message(protocol_version)
            })
    }

    /// Notifies this struct about layer forking.
    pub fn layer_forked(&mut self, parent: LayerId, child: LayerId) {
        self.remote_ports.clone_all(parent, child);
    }
}

#[cfg(test)]
mod test {
    use core::assert_matches;

    use mirrord_intproxy_protocol::PortSubscription;
    use mirrord_protocol::tcp::{LayerTcp, MirrorType};
    use rstest::rstest;

    use super::*;

    #[test]
    fn with_double_subscribe() {
        let listener_1: ListeningOn = "127.0.0.1:1111"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();
        let listener_2: ListeningOn = "127.0.0.1:2222"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();

        let mut manager = SubscriptionsManager::default();

        let response = manager.layer_subscribed(
            LayerId(0),
            0,
            PortSubscribe {
                listening_on: listener_1.clone(),
                subscription: PortSubscription::Mirror(MirrorType::All(80)),
            },
            None,
        );
        assert!(
            matches!(
                response,
                Some(Either::Right(ClientMessage::Tcp(LayerTcp::PortSubscribe(
                    80
                ))))
            ),
            "{response:?}"
        );

        let response = manager.layer_subscribed(
            LayerId(0),
            1,
            PortSubscribe {
                listening_on: listener_2.clone(),
                subscription: PortSubscription::Mirror(MirrorType::All(80)),
            },
            None,
        );
        assert!(response.is_none(), "{response:?}");

        let mut responses = manager.agent_responded(Ok(80)).unwrap().0;
        assert_eq!(responses.len(), 2, "{responses:?}");
        responses.sort_by_key(|r| r.message_id);
        for i in [0, 1] {
            let response = responses.get(i).unwrap();
            assert!(
                matches!(
                    response,
                    ToLayer {
                        layer_id: LayerId(0),
                        message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(
                            Ok(())
                        )),
                        message_id,
                    } if *message_id == i as u64
                ),
                "{i}: {response:?}"
            );
        }
        assert_eq!(manager.get(80).unwrap().listening_on, listener_2);

        let response = manager.layer_unsubscribed(
            LayerId(0),
            PortUnsubscribe {
                port: 80,
                listening_on: listener_2,
            },
        );
        assert!(response.is_none(), "{response:?}");
        assert_eq!(manager.get(80).unwrap().listening_on, listener_1);

        let response = manager.layer_unsubscribed(
            LayerId(0),
            PortUnsubscribe {
                port: 80,
                listening_on: listener_1,
            },
        );
        assert!(matches!(
            response,
            Some(ClientMessage::Tcp(LayerTcp::PortUnsubscribe(80)))
        ));
        assert!(manager.get(80).is_none());
    }

    #[test]
    fn with_fork() {
        let listening_on: ListeningOn = "127.0.0.1:1111"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();

        let mut manager = SubscriptionsManager::default();

        let response = manager.layer_subscribed(
            LayerId(0),
            0,
            PortSubscribe {
                listening_on: listening_on.clone(),
                subscription: PortSubscription::Mirror(MirrorType::All(80)),
            },
            None,
        );
        assert!(
            matches!(
                response,
                Some(Either::Right(ClientMessage::Tcp(LayerTcp::PortSubscribe(
                    80
                ))))
            ),
            "{response:?}"
        );

        let responses = manager.agent_responded(Ok(80)).unwrap().0;
        assert_eq!(responses.len(), 1, "{responses:?}");
        let response = responses.into_iter().next().unwrap();
        assert!(
            matches!(
                response,
                ToLayer {
                    layer_id: LayerId(0),
                    message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(()))),
                    message_id: 0,
                }
            ),
            "{response:?}"
        );
        assert_eq!(manager.get(80).unwrap().listening_on, listening_on);

        manager.layer_forked(LayerId(0), LayerId(1));

        let response = manager.layer_unsubscribed(
            LayerId(0),
            PortUnsubscribe {
                port: 80,
                listening_on: listening_on.clone(),
            },
        );
        assert!(response.is_none(), "{response:?}");
        assert_eq!(manager.get(80).unwrap().listening_on, listening_on);

        let response = manager.layer_unsubscribed(
            LayerId(1),
            PortUnsubscribe {
                port: 80,
                listening_on,
            },
        );
        assert!(matches!(
            response,
            Some(ClientMessage::Tcp(LayerTcp::PortUnsubscribe(80)))
        ));
        assert!(manager.get(80).is_none());
    }

    #[test]
    fn with_double_response() {
        let listening_on: ListeningOn = "127.0.0.1:1111"
            .parse::<std::net::SocketAddr>()
            .unwrap()
            .into();

        let mut manager = SubscriptionsManager::default();

        let response = manager.layer_subscribed(
            LayerId(0),
            0,
            PortSubscribe {
                listening_on: listening_on.clone(),
                subscription: PortSubscription::Mirror(MirrorType::All(80)),
            },
            None,
        );
        assert!(
            matches!(
                response,
                Some(Either::Right(ClientMessage::Tcp(LayerTcp::PortSubscribe(
                    80
                ))))
            ),
            "{response:?}"
        );

        let responses = manager.agent_responded(Ok(80)).unwrap().0;
        assert_eq!(responses.len(), 1, "{responses:?}");
        let response = responses.into_iter().next().unwrap();
        assert!(
            matches!(
                response,
                ToLayer {
                    layer_id: LayerId(0),
                    message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(()))),
                    message_id: 0,
                }
            ),
            "{response:?}"
        );
        assert_eq!(manager.get(80).unwrap().listening_on, listening_on);

        let responses = manager
            .agent_responded(Err(ResponseError::PortAlreadyStolen(80)))
            .unwrap()
            .0;
        assert!(responses.is_empty(), "{responses:?}");
    }

    /// The address of a listener on `127.0.0.1:<port>`.
    fn listener(port: u16) -> ListeningOn {
        std::net::SocketAddr::from(([127, 0, 0, 1], port)).into()
    }

    /// The request to mirror the port 80 to the listener on `listening_on`.
    fn subscribe(listening_on: &ListeningOn) -> PortSubscribe {
        PortSubscribe {
            listening_on: listening_on.clone(),
            subscription: PortSubscription::Mirror(MirrorType::All(80)),
        }
    }

    /// When a listener closes before the agent responds to its subscription, a later subscription
    /// of the same port takes over the unanswered subscription instead of sending another
    /// subscribe, and gets the agent's response to it. The agent's response doesn't say which
    /// subscribe it answers, so with a second subscribe, the response to the first one would be
    /// taken for the response to the second one.
    #[test]
    fn later_subscription_takes_over_the_unanswered_one() {
        let (first, second) = (listener(1111), listener(2222));
        let mut manager = SubscriptionsManager::default();

        let response = manager.layer_subscribed(LayerId(0), 0, subscribe(&first), None);
        assert_matches!(
            response,
            Some(Either::Right(ClientMessage::Tcp(LayerTcp::PortSubscribe(
                80
            ))))
        );

        let unsubscribe = PortUnsubscribe {
            port: 80,
            listening_on: first,
        };
        let response = manager.layer_unsubscribed(LayerId(0), unsubscribe);
        assert!(response.is_none(), "{response:?}");

        let response = manager.layer_subscribed(LayerId(0), 1, subscribe(&second), None);
        assert!(response.is_none(), "{response:?}");

        let (responses, to_agent) = manager.agent_responded(Ok(80)).unwrap();
        assert!(to_agent.is_none(), "{to_agent:?}");
        assert_matches!(
            responses.as_slice(),
            [ToLayer {
                layer_id: LayerId(0),
                message: ProxyToLayerMessage::Incoming(IncomingResponse::PortSubscribe(Ok(()))),
                message_id: 1,
            }]
        );
        assert_eq!(manager.get(80).unwrap().listening_on, second);
    }

    /// When a listener closes before the agents respond to its subscription, the agents get the
    /// unsubscribe with the first response, whether it confirms or rejects the subscription, and
    /// the later responses send nothing. With two agents, one may reject the subscription and the
    /// other confirm it, and the one that confirmed it must still get the unsubscribe.
    #[rstest]
    #[case::confirmed_first(Ok(80), Err(ResponseError::PortAlreadyStolen(80)))]
    #[case::rejected_first(Err(ResponseError::PortAlreadyStolen(80)), Ok(80))]
    fn released_subscription_waits_for_the_first_response(
        #[case] first: RemoteResult<Port>,
        #[case] second: RemoteResult<Port>,
    ) {
        let listening_on = listener(1111);
        let mut manager = SubscriptionsManager::default();
        manager.layer_subscribed(LayerId(0), 0, subscribe(&listening_on), None);
        let unsubscribe = PortUnsubscribe {
            port: 80,
            listening_on,
        };
        let response = manager.layer_unsubscribed(LayerId(0), unsubscribe);
        assert!(response.is_none(), "{response:?}");

        let (responses, to_agent) = manager.agent_responded(first).unwrap();
        assert!(responses.is_empty(), "{responses:?}");
        assert_eq!(
            to_agent,
            Some(ClientMessage::Tcp(LayerTcp::PortUnsubscribe(80)))
        );

        let (responses, to_agent) = manager.agent_responded(second).unwrap();
        assert!(responses.is_empty(), "{responses:?}");
        assert_eq!(to_agent, None);
        assert!(manager.get(80).is_none());
    }

    /// A rejected subscription leaves no trace of its listener, even in a layer that forked from
    /// the one that subscribed. So when a later subscription of the same listener is
    /// unsubscribed, the agent gets the unsubscribe.
    #[test]
    fn rejection_forgets_the_listener() {
        let listening_on = listener(1111);
        let mut manager = SubscriptionsManager::default();
        manager.layer_subscribed(LayerId(0), 0, subscribe(&listening_on), None);
        manager.layer_forked(LayerId(0), LayerId(1));
        let (responses, _) = manager
            .agent_responded(Err(ResponseError::PortAlreadyStolen(80)))
            .unwrap();
        assert_eq!(responses.len(), 1, "{responses:?}");

        manager.layer_subscribed(LayerId(0), 1, subscribe(&listening_on), None);
        manager.agent_responded(Ok(80)).unwrap();
        let unsubscribe = PortUnsubscribe {
            port: 80,
            listening_on,
        };
        let response = manager.layer_unsubscribed(LayerId(0), unsubscribe);
        assert_matches!(
            response,
            Some(ClientMessage::Tcp(LayerTcp::PortUnsubscribe(80)))
        );
    }
}
