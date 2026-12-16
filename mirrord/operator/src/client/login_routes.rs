//! Sends a client's branch database requests to the operator's route for them.
//!
//! Under an SSO login the client reaches the operator at its public URL, which forwards only
//! `/apis/operator.metalbear.co/`. Branch databases are stored in `dbs.mirrord.metalbear.co`, so
//! requests for them would never arrive. With a kubeconfig, the CLI sends a session's branch
//! requests to the route too when the operator records the branch's owner there
//! (`NewOperatorFeature::DbBranchOwner`), with a client that
//! [`crate::client::preview_sessions::rerouted`] wraps around its own, using the same
//! [`rerouted_uri`]. The operator serves the same objects at
//! [`branch_databases_api_path`] and reads and writes them with its own account once the login's
//! RBAC check passed, so [`LoginRoutes`] only rewrites the path: the method, the query (`watch`,
//! `resourceVersion`, selectors) and the body stay as the branch code built them.
//!
//! Clients built by [`crate::client::layered_client`] carry this layer, switched on when they
//! reach the operator through a login: [`crate::client::OperatorApi`]'s clients, its session
//! clients and the CLI's kube and profile clients. Every session's branch databases go through
//! `OperatorApi`, the sessions of `mirrord up`'s services included, so they work under a login.
//! Clients built elsewhere lack the layer: the ones `mirrord up`, `mirrord operator setup` and the
//! `mirrord ui` daemon build themselves do not touch branch databases, and the TUI lists branch
//! databases with its own kubeconfig client, which does not go through a login. Any of these that
//! reads or writes branch databases through a login needs its client from `layered_client` too.
//! A subresource such as `/status` is not rerouted and gets a 404 under a login, since the
//! operator does not serve it.

use std::task::{Context, Poll};

use http::{Request, Uri, uri::PathAndQuery};
use kube::Resource;
use tower::{Layer, Service};

use crate::crd::db_branching::branch_database::{BranchDatabase, branch_databases_api_path};

/// Adds [`LoginRoutes`] to a client. A client that reaches the operator through a kubeconfig gets
/// the layer too, switched off, so both kinds of client have one type.
#[derive(Clone, Copy, Debug)]
pub struct LoginRoutesLayer {
    through_login: bool,
}

impl LoginRoutesLayer {
    /// `through_login` is whether the client reaches the operator through an SSO login.
    pub fn new(through_login: bool) -> Self {
        Self { through_login }
    }
}

impl<S> Layer<S> for LoginRoutesLayer {
    type Service = LoginRoutes<S>;

    fn layer(&self, inner: S) -> Self::Service {
        LoginRoutes {
            inner,
            through_login: self.through_login,
        }
    }
}

/// See the module docs.
#[derive(Clone, Debug)]
pub struct LoginRoutes<S> {
    inner: S,
    through_login: bool,
}

impl<S, B> Service<Request<B>> for LoginRoutes<S>
where
    S: Service<Request<B>>,
{
    type Response = S::Response;
    type Error = S::Error;
    type Future = S::Future;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, mut request: Request<B>) -> Self::Future {
        if self.through_login
            && let Some(uri) = rerouted_uri(request.uri(), operator_route_path)
        {
            *request.uri_mut() = uri;
        }
        self.inner.call(request)
    }
}

/// `uri` with its path replaced by the one `route_path` maps it to, the query kept, or `None`
/// when `route_path` maps it to none. The one rewrite of the operator's routes: [`LoginRoutes`]
/// uses it with [`operator_route_path`], and [`crate::client::preview_sessions::rerouted`] with
/// whichever route a client is moved to.
pub(crate) fn rerouted_uri(uri: &Uri, route_path: fn(&str) -> Option<String>) -> Option<Uri> {
    let path = route_path(uri.path())?;
    let path_and_query = match uri.query() {
        Some(query) => format!("{path}?{query}"),
        None => path,
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::try_from(path_and_query).ok()?);
    Uri::from_parts(parts).ok()
}

