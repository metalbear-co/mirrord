---
title: Copy-on-Write Branches
description: "Start database branches in seconds from a shared snapshot instead of copying the source database for every branch."
tags:
  - team
  - enterprise
---

# Copy-on-Write Branches

Copying a large source into every branch takes as long as the copy does, each time, and every branch stores its own full copy. With copy-on-write branching, the first branch of a configuration copies the source into a snapshot instead, and every later branch with the same configuration starts on a copy-on-write clone of it, within seconds on a node that already holds the snapshot. A clone shares the snapshot's data and only stores what the branch changes; migrations still run on each branch.

By default, every branch copies its source database. Copy-on-write is off until the cluster admin turns it on in the operator's Helm chart, per database engine.

## Supported databases

Copy-on-write branching supports PostgreSQL, MySQL, MariaDB, MongoDB and ClickHouse. For MySQL, MariaDB, MongoDB and ClickHouse, the branch image must start through the official image's entrypoint (`docker-entrypoint.sh`, or `/entrypoint.sh` for ClickHouse): a snapshot build runs it to seed the data and stops it before the server starts serving. A branch image that starts another way works without `cow`, and fails its snapshot build with it. With `cow`, the branch container runs that entrypoint with the official image's default command (`mysqld` or `mariadbd`, `mongod`), so flags that a custom image sets in its own `CMD` are not applied: pass them in `dbServerArgs`.

## Requirements

