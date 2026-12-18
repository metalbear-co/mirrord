use std::{borrow::Cow, collections::BTreeMap};

use k8s_openapi::{
    api::{
        apps::v1::{Deployment, ReplicaSet, StatefulSet},
        batch::v1::{CronJob, Job},
        core::v1::{
            EnvFromSource, EnvVar, PersistentVolumeClaim, Pod, PodSpec, PodTemplateSpec, Service,
        },
    },
    apimachinery::pkg::apis::meta::v1::OwnerReference,
};
use kube::{Client, Resource, ResourceExt, api::ListParams};
use mirrord_config::target::Target;
use tracing::Level;

use super::{
    api::{kubernetes::get_k8s_resource_api, runtime::RuntimeData},
    error::KubeApiError,
};
use crate::api::{kubernetes::rollout::Rollout, runtime::RuntimeDataFromLabels};

pub mod cron_job;
pub mod deployment;
pub mod job;
pub mod pod;
pub mod replica_set;
pub mod rollout;
pub mod service;
pub mod stateful_set;

/// Helper struct for resolving user-provided [`Target`] to Kubernetes resources.
///
/// It has 3 implementations based on `CHECKED`, which indicates if this target has been
/// checked with [`ResolvedTarget::assert_valid_mirrord_target`].
///
/// 1. A generic implementation with helper methods for getting strings such as names, types and so
///    on;
/// 2. `CHECKED = false` that may be used to build the struct, and to call
///    [`ResolvedTarget::assert_valid_mirrord_target`] (along with the generic methods);
/// 3. `CHECKED = true` which is how we get a connection url for the target;
#[derive(Debug, Clone)]
pub enum ResolvedTarget<const CHECKED: bool> {
    Deployment(ResolvedResource<Deployment>),
    Rollout(ResolvedResource<Rollout>),
    Job(ResolvedResource<Job>),
    CronJob(ResolvedResource<CronJob>),
    StatefulSet(ResolvedResource<StatefulSet>),
    Service(ResolvedResource<Service>),
    ReplicaSet(ResolvedResource<ReplicaSet>),

    /// [`Pod`] is a special case, in that it does not implement [`RuntimeDataFromLabels`],
    /// and instead we implement a `runtime_data` method directly in its
    /// [`ResolvedResource<Pod>`] impl.
    Pod(ResolvedResource<Pod>),

    /// A logical selector target with one representative target-ready pod for singleton
    /// operations performed by the CLI.
    Label(ResolvedLabelTarget),

    Targetless(
        /// Agent pod's namespace.
        String,
    ),
}

#[derive(Debug, Clone)]
pub struct ResolvedLabelTarget {
    pub labels: BTreeMap<String, String>,
    /// We select 1 pod out of a list (whichever 1st one we find that is ready and
    /// good to go), and we use its env vars, fileops, dns and outgoing network. Traffic stealing
    /// happens for every pod we find that matches the label selector, but these other operations
    /// are performed on the representative pod.
    pub representative: ResolvedResource<Pod>,
}

impl ResolvedLabelTarget {
    /// Returns the representative pod name because consumers use [`ResolvedTarget::name_any`]
    /// where a valid Kubernetes resource name is required. The selector remains available in
    /// [`Self::labels`] for display and pod-set identity.
    pub fn name_any(&self) -> String {
        self.representative.resource.name_any()
    }
}

/// A kubernetes [`Resource`], and container pair to be used based on the target we
/// resolved, see [`ResolvedTarget`].
///
/// Having this be its own type (instead of just a tuple) lets us implement the
/// [`RuntimeDataFromLabels`] trait, which is part of finding out the pod we want to
/// target via the [`RuntimeDataProvider`](crate::api::runtime::RuntimeDataProvider).
#[derive(Debug, Clone)]
pub struct ResolvedResource<R>
where
    R: Resource,
{
    /// Resource fetched from the API.
    ///
    /// Boxed due to large size, e.g. >2kb for [`CronJob`].
    /// Juggling very large structs in memory is not the best idea.
    pub resource: Box<R>,
    pub container: Option<String>,
}

