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
    /// Whether the client takes share links through the operator
    /// ([`NewOperatorFeature::LocalShareViaOperator`]). Set for every shared session, in every
    /// incoming mode. `false` from older clients, which the operator never refuses for an old
    /// share-ingress.
    ///
    /// [`NewOperatorFeature::LocalShareViaOperator`]: crate::crd::NewOperatorFeature::LocalShareViaOperator
    #[serde(default)]
    pub via_operator: bool,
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
            via_operator: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::ops::Not;

    #[cfg(feature = "client")]
    use mirrord_config::{
        LayerFileConfig,
        config::{ConfigContext, MirrordConfig},
        feature::network::incoming::IncomingMode,
    };

    use super::LocalShareRequest;

    /// A request from a client that predates `via_operator` must still decode, as `false`, or the
    /// operator would refuse every older CLI's link.
    #[test]
    fn request_from_an_older_client_decodes_without_via_operator() {
        let request: LocalShareRequest = serde_json::from_str(
            r#"{"allowed_ports":[8080],"ignored_ports":[],"http_filter_ports":null}"#,
        )
        .expect("an older client's request must decode");

        assert!(request.via_operator.not());
    }

    /// A shared session sends `via_operator: true`, so the operator can refuse an old
    /// share-ingress instead of letting visitors reach the target.
    #[cfg(feature = "client")]
    #[test]
    fn shared_session_asks_for_visitors_through_the_operator() {
        let mut config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("the default config is valid");
        config.share = true;

        let request = LocalShareRequest::from_config(&config).expect("the session is shared");

        let request = serde_json::to_value(request).expect("the request serializes");
        assert_eq!(
            request.get("via_operator"),
            Some(&serde_json::Value::Bool(true))
        );
    }

    /// The operator only opens a port in `http_filter_ports`. A session that doesn't steal gets
    /// its share-link requests from the operator whatever its filter covers, so sending the
    /// filter's ports would keep the link off a port it can serve.
    #[cfg(feature = "client")]
    #[rstest::rstest]
    #[case::mirror(IncomingMode::Mirror, None)]
    #[case::off(IncomingMode::Off, None)]
    #[case::steal(IncomingMode::Steal, Some(vec![9000]))]
    fn http_filter_ports_limit_the_link_only_when_stealing(
        #[case] mode: IncomingMode,
        #[case] expected: Option<Vec<u16>>,
    ) {
        let mut config = LayerFileConfig::default()
            .generate_config(&mut ConfigContext::default().strict_env(true))
            .expect("the default config is valid");
        config.share = true;
        config.feature.network.incoming.mode = mode;
        config.feature.network.incoming.http_filter.ports = Some(vec![9000].into());

        let request = LocalShareRequest::from_config(&config).expect("the session is shared");

        assert_eq!(request.http_filter_ports, expected);
    }
}