* Kubernetes 1.24 or newer.
* A cluster that admits privileged pods on the labelled nodes: the snapshot driver runs privileged, which rules out EKS Fargate and GKE Autopilot.
* Nodes with the `dm_thin_pool` kernel module and a raw block device the snapshot driver can own entirely, such as a local NVMe disk (`cowDbBranching.storage.device`), labelled for the operator to use. If the nodes run LVM themselves, it must be lvm2 2.03.12 or newer. On a test cluster without a spare disk, `cowDbBranching.storage.loopFile` names a sparse file under `cowDbBranching.hostDir` (`/var/lib/mirrord-cow`) to use instead, `cowDbBranching.storage.loopSize` (20Gi) in size; it is not meant for production data.
* An S3 bucket, or an S3-compatible one, that holds the snapshots. The operator writes, reads and deletes there (`s3:PutObject`, `s3:GetObject`, `s3:DeleteObject` and `s3:ListBucket`) through its own AWS credentials (for example an IRSA role on the operator's service account), or through an access key in the Secret `cowDbBranching.store.operatorCredentialsSecret` names (keys `accessKeyId` and `secretAccessKey`). The nodes only read (`s3:GetObject` and `s3:ListBucket`), through the `mirrord-cow-csi` service account, which `cowDbBranching.serviceAccount.annotations` gives an identity, such as a read-only IRSA role, or through a read-only key passed in `cowDbBranching.store.driverEnv`.
* Operator 3.243.0 and operator Helm chart 3.243.0 or newer, and mirrord 3.295.0 or newer on developer machines: older CLIs stop waiting for the first branch of a configuration after `creation_timeout_secs`, while its snapshot is still building.
* Branching turned on for at least one of the supported databases (`operator.pgBranching`, `operator.mysqlBranching`, `operator.mariadbBranching`, `operator.mongodbBranching` or `operator.clickhouseBranching`): the chart refuses `cowDbBranching` without one. `cow` is set per engine, in its `<db>BranchConfig.dbPod`, and other engines ignore it.
* A cluster-wide install: the chart refuses `cowDbBranching` with `namespaced: true`, since the snapshot driver's provisioner needs access to claims in every namespace.

## Turning it on

```yaml
cowDbBranching:
  enabled: true
  # Nodes carrying this label keep snapshots and run copy-on-write branches.
  nodeSelector:
    mirrord.metalbear.co/cow-db-branching: "true"
  storage:
    device: /dev/nvme1n1
  store:
    bucket: my-branch-snapshots
    region: eu-west-1
operator:
  pgBranching: true
  pgBranchConfig:
    dbPod:
      cow: true
```

{% hint style="warning" %}
The snapshot driver runs as a privileged DaemonSet on the labelled nodes: it manages device-mapper devices and mounts volumes into branch pods.
{% endhint %}

To keep other workloads off those nodes, taint them, give the driver a matching toleration in `cowDbBranching.tolerations`, and give branch pods one in `dbPod.tolerations`. Branch pods go only to nodes that run the driver. Each driver serves Prometheus metrics on port 9809 at `/metrics`, including how full its node's pool is.

## Snapshot store

Set an S3-compatible store's endpoint in `cowDbBranching.store.endpoint`. Snapshot builds look its host up in the branch's source namespace first, so the operator does not start with a host that namespace could answer for: a name of one or two labels, a Service port's name `<port>.<tcp|udp|sctp>.<service>`, or any name with a label `any` or `*`. IP addresses and names ending in a dot are accepted; for a store in the cluster, use `<service>.<namespace>.svc.cluster.local`. The same holds for an endpoint the operator's AWS environment or profile sets when `cowDbBranching.store.endpoint` is unset, such as an `AWS_ENDPOINT_URL` set for queue splitting: set `cowDbBranching.store.endpoint` to override it. Set the bucket's region in `cowDbBranching.store.region`. Neither the endpoint nor the region affects the operator's other AWS clients. On a bucket with versioning, deleting an object keeps it as a noncurrent version, so add a lifecycle rule that expires noncurrent versions, or deleted snapshots keep taking space. If a rule deletes a ready snapshot's objects, the next branch of its configuration builds the snapshot again, branches already running on it keep their clones, and branches still waiting for a node to pull it fail. The same happens when a node's pull finds one of the objects missing, shorter than the build wrote it, or corrupt: the branches waiting for that pull fail at once, and the next branch builds the snapshot again.

## When branches share a snapshot

Branches in one namespace share a snapshot when everything that decides what they copy is the same: the engine and its version or image, the copy settings (`mode`, `items`, dump arguments), the source and its credentials, roles, the branch pod's settings that reach its containers (such as `dbServerArgs`), the pod's and its containers' security contexts, the contents of the Secrets and ConfigMaps it mounts (such as source TLS files), the service account, and the operator version. A different copy filter, source or credential gets a snapshot of its own. mirrord policies are not part of that: every branch is checked against the policies that apply to it, with the sources its snapshot was copied from, and a branch they block fails without a snapshot of its own. The namespace that counts is the target's, where the branch is created: branches of different targets' namespaces never share a snapshot, while branches that run in their own [namespace per key](../db-branching.md#a-namespace-per-key) share one when they target the same namespace.

## Snapshot builds

Snapshots are built by a Job in the operator's namespace, which reads copies of the Secrets and ConfigMaps the branch would read, deleted once the build ends. Its volumes follow `dbPod.storage` as a branch's do, as claims that go with the build's pod. On a cluster without a default StorageClass they fall back to node-local `emptyDir`, capped by `operator.dbBranching.databasePodVolumeLimit` (1Gi) for the data and `operator.dbBranching.initPodVolumeLimit` (100Mi) for the dump, and a build whose source does not fit is evicted and fails; set a StorageClass in `dbPod.storage.storageClassName`, or raise those limits. One more, the work volume, holds the image and the layers being uploaded: it is the size of the data volume plus 8 GiB. A build uploads at most the size its data volume requests (`dbPod.storage.dataSize`, the request of an ephemeral `dbPod.volume`, or an `emptyDir`'s `sizeLimit`), rounded up to 4 GiB, plus 4 GiB, compressed, and 1 TiB at most: on a StorageClass that does not enforce the requested size (local-path, NFS, EFS) or rounds it up, a database larger than that fails its build until that size is raised. A data volume of no known size, such as an `emptyDir` without `sizeLimit`, may upload up to 1 TiB, but the work volume then follows `dbPod.storage.dataSize`, so a database larger than `dataSize` runs it out of space or gets the build evicted. Its database and snapshot containers take `dbPod.resources`; the init containers that copy the source set none, as in a branch's pod, since the memory they need follows the size of the source. The snapshot container compresses on up to four cores, as many as its CPU limit allows. If a ResourceQuota in the operator's namespace requires every container to set requests or limits, add a LimitRange there, or the build fails after 10 minutes without a pod. Its default memory limit then caps those init containers, so set it with room for your largest source's dump. At most `cowDbBranching.maxConcurrentBuilds` builds (2) run at once; a snapshot whose build waits for a slot shows as `Building`, and a build running longer than `cowDbBranching.buildTimeoutSeconds` (6 hours) fails. Because the build runs outside the branch's namespace, it cannot use the target's cloud identity: a source read with IAM authentication or from a secret manager cannot be snapshotted, and its branches fail with a message saying to turn `cow` off for that database. A pod volume configured as a PersistentVolumeClaim (`dbPod.volume` or `dbPod.initVolume`) belongs to the branch's namespace as well, and fails its branches the same way. For the same reason, a branch that sets its own `image` fails unless `dbPod.allowedImages` is set and lists that image. A source with so many databases that the build's report of them runs past a few kilobytes cannot be snapshotted either: the build fails, saying to turn `cow` off for it, where a branch copying the source itself still works.

