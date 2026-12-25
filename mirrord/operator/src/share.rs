//! What a session started with `share` asks the operator for when it connects.
//!
//! The operator creates the share link during that connect, and serves the link back to the
//! session's owner in the `share` field of the session's `sessions` view (`Session::share` in the
//! `crd` module), where the CLI reads the URL before it starts the application, to print it.

use std::ops::Not;

use serde::{Deserialize, Serialize};

/// The `reason` of the Kubernetes `Status` the operator answers with when it can't share a
/// session: the link already exists, the cluster has no share-ingress, or the session uses
/// something sharing doesn't support. Its `message` is written for the user, so clients show it
/// alone instead of wrapping it in advice about reaching the operator. An older operator answers
/// these with another `reason`, and clients treat them as any other failed operator request.
pub const LOCAL_SHARE_REJECTED_REASON: &str = "LocalShareRejected";

/// What the client asks the operator to share when it connects with `share`. It is serialized
/// into the connect URL, so its fields are a contract with the operator.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct LocalShareRequest {
    /// `feature.network.incoming.ports` in the order the user listed them. The operator opens the
    /// first port in this list that the link can open (outside `ignored_ports`, and inside
    /// `http_filter_ports` when that is set) and that a port of the target's Service leads to.
    /// `None` when the user listed none, and the operator picks one of the ports the target
    /// container declares that the link can open and that the Service leads to, as for previews:
    /// the one behind the Service's port 80, or else behind the Service's first such port.
    pub allowed_ports: Option<Vec<u16>>,
    /// `feature.network.incoming.ignore_ports`, so the operator applies the same exclusions when
    /// it picks the port, also when `allowed_ports` is `None`.
    #[serde(default)]
    pub ignored_ports: Vec<u16>,
    /// `feature.network.incoming.http_filter.ports` of a session that steals, so the operator
    /// applies the same scope when it picks the port, also when `allowed_ports` is `None`: such a
    /// session takes the link's requests with its HTTP filter. `None` when the filter sets no
    /// ports, and always for a session that doesn't steal, whose filter doesn't apply to share
    /// links.
    #[serde(default)]
    pub http_filter_ports: Option<Vec<u16>>,
    /// The paths to the session that the client accepts for its link. Older clients don't send it,
    /// which decodes as [`LocalShareDelivery::Service`]. Older operators ignore it and use the
    /// target's Service, so a client that can't use the Service must check for
    /// [`NewOperatorFeature::LocalShareViaOperator`] first.
    ///
    /// [`NewOperatorFeature::LocalShareViaOperator`]: crate::crd::NewOperatorFeature::LocalShareViaOperator
    #[serde(default)]
    pub delivery: LocalShareDelivery,
}

impl LocalShareRequest {
    /// The request of a session started with `share`, or `None` for any other session.
    pub fn from_config(config: &mirrord_config::LayerConfig) -> Option<Self> {
        if config.share.not() {
            return None;
        }
        let incoming = &config.feature.network.incoming;
        let mut ignored_ports: Vec<_> = incoming.ignore_ports.iter().copied().collect();
        ignored_ports.sort_unstable();
        let http_filter_ports = incoming
            .http_filter
            .ports
            .as_ref()
            .filter(|_| incoming.is_steal())
            .map(|ports| {
                let mut ports: Vec<_> = ports.iter().copied().collect();
                ports.sort_unstable();
                ports.dedup();
                ports
            });
        Some(Self {
            allowed_ports: incoming.ports.clone(),
            ignored_ports,
            http_filter_ports,
            delivery: if incoming.is_steal() {
                LocalShareDelivery::OperatorPreferred
            } else {
                LocalShareDelivery::OperatorOnly
            },
        })
    }
}

/// The paths that requests to a share link may take to the session, as the client that asks for
/// the link accepts them.
///
/// share-ingress either sends a request to the target's Service, where the session has to steal
/// it, or to the operator, which injects it into the session
/// ([`NewOperatorFeature::LocalShareViaOperator`]). share-ingress is installed separately from the
/// operator and may be too old for the second path, and the operator doesn't know the session's
/// incoming mode, so the client says which paths work. The operator records the path it picked in
/// [`SessionShare::via_operator`].
///
/// [`NewOperatorFeature::LocalShareViaOperator`]: crate::crd::NewOperatorFeature::LocalShareViaOperator
/// [`SessionShare::via_operator`]: crate::crd::SessionShare::via_operator
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalShareDelivery {
    /// Through the target's Service, whatever share-ingress supports. Older clients only know
    /// this path. They tell their users that the target answers the requests that the session
    /// doesn't steal, so the operator must keep their links on it.
    #[default]
    Service,

    /// Through the operator, or through the target's Service when share-ingress is too old. A
    /// session that steals sends this, because its link works on both paths.
    OperatorPreferred,

    /// Through the operator only, so the operator refuses the link when share-ingress is too old.
    /// A session that doesn't steal sends this, because on the other path the target would answer
    /// every request.
    ///
    /// A value from a newer client that this version doesn't know decodes as this one too,
    /// because it is the only one that can't expose the target to the link's visitors.
    #[serde(other)]
    OperatorOnly,
}

#[cfg(test)]
mod tests {
    use mirrord_config::{
        LayerFileConfig,
        config::{ConfigContext, MirrordConfig},
        feature::network::incoming::IncomingMode,
    };

    use super::{LocalShareDelivery, LocalShareRequest};

    /// A request from a client that predates `delivery` must still decode, and keep its link on the
    /// target's Service. With any other value the operator could refuse the link, or serve error
    /// pages where that client told its user that the target answers.
    #[test]
    fn request_from_an_older_client_decodes_as_service_delivery() {
        let request: LocalShareRequest = serde_json::from_str(
            r#"{"allowed_ports":[8080],"ignored_ports":[],"http_filter_ports":null}"#,
        )
        .expect("an older client's request must decode");

        assert_eq!(request.delivery, LocalShareDelivery::Service);
    }

    /// The operator only opens a port in `http_filter_ports`. A session that doesn't steal gets
    /// its share-link requests from the operator whatever its filter covers, so sending the
    /// filter's ports would keep the link off a port it can serve. Such a session must also refuse
    /// the target's Service, where the target would answer its visitors, while a session that
    /// steals must accept it, or an older share-ingress couldn't share it.
    #[rstest::rstest]
    #[case::mirror(IncomingMode::Mirror, None, LocalShareDelivery::OperatorOnly)]
    #[case::off(IncomingMode::Off, None, LocalShareDelivery::OperatorOnly)]
    #[case::steal(
        IncomingMode::Steal,
        Some(vec![9000]),
        LocalShareDelivery::OperatorPreferred
    )]
    fn only_a_stealing_session_sends_filter_ports_and_accepts_the_service_path(
        #[case] mode: IncomingMode,
        #[case] http_filter_ports: Option<Vec<u16>>,
        #[case] delivery: LocalShareDelivery,
    ) {
        let mut config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("the default config is valid");
        config.share = true;
        config.feature.network.incoming.mode = mode;
        config.feature.network.incoming.http_filter.ports = Some(vec![9000].into());

        let request = LocalShareRequest::from_config(&config).expect("the session is shared");

        assert_eq!(request.http_filter_ports, http_filter_ports);
        assert_eq!(request.delivery, delivery);
    }
}