impl<const CHECKED: bool> ResolvedTarget<CHECKED> {
    pub fn name(&self) -> Option<&str> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::Rollout(ResolvedResource { resource, .. }) => {
                resource.meta().name.as_deref()
            }
            ResolvedTarget::Pod(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::Job(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::CronJob(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::StatefulSet(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::Service(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::ReplicaSet(ResolvedResource { resource, .. }) => {
                resource.metadata.name.as_deref()
            }
            ResolvedTarget::Label(_) => None,
            ResolvedTarget::Targetless(_) => None,
        }
    }

    pub fn name_any(&self) -> String {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::Rollout(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::Pod(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::Job(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::CronJob(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::StatefulSet(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::Service(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::ReplicaSet(ResolvedResource { resource, .. }) => resource.name_any(),
            ResolvedTarget::Label(target) => target.name_any(),
            ResolvedTarget::Targetless(..) => "targetless".to_owned(),
        }
    }

    pub fn namespace(&self) -> Option<&str> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::Rollout(ResolvedResource { resource, .. }) => {
                resource.meta().namespace.as_deref()
            }
            ResolvedTarget::Pod(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::Job(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::CronJob(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::StatefulSet(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::Service(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::ReplicaSet(ResolvedResource { resource, .. }) => {
                resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::Label(target) => {
                target.representative.resource.metadata.namespace.as_deref()
            }
            ResolvedTarget::Targetless(namespace) => Some(namespace),
        }
    }

    /// Convert [`ResolvedTarget`] into `<Target>.metadata.labels`
    pub fn into_labels(self) -> Option<BTreeMap<String, String>> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { resource, .. }) => {
                resource.metadata.labels
            }
            ResolvedTarget::Rollout(ResolvedResource { resource, .. }) => resource.metadata.labels,
            ResolvedTarget::Pod(ResolvedResource { resource, .. }) => resource.metadata.labels,
            ResolvedTarget::Job(ResolvedResource { resource, .. }) => resource.metadata.labels,
            ResolvedTarget::CronJob(ResolvedResource { resource, .. }) => resource.metadata.labels,
            ResolvedTarget::StatefulSet(ResolvedResource { resource, .. }) => {
                resource.metadata.labels
            }
            ResolvedTarget::Service(ResolvedResource { resource, .. }) => resource.metadata.labels,
            ResolvedTarget::ReplicaSet(ResolvedResource { resource, .. }) => {
                resource.metadata.labels
            }
            ResolvedTarget::Label(target) => Some(target.labels),
            ResolvedTarget::Targetless(_) => None,
        }
    }

    /// Convert [`ResolvedTarget`] into `<Target>.metadata.owner_references`
    pub fn into_owner_refs(self) -> Option<Vec<OwnerReference>> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::Rollout(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::Pod(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::Job(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::CronJob(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::StatefulSet(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::Service(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::ReplicaSet(ResolvedResource { resource, .. }) => {
                resource.metadata.owner_references
            }
            ResolvedTarget::Label(_) => None,
            ResolvedTarget::Targetless(_) => None,
        }
    }

    pub fn type_(&self) -> &str {
        match self {
            ResolvedTarget::Deployment(_) => "deployment",
            ResolvedTarget::Rollout(_) => "rollout",
            ResolvedTarget::Pod(_) => "pod",
            ResolvedTarget::Job(_) => "job",
            ResolvedTarget::CronJob(_) => "cronjob",
            ResolvedTarget::StatefulSet(_) => "statefulset",
            ResolvedTarget::Service(_) => "service",
            ResolvedTarget::ReplicaSet(_) => "replicaset",
            ResolvedTarget::Label(_) => "label",
            ResolvedTarget::Targetless(_) => "targetless",
        }
    }

    /// Convenient way of getting the container from this target.
    pub fn container(&self) -> Option<&str> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource { container, .. })
            | ResolvedTarget::Rollout(ResolvedResource { container, .. })
            | ResolvedTarget::Job(ResolvedResource { container, .. })
            | ResolvedTarget::CronJob(ResolvedResource { container, .. })
            | ResolvedTarget::StatefulSet(ResolvedResource { container, .. })
            | ResolvedTarget::Service(ResolvedResource { container, .. })
            | ResolvedTarget::Pod(ResolvedResource { container, .. })
            | ResolvedTarget::ReplicaSet(ResolvedResource { container, .. }) => {
                container.as_deref()
            }
            ResolvedTarget::Label(target) => target.representative.container.as_deref(),
            ResolvedTarget::Targetless(..) => None,
        }
    }
}

impl ResolvedTarget<false> {
    /// Gets a target from k8s with the [`Client`] that is passed here.
    /// Currently this `client` comes set up with a mirrord-operator config.
    #[mirrord_macros::boxed_future]
    #[tracing::instrument(level = Level::DEBUG, skip(client), ret, err(level = Level::DEBUG))]
    pub async fn new(
        client: &Client,
        target: &Target,
        namespace: Option<&str>,
    ) -> Result<Self, KubeApiError> {
        let target = match &target {
            Target::Deployment(target) => get_k8s_resource_api::<Deployment>(client, namespace)
                .get(&target.deployment)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::Deployment(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::Rollout(target) => get_k8s_resource_api::<Rollout>(client, namespace)
                .get(&target.rollout)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::Rollout(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::Job(target) => get_k8s_resource_api::<Job>(client, namespace)
                .get(&target.job)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::Job(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::CronJob(target) => get_k8s_resource_api::<CronJob>(client, namespace)
                .get(&target.cron_job)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::CronJob(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::StatefulSet(target) => get_k8s_resource_api::<StatefulSet>(client, namespace)
                .get(&target.stateful_set)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::StatefulSet(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::Pod(target) => get_k8s_resource_api::<Pod>(client, namespace)
                .get(&target.pod)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::Pod(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::Service(target) => get_k8s_resource_api::<Service>(client, namespace)
                .get(&target.service)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::Service(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::ReplicaSet(target) => get_k8s_resource_api::<ReplicaSet>(client, namespace)
                .get(&target.replica_set)
                .await
                .map_err(KubeApiError::from)
                .map(Box::new)
                .map(|resource| {
                    ResolvedTarget::ReplicaSet(ResolvedResource {
                        resource,
                        container: target.container.clone(),
                    })
                }),
            Target::Label(target) => {
                let pod_api = get_k8s_resource_api::<Pod>(client, namespace);
                pod_api
                    .list(&ListParams::default().labels(&target.selector()))
                    .await?
                    .items
                    .into_iter()
                    .find_map(|pod| {
                        RuntimeData::from_pod(&pod, target.container.as_deref()).ok()?;

                        Some(ResolvedTarget::Label(ResolvedLabelTarget {
                            labels: target.labels.clone(),
                            representative: ResolvedResource {
                                resource: Box::new(pod),
                                container: target.container.clone(),
                            },
                        }))
                    })
                    .ok_or_else(|| {
                        KubeApiError::InvalidTargetState(format!(
                            "no target-ready pod matching label selector `{}` was found",
                            target.selector()
                        ))
                    })
            }
            Target::Targetless | Target::Serverless(_) => Ok(ResolvedTarget::Targetless(
                namespace.unwrap_or("default").to_owned(),
            )),
        }?;

        Ok(target)
    }

    /// Checks if the target can be used via the mirrord Operator.
    ///
    /// This is implemented in the CLI only to improve the UX (skip roundtrip to the operator).
    ///
    /// Performs only basic checks:
    /// 1. [`ResolvedTarget::Deployment`], [`ResolvedTarget::Rollout`],
    ///    [`ResolvedTarget::StatefulSet`] - the target container, if specified, is found in the
    ///    spec
    /// 2. [`ResolvedTarget::Pod`] - passes target-readiness check, see [`RuntimeData::from_pod`].
    /// 3. [`ResolvedTarget::Job`] and [`ResolvedTarget::CronJob`] - error, as this is `copy_target`
    ///    exclusive
    /// 4. [`ResolvedTarget::Targetless`] - no check (not applicable)
    /// 5. [`ResolvedTarget::Service`] - the target container, if specified, is found in at least
    ///    one of the pods
    #[tracing::instrument(level = Level::DEBUG, skip(client), ret, err(level = Level::DEBUG))]
    pub async fn assert_valid_mirrord_target(
        self,
        client: &Client,
    ) -> Result<ResolvedTarget<true>, KubeApiError> {
        match self {
            ResolvedTarget::Deployment(ResolvedResource {
                resource,
                container,
            }) => {
                if let Some(container) = &container {
                    // verify that the container exists
                    resource
                        .spec
                        .as_ref()
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec"))?
                        .template
                        .spec
                        .as_ref()
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec.template.spec"))?
                        .containers
                        .iter()
                        .find(|c| c.name == *container)
                        .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::Deployment(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::Pod(ResolvedResource {
                resource,
                container,
            }) => {
                let _ = RuntimeData::from_pod(&resource, container.as_deref())?;
                Ok(ResolvedTarget::Pod(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::Rollout(ResolvedResource {
                resource,
                container,
            }) => {
                let pod_template = resource.get_pod_template(client).await?;

                if let Some(container) = &container {
                    // verify that the container exists
                    pod_template.spec.as_ref().ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), "specified pod template is missing field `.spec`"))?
                    .containers
                    .iter()
                    .find(|c| c.name == *container)
                    .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::Rollout(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::Job(..) => {
                return Err(KubeApiError::requires_copy::<Job>());
            }

            ResolvedTarget::CronJob(..) => {
                return Err(KubeApiError::requires_copy::<CronJob>());
            }

            ResolvedTarget::StatefulSet(ResolvedResource {
                resource,
                container,
            }) => {
                if let Some(container) = &container {
                    // verify that the container exists
                    resource
                        .spec
                        .as_ref()
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec"))?
                        .template
                        .spec
                        .as_ref()
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec.template.spec"))?
                        .containers
                        .iter()
                        .find(|c| c.name == *container)
                        .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::StatefulSet(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::Service(ResolvedResource {
                resource,
                container,
            }) => {
                let pods = ResolvedResource::<Service>::get_pods(&resource, client).await?;

                if pods.is_empty() {
                    return Err(KubeApiError::invalid_state(
                        resource.as_ref(),
                        "no pods matching the labels were found",
                    ));
                }

                if let Some(container) = &container {
                    let exists_in_a_pod = pods
                        .iter()
                        .flat_map(|pod| pod.spec.as_ref())
                        .flat_map(|spec| &spec.containers)
                        .any(|found_container| found_container.name == *container);
                    if !exists_in_a_pod {
                        return Err(KubeApiError::invalid_state(
                            resource.as_ref(),
                            format_args!(
                                "none of the pods that match the labels contain the target container `{container}`"
                            ),
                        ));
                    }
                }

                Ok(ResolvedTarget::Service(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::ReplicaSet(ResolvedResource {
                resource,
                container,
            }) => {
                if let Some(container) = &container {
                    // verify that the container exists
                    resource
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.template.as_ref()?.spec.as_ref())
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec.template.spec"))?
                        .containers
                        .iter()
                        .find(|c| c.name == *container)
                        .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::ReplicaSet(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::Label(target) => {
                let _ = target.representative.runtime_data().await?;
                Ok(ResolvedTarget::Label(target))
            }

            ResolvedTarget::Targetless(namespace) => {
                // no check needed here
                Ok(ResolvedTarget::Targetless(namespace))
            }
        }
    }

    /// Validates a target for the database-branching connection-resolution path.
    ///
    /// Branching only reads connection env from the target's pod template; it never runs a
    /// mirror or steal session on the workload. That makes [`ResolvedTarget::Job`] and
    /// [`ResolvedTarget::CronJob`] valid here even without `copy_target`, unlike
    /// [`ResolvedTarget::assert_valid_mirrord_target`], which must keep rejecting them.
    ///
    /// For Job and CronJob the only check is that the specified container, if any, exists in
    /// the pod template. Every other kind defers to `assert_valid_mirrord_target`.
    #[tracing::instrument(level = Level::DEBUG, skip(client), ret, err(level = Level::DEBUG))]
    pub async fn assert_valid_branch_target(
        self,
        client: &Client,
    ) -> Result<ResolvedTarget<true>, KubeApiError> {
        match self {
            ResolvedTarget::Job(ResolvedResource {
                resource,
                container,
            }) => {
                if let Some(container) = &container {
                    resource
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.template.spec.as_ref())
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec.template.spec"))?
                        .containers
                        .iter()
                        .find(|c| c.name == *container)
                        .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::Job(ResolvedResource {
                    resource,
                    container,
                }))
            }

            ResolvedTarget::CronJob(ResolvedResource {
                resource,
                container,
            }) => {
                if let Some(container) = &container {
                    resource
                        .spec
                        .as_ref()
                        .and_then(|spec| spec.job_template.spec.as_ref()?.template.spec.as_ref())
                        .ok_or_else(|| KubeApiError::missing_field(resource.as_ref(), ".spec.jobTemplate.spec.template.spec"))?
                        .containers
                        .iter()
                        .find(|c| c.name == *container)
                        .ok_or_else(|| KubeApiError::invalid_state(resource.as_ref(), format_args!("specified pod template does not contain target container `{container}`")))?;
                }

                Ok(ResolvedTarget::CronJob(ResolvedResource {
                    resource,
                    container,
                }))
            }

            other => other.assert_valid_mirrord_target(client).await,
        }
    }
}

impl<const CHECKED: bool> ResolvedTarget<CHECKED> {
    /// Get the pod spec of the target k8s resource.
    pub fn get_pod_spec(&self) -> Option<&PodSpec> {
        match self {
            ResolvedTarget::Deployment(inner) => {
                inner.resource.spec.as_ref()?.template.spec.as_ref()
            }
            ResolvedTarget::Rollout(inner) => inner
                .resource
                .spec
                .as_ref()?
                .template
                .as_ref()?
                .as_ref()
                .spec
                .as_ref(),
            ResolvedTarget::Job(inner) => inner.resource.spec.as_ref()?.template.spec.as_ref(),
            ResolvedTarget::CronJob(inner) => inner
                .resource
                .spec
                .as_ref()?
                .job_template
                .spec
                .as_ref()?
                .template
                .spec
                .as_ref(),
            ResolvedTarget::StatefulSet(inner) => {
                inner.resource.spec.as_ref()?.template.spec.as_ref()
            }
            ResolvedTarget::Service(..) => None,
            ResolvedTarget::ReplicaSet(inner) => inner
                .resource
                .spec
                .as_ref()?
                .template
                .as_ref()?
                .spec
                .as_ref(),
            ResolvedTarget::Pod(inner) => inner.resource.spec.as_ref(),
            ResolvedTarget::Label(target) => target.representative.resource.spec.as_ref(),
            ResolvedTarget::Targetless(..) => None,
        }
    }

    /// Get the pod template of the target k8s resource.
    pub fn get_pod_template(&self) -> Option<Cow<'_, PodTemplateSpec>> {
        match self {
            ResolvedTarget::Deployment(inner) => {
                Some(Cow::Borrowed(&inner.resource.spec.as_ref()?.template))
            }
            ResolvedTarget::Rollout(inner) => Some(Cow::Borrowed(
                inner.resource.spec.as_ref()?.template.as_ref()?.as_ref(),
            )),

            ResolvedTarget::Job(inner) => {
                Some(Cow::Borrowed(&inner.resource.spec.as_ref()?.template))
            }
            ResolvedTarget::CronJob(inner) => Some(Cow::Borrowed(
                &inner
                    .resource
                    .spec
                    .as_ref()?
                    .job_template
                    .spec
                    .as_ref()?
                    .template,
            )),
            ResolvedTarget::StatefulSet(inner) => {
                Some(Cow::Borrowed(&inner.resource.spec.as_ref()?.template))
            }
            ResolvedTarget::Service(..) => None,
            ResolvedTarget::ReplicaSet(inner) => Some(Cow::Borrowed(
                inner.resource.spec.as_ref()?.template.as_ref()?,
            )),
            ResolvedTarget::Pod(inner) => Some(Cow::Owned(PodTemplateSpec {
                metadata: Some(inner.resource.metadata.clone()),
                spec: inner.resource.spec.clone(),
            })),
            ResolvedTarget::Label(target) => Some(Cow::Owned(PodTemplateSpec {
                metadata: Some(target.representative.resource.metadata.clone()),
                spec: target.representative.resource.spec.clone(),
            })),
            ResolvedTarget::Targetless(..) => None,
        }
    }

    /// Get the volumeClaimTemplate of the target k8s resource (only exists on StatefulSet).
    /// Returns an empty vec if there are none.
    pub fn get_volume_claim_templates(&self) -> Vec<PersistentVolumeClaim> {
        match self {
            ResolvedTarget::StatefulSet(inner) => inner
                .resource
                .spec
                .as_ref()
                .and_then(|spec| spec.volume_claim_templates.clone())
                .unwrap_or_default(),
            _ => vec![],
        }
    }

    /// If pod spec is defined directly under the target resource's spec, return it.
    /// Otherwise, resolve the target resource to its underlying pod spec.
    pub async fn resolve_pod_spec<'a>(
        &'a self,
        client: &Client,
    ) -> Result<Option<Cow<'a, PodSpec>>, KubeApiError> {
        match self {
            ResolvedTarget::Rollout(inner) => Ok(inner
                .resource
                .get_pod_template(client)
                .await?
                .into_owned()
                .spec
                .map(Cow::Owned)),
            ResolvedTarget::Service(ResolvedResource {
                resource,
                container,
            }) => {
                let pods = ResolvedResource::<Service>::get_pods(resource, client).await?;
                if pods.is_empty() {
                    return Err(KubeApiError::invalid_state(
                        resource.as_ref(),
                        "no pods matching the labels were found",
                    ));
                }

                if let Some(container) = &container {
                    let pod = pods
                        .into_iter()
                        .flat_map(|pod| pod.spec)
                        .find(|spec| spec.containers.iter().any(|c| c.name == *container));
                    Ok(pod.map(Cow::Owned))
                } else {
                    // return the first pod spec found if container is not given.
                    Ok(pods
                        .into_iter()
                        .next()
                        .and_then(|pod| pod.spec)
                        .map(Cow::Owned))
                }
            }
            _ => Ok(self.get_pod_spec().map(Cow::Borrowed)),
        }
    }

    /// Get the environment variable with `name` from the target's pod spec.
    pub async fn get_env(
        &self,
        client: &Client,
        name: &str,
    ) -> Result<Option<EnvVar>, KubeApiError> {
        let Some(pod_spec) = self.resolve_pod_spec(client).await? else {
            return Ok(None);
        };
        let target_container = self.container();

        if let Some(container_name) = target_container {
            for container in &pod_spec.containers {
                if container.name == container_name
                    && let Some(env) = &container.env
                {
                    for env_var in env {
                        if env_var.name == name {
                            return Ok(Some(env_var.clone()));
                        }
                    }
                }
            }
        } else {
            for container in &pod_spec.containers {
                if let Some(env) = &container.env {
                    for env_var in env {
                        if env_var.name == name {
                            return Ok(Some(env_var.clone()));
                        }
                    }
                }
            }
        }

        Ok(None)
    }

    /// Get the `envFrom` field from the target's pod spec.
    pub async fn get_env_from(
        &self,
        client: &Client,
    ) -> Result<Option<Vec<EnvFromSource>>, KubeApiError> {
        let Some(pod_spec) = self.resolve_pod_spec(client).await? else {
            return Ok(None);
        };
        let target_container = self.container();

        if let Some(container_name) = target_container {
            for container in &pod_spec.containers {
                if container.name == container_name {
                    return Ok(container.env_from.clone());
                }
            }
        } else {
            return Ok(pod_spec.containers.first().and_then(|c| c.env_from.clone()));
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use kube::api::ObjectMeta;

    use super::*;

    #[test]
    fn label_target_name_any_is_representative_pod_name() {
        let target = ResolvedLabelTarget {
            labels: BTreeMap::from([(
                "argocd.argoproj.io/instance".to_owned(),
                "biskupin".to_owned(),
            )]),
            representative: ResolvedResource {
                resource: Box::new(Pod {
                    metadata: ObjectMeta {
                        name: Some("zamek-w-besiekierach-7c8d9".to_owned()),
                        ..Default::default()
                    },
                    ..Default::default()
                }),
                container: None,
            },
        };

        assert_eq!(target.name_any(), "zamek-w-besiekierach-7c8d9");
    }
}