### Network access

The build connects to the source from the operator's namespace, so the source has to accept connections from there, and the build pod needs to reach the bucket, as do the labelled nodes. Network policies of the branch's namespace do not apply to the build, and what it copies becomes the branch's data, so the chart limits builds with a NetworkPolicy of their own: they reach DNS, the bucket (HTTPS anywhere by default, narrowed in `cowDbBranching.buildNetworkPolicy.store`) and the sources you list, nothing else. List each database builds may copy from as an egress rule:

```yaml
cowDbBranching:
  buildNetworkPolicy:
    sources:
      - to:
          - namespaceSelector:
              matchLabels:
                kubernetes.io/metadata.name: databases
        ports:
          - port: 5432
            protocol: TCP
    # For an S3-compatible store on another port, or to narrow the bucket's addresses:
    # store:
    #   - to: [{ ipBlock: { cidr: 10.0.0.0/8 } }]
    #     ports: [{ port: 9000, protocol: TCP }]
```

A build whose source is not listed fails to connect, unless the store rule allows its address and port: by default, a source on port 443 is reachable. NetworkPolicies add up, so another policy in the operator's namespace that allows broad egress to all its pods lets builds out too. The policy takes effect only on clusters whose network plugin enforces NetworkPolicies. On EKS with the Amazon VPC CNI, the CNI's default `standard` value of `NETWORK_POLICY_ENFORCING_MODE` lets a new pod's traffic through until the policy is applied to it, so a build can reach sources not listed here in its first moments; `strict` blocks that traffic from the start. `cowDbBranching.buildNetworkPolicy.enabled: false` leaves it out. A short source host (`postgres`) resolves in the target's namespace, as it does for a branch.

## Waiting for a snapshot

The first branch of a configuration waits while its snapshot is built, which takes as long as copying the source, settling the copy (so that clones do not each rewrite their tables later: PostgreSQL vacuums it, MySQL and MariaDB shut down slowly, ClickHouse merges the parts of each partition, where the volume has room to) and uploading it, and while its node pulls the snapshot; the mirrord CLI keeps waiting past `creation_timeout_secs` meanwhile. A branch whose clone is not made within `cowDbBranching.cloneTimeoutSeconds` (an hour) of its pod's creation, mostly the time a node without the snapshot takes to pull it, fails; raise it for snapshots that take longer to download. A branch whose clone the driver can never make, because its snapshot was deleted meanwhile for example, fails within seconds, saying why. Either way, if the clone is not made yet, the failed branch's pod and its clone claim are deleted; a pull already under way still finishes, but no clone is made from it.

## Snapshot age

Later branches start with the source's data as it was when the snapshot was built, not as it is now. A snapshot no branch used for `cowDbBranching.snapshotIdleTtlSeconds` (a week by default) is deleted with its objects in the bucket, and a snapshot older than `cowDbBranching.snapshotMaxAgeSeconds` (30 days), counted from the start of its build (time it waited for a build slot does not count), is rebuilt for the next branch, without touching the branches already running on it. The chart refuses a max age that is not more than `buildTimeoutSeconds`, since a build that took longer would be too old once ready and be built again forever.

Each snapshot is a cluster-scoped `BranchDatabaseSnapshot` resource: `kubectl get branchdatabasesnapshots` shows each build's phase, and with `-o wide`, why a build failed. Deleting one deletes its objects in the bucket, and the next branch of its configuration builds it again with the source's current data; branches already running on it keep their clones.