/// The operator route for a path of the stored [`BranchDatabase`] kind (the collection or one
/// object, in a namespace or across every namespace), `None` for any other path. The operator
/// serves no subresource there, so a subresource path is left alone.
///
/// The stored group is resolved like the branch code resolves it, so a keyed copy of the operator
/// on staging and its CLI agree on it.
pub fn operator_route_path(path: &str) -> Option<String> {
    let stored_prefix = format!(
        "/apis/{}/{}/",
        BranchDatabase::group(&()),
        BranchDatabase::version(&())
    );
    let rest = path.strip_prefix(&stored_prefix)?;
    let plural = BranchDatabase::plural(&());

    let segments = rest.split('/').collect::<Vec<_>>();
    let (namespace, name) = match segments.as_slice() {
        [resource] if *resource == plural => (None, None),
        ["namespaces", namespace, resource] if *resource == plural => (Some(*namespace), None),
        ["namespaces", namespace, resource, name] if *resource == plural => {
            (Some(*namespace), Some(*name))
        }
        _ => return None,
    };

    let collection = branch_databases_api_path(namespace);
    Some(match name {
        Some(name) => format!("{collection}/{name}"),
        None => collection,
    })
}

#[cfg(test)]
mod tests {
    use std::{convert::Infallible, future::Ready};

    use super::*;

    fn stored(rest: &str) -> String {
        format!(
            "/apis/{}/{}/{rest}",
            BranchDatabase::group(&()),
            BranchDatabase::version(&())
        )
    }

    /// Every request the branch code makes for the stored kind, a create, a watch on one
    /// namespace, a listing across all of them, a read, a patch or a delete of one branch, lands
    /// on the operator's route for the same objects.
    #[test]
    fn branch_database_paths_go_to_the_operator_route() {
        assert_eq!(
            operator_route_path(&stored("namespaces/team/branchdatabases")).as_deref(),
            Some("/apis/operator.metalbear.co/v1/namespaces/team/branchdatabases")
        );
        assert_eq!(
            operator_route_path(&stored("namespaces/team/branchdatabases/pg-x7f3")).as_deref(),
            Some("/apis/operator.metalbear.co/v1/namespaces/team/branchdatabases/pg-x7f3")
        );
        assert_eq!(
            operator_route_path(&stored("branchdatabases")).as_deref(),
            Some("/apis/operator.metalbear.co/v1/branchdatabases")
        );
    }

    /// Only the branch kind's collections and objects move: subresources the operator does not
    /// serve, the per-engine kinds of older operators, other groups and the operator's own routes
    /// are left as they are, so nothing else changes destination.
    #[test]
    fn other_paths_are_left_alone() {
        for path in [
            stored("namespaces/team/branchdatabases/pg-x7f3/status"),
            stored("namespaces/team/pgbranchdatabases"),
            stored("namespaces/team/branchdatabasesx"),
            "/apis/operator.metalbear.co/v1/namespaces/team/branchdatabases".to_owned(),
            "/apis/profiles.mirrord.metalbear.co/v1alpha/mirrordclusterprofiles/dev".to_owned(),
            "/api/v1/namespaces/team/pods".to_owned(),
        ] {
            assert_eq!(operator_route_path(&path), None, "{path}");
        }
    }

    /// A service that answers with the URI it was called with.
    struct EchoUri;

    impl Service<Request<()>> for EchoUri {
        type Response = Uri;
        type Error = Infallible;
        type Future = Ready<Result<Uri, Infallible>>;

        fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, request: Request<()>) -> Self::Future {
            std::future::ready(Ok(request.uri().clone()))
        }
    }

    fn sent_uri(through_login: bool, uri: &str) -> Uri {
        let request = Request::get(uri).body(()).expect("valid test request");
        let Ok(sent) = LoginRoutesLayer::new(through_login)
            .layer(EchoUri)
            .call(request)
            .into_inner();
        sent
    }

    /// A login client sends a watch to the operator's route with its query intact, since the
    /// watch resumes from `resourceVersion`; a kubeconfig client keeps reading the stored group.
    #[test]
    fn only_a_login_client_is_rerouted_and_the_query_survives() {
        let watch = format!(
            "{}?watch=true&resourceVersion=42",
            stored("namespaces/team/branchdatabases")
        );

        assert_eq!(
            sent_uri(true, &watch),
            "/apis/operator.metalbear.co/v1/namespaces/team/branchdatabases?watch=true&resourceVersion=42"
        );
        assert_eq!(sent_uri(false, &watch), watch.as_str());
    }
}