## Clone size and node capacity

A clone has the snapshot's size: the copied data times `cowDbBranching.headroomRatio` (1.5) plus `cowDbBranching.headroom` (2Gi), plus a few percent for the filesystem itself. A branch can write about the part added on top of the data. `headroomRatio` cannot be below 1. The size is fixed when the snapshot is built, so changing either reaches existing snapshots only once they are rebuilt. Each clone books `cowDbBranching.booking.ratio` (1.5) times the data its snapshot stores, plus `cowDbBranching.booking.overhead` (0), against its node's pool, never more than its size; the snapshot itself is booked once per node. The scheduler places a clone only on a node where its booking fits. A lower booking fits more clones on a node, but once the clones on a node write more than the pool holds, writes fail for every clone there, so set the booking to the writes your branches make. A clone lives on one node, so a branch whose node goes away is marked `Failed` rather than started again elsewhere. A node that has not pulled the snapshot yet needs room for the snapshot too; for that the operator keeps one StorageClass per snapshot, named `cowDbBranching.storageClassPrefix` (`mirrord-cow`) followed by the snapshot's name and deleted with it. After the prefix changes, a snapshot's class under the earlier prefix stays until the snapshot is deleted. A branch whose clone no node has room for, because the nodes' pools are full for example, keeps waiting and gives the scheduler's or the driver's reason in its `Ready` condition, which also shows how far a node's pull of the snapshot is. A branch already on a clone stays on it if `cow` is turned off for its database; if copy-on-write branching is turned off in the operator, it fails instead of copying its source again.

## Pulling snapshots to nodes

A node pulls at most `cowDbBranching.maxConcurrentPulls` snapshots (2) at once, each with `cowDbBranching.pullConcurrency` (8) requests to the bucket in flight; clones needing another wait for a slot. Each request holds up to about 8 MiB of the driver's memory, and the chart refuses settings whose requests together could take more than half of `cowDbBranching.limits.memory` (1Gi). It skips that check when the limit is unset or not a whole number with an optional unit, such as `1Gi` or `512M`. A clone waiting for its node's pull stays on the snapshot build it started on, even if the snapshot is rebuilt meanwhile, and keeps the pulled snapshot on the node, while the driver is trying to make its clone and for `cowDbBranching.pinTtlSeconds` (an hour, at least 60) after its last try ended. A node is above its high watermark while its thin pool's data or metadata is 80% full or more: it takes no new clones then, and the driver puts a `PoolHighWatermark` Warning event on the Node, repeated every 10 minutes while it stays above. A node removes its copy of a snapshot once no clone has used it for `cowDbBranching.baseRetentionSeconds` (a day), checking every `cowDbBranching.baseRetentionIntervalSeconds` (5 minutes), and sooner, least recently used first, while it is above the high watermark. It records a copy's last use at most every `cowDbBranching.baseLastUsedResolutionSeconds` (an hour), so a copy can go up to that much sooner.

## Turning it off and uninstalling

`helm uninstall` deletes the branches and the snapshots, whose objects in the bucket go with them, and then waits up to two minutes for the clones and the running snapshot builds to be gone before it removes the driver and the operator. The volume group stays on each node's device, with the snapshot copies it holds, and a later install takes it up again. To use the device for something else, remove the volume group on the node (`vgremove` with the name in `cowDbBranching.storage.vg`, `mirrord-cow` by default), or delete the loop file. A clone still mounted after that stays on its node, and a build still running may leave objects in the bucket. Turning `cowDbBranching.enabled` off keeps the snapshots, for turning it on again, and keeps the driver running while `cowDbBranching.store` is set, so branches still on a clone can end and their volumes be removed. Keep the store set while any snapshots are left: the operator needs it to delete their objects when you delete them (`kubectl delete branchdatabasesnapshots --all`) or uninstall the chart. With the store unset, the objects stay in the bucket, and the driver is removed, so unset it only once no branch is on a clone: a clone still mounted then keeps its pod terminating and stays on its node. Each node also removes clones left on it whose volume no longer exists, unless `cowDbBranching.sweepDryRun` is set, which only logs them.

## OpenShift

On OpenShift, the chart adds a SecurityContextConstraints object that admits the privileged `mirrord-cow-csi` driver.
