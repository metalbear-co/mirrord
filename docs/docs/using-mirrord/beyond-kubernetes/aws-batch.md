---
title: "AWS Batch"
description: "Add the mirrord remote bootstrap to an AWS Batch job definition, so developers can attach to the jobs whose tags match, or replace them with local processes."
tags:
  - alpha
  - enterprise
---

# AWS Batch

{% hint style="warning" %}
Targeting AWS Batch jobs is in **alpha**, and may change without notice. It works only in the [Operator-hosted](operator-hosted.md) deployment mode, and requires the Operator and the remote bootstrap image **3.243.0 or later**, and the mirrord CLI **3.295.0 or later**.
{% endhint %}

AWS Batch runs each job of a Fargate or EC2 compute environment as an Amazon ECS task, so a job is made targetable as a [workload outside Kubernetes](README.md) the same way an [ECS task](ecs.md) is. On top of that, developers can pick jobs by their tags:

* `mirrord exec` and the IDE extensions attach to a job whose tags match, while the job runs its own code.
* A `mirrord up` service starts one local process for every matching job, with that job's environment and arguments.
* With `replace_task`, a matching job doesn't run its own code. The local process runs in its place, and the job ends with the local process's exit code.

At a glance, the setup is:

1. Let the Operator read the jobs' tags ([Let the Operator read job tags](#let-the-operator-read-job-tags)).
2. Add the remote bootstrap to the job definition and name the workload ([Add the remote bootstrap](#add-the-remote-bootstrap)).
3. Connect the jobs to the Operator ([Connect the jobs to the Operator](#connect-the-jobs-to-the-operator)).
4. To let developers replace jobs, turn on admission in the job definition ([Replacing jobs](#replacing-jobs)).

## Prerequisites

1. The [Operator-hosted sessions-manager](operator-hosted.md) enabled on an EKS cluster, with an IAM role for the Operator's ServiceAccount, set with the `sa.roleArn` Helm value. To create the role, follow AWS's [IAM roles for service accounts](https://docs.aws.amazon.com/eks/latest/userguide/associate-service-account-role.html): the cluster needs an IAM OIDC provider, and the role's trust policy must allow `system:serviceaccount:mirrord:mirrord-operator`, the Operator's ServiceAccount.
2. An AWS Batch compute environment on Fargate or EC2. Batch on EKS and multi-node parallel jobs aren't supported.
3. An application image based on glibc 2.30 or later, and not on musl, such as Alpine. See [Application container requirements](README.md#application-container-requirements).
4. A job role on the job definition: `jobRoleArn` with `containerProperties`, or `taskRoleArn` with `ecsProperties`.
5. A writable `/tmp` in the application container. If the job definition sets `readonlyRootFilesystem`, mount a volume at `/tmp`.

Throughout this guide, replace:

| Placeholder | Value |
| --- | --- |
| `<YOUR_SERVICE_NAME>` | A name for the jobs you target, e.g. `report-generator` |
| `<YOUR_ENVIRONMENT>` | A name for the environment the jobs run in, e.g. `staging` |
| `<YOUR_APPLICATION_IMAGE>` | Your job's existing image |
| `<JOB_ROLE_ARN>` | The ARN of the job definition's job role |
| `<EXECUTION_ROLE_ARN>` | The ARN of the job definition's execution role, which Fargate uses to pull images and send logs |
| `<LOG_GROUP>`, `<REGION>` | An existing CloudWatch Logs group for the jobs' logs, and its region |
| `<CLUSTER_ENDPOINT>`, `<CLUSTER_NAME>`, `<CLUSTER_CA_DATA>` | The EKS cluster's endpoint, name and certificate authority, collected as in [Add the connection variables](ecs-operator-hosted.md#add-the-connection-variables) |
| `<OPERATOR_ROLE_NAME>` | The name of the IAM role in the Operator's `sa.roleArn` |

---

## Let the Operator read job tags

The Operator reads each job's tags itself, with `DescribeJobs`, when the job's task registers. Attach this statement to the Operator's IAM role:

```bash
aws iam put-role-policy --role-name <OPERATOR_ROLE_NAME> \
  --policy-name mirrord-batch-job-tags \
  --policy-document '{
    "Version": "2012-10-17",
    "Statement": [
      { "Effect": "Allow", "Action": "batch:DescribeJobs", "Resource": "*" }
    ]
  }'
```

`DescribeJobs` has no resource-level permissions, so the statement lets the Operator read every job in the account, including each job's command and environment variables. To limit it to the regions your jobs run in, add a condition on `aws:RequestedRegion`. The job's role needs no extra permission.

Without the statement, the Operator logs a warning, jobs have no tags, and no tag filter matches them.

## Add the remote bootstrap

A Batch job definition has one of two forms. Use the section for yours.

### With `ecsProperties`

A job definition with `ecsProperties` holds several containers, so a setup container copies the bootstrap into a shared volume, as in [Amazon ECS](ecs.md#add-the-remote-bootstrap). Unlike an ECS task definition, a Batch container has no `entryPoint`, so the shell goes into its `command`. Merge the example into your existing job definition, keeping its other settings:

```json
{
  "ecsProperties": {
    "taskProperties": [
      {
        "taskRoleArn": "<JOB_ROLE_ARN>",
        "volumes": [
          { "name": "mirrord" }
        ],
        "containers": [
          {
            "name": "install-mirrord-remote-bootstrap",
            "image": "ghcr.io/metalbear-co/mirrord-remote-bootstrap:3.243.0",
            "essential": false,
            "command": [
              "/bin/sh",
              "-c",
              "cp /opt/mirrord/lib/libmirrord_remote_bootstrap.so /mirrord/libmirrord_remote_bootstrap.so"
            ],
            "mountPoints": [
              { "sourceVolume": "mirrord", "containerPath": "/mirrord" }
            ]
          },
          {
            "name": "app",
            "image": "<YOUR_APPLICATION_IMAGE>",
            "essential": true,
            "dependsOn": [
              { "containerName": "install-mirrord-remote-bootstrap", "condition": "SUCCESS" }
            ],
            "mountPoints": [
              { "sourceVolume": "mirrord", "containerPath": "/opt/mirrord/lib", "readOnly": true }
            ],
            "environment": [
              { "name": "LD_PRELOAD", "value": "/opt/mirrord/lib/libmirrord_remote_bootstrap.so" },
              { "name": "MIRRORD_REMOTE_SERVICE", "value": "<YOUR_SERVICE_NAME>" },
              { "name": "MIRRORD_REMOTE_ENVIRONMENT", "value": "<YOUR_ENVIRONMENT>" }
            ]
          }
        ]
      }
    ]
  }
}
```

### With `containerProperties`

A job definition with `containerProperties` holds a single container, so bake the bootstrap into the application image:

```dockerfile
FROM <YOUR_APPLICATION_IMAGE>
COPY --from=ghcr.io/metalbear-co/mirrord-remote-bootstrap:3.243.0 \
  /opt/mirrord/lib/libmirrord_remote_bootstrap.so /opt/mirrord/lib/libmirrord_remote_bootstrap.so
```

and add the variables to the container's `environment`:

```json
{
  "containerProperties": {
    "image": "<YOUR_IMAGE_WITH_THE_BOOTSTRAP>",
    "jobRoleArn": "<JOB_ROLE_ARN>",
    "environment": [
      { "name": "LD_PRELOAD", "value": "/opt/mirrord/lib/libmirrord_remote_bootstrap.so" },
      { "name": "MIRRORD_REMOTE_SERVICE", "value": "<YOUR_SERVICE_NAME>" },
      { "name": "MIRRORD_REMOTE_ENVIRONMENT", "value": "<YOUR_ENVIRONMENT>" }
    ]
  }
}
```

Without `LD_PRELOAD` in the job definition, the image runs without mirrord.

### Name the workload

| Variable | Value |
| --- | --- |
| `LD_PRELOAD` | The path of the bootstrap library, as above. |
| `MIRRORD_REMOTE_SERVICE` | `<YOUR_SERVICE_NAME>`. Developers target the jobs as `serverless/<YOUR_SERVICE_NAME>`. |
| `MIRRORD_REMOTE_ENVIRONMENT` | `<YOUR_ENVIRONMENT>`. Developers set it as `target.namespace`. |

Every job of the job definition registers under that service, whichever queue it was submitted to. The bootstrap also sends the job's ID, which Batch sets in `AWS_BATCH_JOB_ID`, so that the Operator can read the job's tags.

## Connect the jobs to the Operator

A job authenticates as its job role, the way an ECS task authenticates as its task role. Follow [Connecting ECS to the Operator](ecs-operator-hosted.md) with the job role in place of the task role:

1. [Grant the ECS task access](ecs-operator-hosted.md#grant-the-ecs-task-access), once per cluster.
2. [Map the job role into the cluster](ecs-operator-hosted.md#map-the-ecs-task-role-into-the-cluster), with `--principal-arn <JOB_ROLE_ARN>`.
3. Make the EKS API server reachable from the compute environment's subnets. When the cluster's endpoint is public, the jobs need only a route to the internet: on Fargate, `"assignPublicIp": "ENABLED"` in the job definition's `networkConfiguration`, with the compute environment in subnets that route to an internet gateway, or else a NAT gateway for the compute environment's subnets. The same route lets them pull images from Amazon ECR. If the endpoint limits public access to some CIDR ranges, include the jobs' public addresses. When private access is enabled too, jobs in the cluster's VPC resolve the endpoint to the private one, whatever their route. When the jobs use the private endpoint, follow [Make the EKS API server reachable from ECS](ecs-operator-hosted.md#make-the-eks-api-server-reachable-from-ecs).
4. Add the connection variables, whose values [Add the connection variables](ecs-operator-hosted.md#add-the-connection-variables) shows how to collect, to the application container's `environment`: `containerProperties.environment`, or the `environment` of the application container in `ecsProperties`. Then register the new job definition revision.

### A complete job definition

This job definition, for Fargate and with `containerProperties`, has everything mirrord needs: the job and execution roles, the bootstrap's variables and the connection variables, a route to a public EKS endpoint, and a log group where the companion's messages go. Add your own command and settings, and register it with `aws batch register-job-definition --cli-input-json file://job-definition.json`:

```json
{
  "jobDefinitionName": "<YOUR_SERVICE_NAME>",
  "type": "container",
  "platformCapabilities": ["FARGATE"],
  "containerProperties": {
    "image": "<YOUR_IMAGE_WITH_THE_BOOTSTRAP>",
    "jobRoleArn": "<JOB_ROLE_ARN>",
    "executionRoleArn": "<EXECUTION_ROLE_ARN>",
    "resourceRequirements": [
      { "type": "VCPU", "value": "1" },
      { "type": "MEMORY", "value": "2048" }
    ],
    "networkConfiguration": { "assignPublicIp": "ENABLED" },
    "logConfiguration": {
      "logDriver": "awslogs",
      "options": {
        "awslogs-group": "<LOG_GROUP>",
        "awslogs-region": "<REGION>",
        "awslogs-stream-prefix": "<YOUR_SERVICE_NAME>"
      }
    },
    "environment": [
      { "name": "LD_PRELOAD", "value": "/opt/mirrord/lib/libmirrord_remote_bootstrap.so" },
      { "name": "MIRRORD_REMOTE_SERVICE", "value": "<YOUR_SERVICE_NAME>" },
      { "name": "MIRRORD_REMOTE_ENVIRONMENT", "value": "<YOUR_ENVIRONMENT>" },
      { "name": "MIRRORD_OPERATOR_API_URL", "value": "<CLUSTER_ENDPOINT>" },
      { "name": "MIRRORD_OPERATOR_EKS_CLUSTER_NAME", "value": "<CLUSTER_NAME>" },
      { "name": "MIRRORD_OPERATOR_API_CA_DATA", "value": "<CLUSTER_CA_DATA>" }
    ]
  }
}
```

Fargate needs the execution role to pull the image from Amazon ECR and to send the job's logs to CloudWatch Logs; the AWS managed policy `AmazonECSTaskExecutionRolePolicy` covers both. Size `resourceRequirements` for your job: mirrord's companion runs inside the application container and needs little of it. With a private EKS endpoint, leave out `networkConfiguration`, or set `assignPublicIp` to `DISABLED`, and reach the endpoint as in step 3. Without `logConfiguration`, Batch sends the logs to the `/aws/batch/job` group.

---

## Selecting jobs by their tags

A serverless target selects jobs by their tags: the tags given to the job when it was submitted, with `--tags` of `aws batch submit-job` (`tags` in `SubmitJob`), as `DescribeJobs` returns them. Only those tags count. Tags added to a running job count from the next time its mirrord connects to the Operator. The job definition's tags never become a job's tags, so a filter can't match them. `propagateTags`, on the job definition or on `submit-job`, copies the job's and the job definition's tags to the job's ECS task only, not to the job. Select jobs with two settings:

* `target.tag_filter`: a mapping of tag names to regexes. A job matches when it has every named tag, each with a value its regex matches. A regex matches anywhere in the value, so anchor it with `^` and `$` to match the whole value.
* `target.jq_filter`: a jq program run on `{"tags": {"<name>": "<value>", ...}}`. A job matches when the program outputs `true`.

With both set, a job must match both. Both need the Operator: `operator: true` in the config or the [global configuration](../../installing-mirrord/global-configuration.md), or an [Operator login](../../managing-mirrord/sso.md). An empty `tag_filter` without a `jq_filter` is refused, because it would match every job.

### Attaching to a job

With `mirrord exec` or an IDE extension, set the filter in `mirrord.json`:

```json
{
  "operator": true,
  "target": {
    "path": "serverless/<YOUR_SERVICE_NAME>",
    "namespace": "<YOUR_ENVIRONMENT>",
    "tag_filter": { "company_id": "^1234$" }
  }
}
```

mirrord waits up to 10 minutes for a matching job when none runs yet, and then fails with `timed out connecting to the serverless target's agent through sessions-manager`. Among several, it attaches to one. The whole session stays on that job, reconnects included. When the job ends, the session ends too, at most about 30 seconds later: once the job's mirrord companion has been gone for that long, the Operator tells the session that the job is gone, as a session ends when its target pod is gone. The job runs its own code. See [`target.tag_filter`](https://metalbear.com/mirrord/docs/config/options#target-tag_filter) and [`target.jq_filter`](https://metalbear.com/mirrord/docs/config/options#target-jq_filter).

### A local process for every matching job

In `mirrord-up.yaml`, a service with a filter gets one local process for every matching job:

```yaml
common:
  operator: true
services:
  reports:
    target:
      path: serverless/<YOUR_SERVICE_NAME>
      namespace: <YOUR_ENVIRONMENT>
      tag_filter:
        company_id: "^1234$"
    run:
      command: ["python"]
```

Each local process starts with its job's environment, and with the job's arguments appended to `run.command`, and is stopped when its job ends. The arguments are everything after the job's program, a script path included: for a job that runs `python generate.py --id 1234`, they are `generate.py --id 1234`, so `run.command` is `["python"]`. The jobs still run their own code. See [Tasks selected by tags](../multiple-concurrent-sessions.md#tasks-selected-by-tags).

The arguments are those the job container's first process started with. When that process is a shell or a wrapper script, for example with a `command` of `["sh", "-c", "python generate.py"]`, or an image whose `ENTRYPOINT` is a script that runs the program, the arguments are the shell's or the script's. Give the job its program directly, in the exec form, such as `["python", "generate.py", "--id", "1234"]`.

When mirrord can't read the job's command line, for example when it is longer than 64 KiB, `mirrord up` says why and starts the local process with `run.command` alone.

The job's arguments are part of the local process's command line, so other users of your machine can read them, for example with `ps`. If the arguments carry secrets, don't run `mirrord up` on a shared machine.

## Replacing jobs

With `replace_task: true` on the service, a matching job doesn't run its own code: the local process started for it runs in its place, and the job ends with the local process's exit code.

```yaml
common:
  operator: true
services:
  reports:
    target:
      path: serverless/<YOUR_SERVICE_NAME>
      namespace: <YOUR_ENVIRONMENT>
      tag_filter:
        company_id: "^1234$"
    replace_task: true
    run:
      command: ["python"]
```

Only jobs that turn on admission are replaced. Add it to the application container's `environment`:

```json
{ "name": "MIRRORD_REMOTE_ADMISSION", "value": "1" }
```

| Variable | Value |
| --- | --- |
| `MIRRORD_REMOTE_ADMISSION` | `true` or `1` turns admission on. Without it, or with any other value, the job starts as it does without mirrord's admission, with no delay, and is never replaced. |
| `MIRRORD_REMOTE_ADMISSION_TIMEOUT` | How long a job waits for the Operator's answer, in whole seconds. Defaults to `5`. With `0` or `1`, the job is never replaced, though with `1` it can still wait up to a second for mirrord to connect to it. |

With admission on, the bootstrap holds the job's application before it starts, and asks the Operator whether a developer replaces the job. A job that no `replace_task` service matches starts its application as soon as the answer arrives, usually within a second. A job that one matches is held until its local process exits.

{% hint style="warning" %}
When the Operator is unreachable, or older than 3.243.0, no answer comes, and every job with admission on waits almost the full `MIRRORD_REMOTE_ADMISSION_TIMEOUT` before it starts its application: mirrord gives up on the answer a second before the timeout. Turn admission on only for jobs used in development, and only with a supported Operator.
{% endhint %}

A `replace_task` service replaces only the jobs that start while `mirrord up` runs. Jobs that already run aren't affected. When the filters of several developers match a job, the developer whose `mirrord up` started first gets it.

Any developer with client access to the jobs' environment and service can replace them. The chart's mirrord user ClusterRoles give that access for every environment and service ([Developer access](operator-hosted.md#developer-access)). To limit who can replace jobs, set the Helm value `operator.sessionsManagerUserRbac` to `false`. Then grant developers `proxy` on `serverlessclientassignments` and `get` on `serverlessdataplanes` through your own ClusterRole. List the `<environment>.<service>` names that each role may use in `resourceNames`, in lowercase, such as `[staging.report-generator]`.

### Exit codes

| Local process | The job's exit code |
| --- | --- |
| Exits with a code | That code. A code outside `0` to `255` becomes `1`. |
| Killed by a signal | `128` plus the signal's number, e.g. `137` for `SIGKILL`. `137` can also mean that mirrord ended the local process. |
| mirrord fails before it starts the local process | `214` |
| The run ends while the job is held, for any reason: another service exits, a watch fails, or you press Ctrl-C | `214`, at once |
| Session lost: `mirrord up` is killed without a chance to stop, such as with `kill -9`, or its connection to the job doesn't come back within 30 seconds | `214`, within 30 seconds. A local process that outlives a killed `mirrord up` doesn't keep the job held. |
| The developer's machine stops answering without closing its connection, for example when it sleeps | `214`, within about 60 seconds. |
| The job is stopped with `aws batch terminate-job` | `143`, as for `SIGTERM`. Its local process is stopped about 30 seconds later. |

To submit a lost job again, retry on `214` in the job definition's retry strategy. Each attempt goes through admission again:

```json
{
  "retryStrategy": {
    "attempts": 2,
    "evaluateOnExit": [
      { "onExitCode": "214", "action": "RETRY" },
      { "onExitCode": "*", "action": "EXIT" }
    ]
  }
}
```

A replaced job counts the time its local process runs against its attempt duration, so give jobs used in development a long `timeout`, such as `{ "attemptDurationSeconds": 86400 }`. `aws batch terminate-job` stops a replaced job, which ends with `143`, and about 30 seconds later, `mirrord up` stops its local process.

---

## Limitations

* **Operator-hosted mode only.** mirrord refuses `tag_filter`, `jq_filter` and `replace_task` without `operator: true`, and with MetalBear Cloud.
* **Replacing is `mirrord up` only.** `mirrord exec` and the IDE extensions attach to a job without replacing it.
* **No limit on matched jobs.** A `mirrord up` service starts a local process for every job its filters match.
* **No reason for a miss.** When no job matches, mirrord says that it waits, and the Operator logs a warning the first time it can't read job tags from AWS, and later failures at debug level.
* **Operator restarts.** A replaced job survives an Operator restart only if mirrord connects to it again within 30 seconds. Otherwise, it ends with `214`, and `mirrord up` says that the job was lost and stops its local process. `mirrord up` registers again on its own. A job held across an Operator restart logs `ERROR mirrord_protocol_io: failed to receive message` lines with `CloseFrame` code `4003` and reason `revoked`, as the restart closes its connections. They're expected there.
* **A sleeping machine keeps taking jobs.** When the machine that runs `mirrord up` sleeps, or loses its network without closing its connections, the Operator still counts its `replace_task` services as running. They take the matching jobs that start meanwhile, also from a developer whose `mirrord up` started later. Each of these jobs ends with `214` after 30 seconds. This lasts until the connection to the Operator fails, which can take minutes. Stop `mirrord up` before you put the machine to sleep.
* **No `--debug`.** `mirrord up --debug` can't name a service with a filter.
* **Not shown in `mirrord ui`.** The matched jobs aren't listed there.
* All the [limitations of workloads outside Kubernetes](README.md#limitations) also apply.

## Troubleshooting

The bootstrap prints nothing by default, not even its errors. With `MIRRORD_LOG=warn` in the application container's `environment`, it prints its warnings and errors, such as `The workload-companion exited before it was ready, the application starts without mirrord`. The mirrord companion prints its errors by default. [Collecting logs](../../troubleshooting/collecting-logs.md#workloads-outside-kubernetes) shows how to get more.

| Symptom | Likely cause |
| --- | --- |
| mirrord waits, and no job matches | The job's tags don't match the filters, the job's bootstrap is older than 3.243.0, the Operator's role lacks `batch:DescribeJobs` ([Let the Operator read job tags](#let-the-operator-read-job-tags)), or the job sets `MIRRORD_REMOTE_SERVICE_REPLICA`, which replaces the ECS task ARN that the Operator ties the job's tags to. |
| With `replace_task`, no job matches while many jobs start at once, for example the children of a large array job | AWS slows down the Operator's reads of the jobs' tags, and a job's admission deadline passes before the Operator knows its tags. The job then runs its own code. Raise `MIRRORD_REMOTE_ADMISSION_TIMEOUT` in the job definition. |
| A matched job runs its own code with `replace_task` | The job definition doesn't set `MIRRORD_REMOTE_ADMISSION`, or the job started before `mirrord up`. |
| `mirrord up` says that the Operator's answer didn't reach a matched job within `MIRRORD_REMOTE_ADMISSION_TIMEOUT` | The job took the time to reach the Operator, and its admission deadline passed first. Raise `MIRRORD_REMOTE_ADMISSION_TIMEOUT` in the job definition. |
| `Read-only file system` or `Permission denied` under `/tmp` | The application container has no writable `/tmp` ([Prerequisites](#prerequisites)). |
| Every job with admission on waits about 4 seconds before it starts | Admission is on, but the job can't reach the Operator, or the Operator is older than 3.243.0. mirrord gives up on the answer a second before `MIRRORD_REMOTE_ADMISSION_TIMEOUT`. |
| Every job runs without mirrord, and its log shows an error of the mirrord companion right after the job starts | The companion failed at once, for example because of a typo in the host of `MIRRORD_OPERATOR_API_URL`, or a `MIRRORD_OPERATOR_API_CA_DATA` of another cluster. The job then starts its application without mirrord, at once, whether admission is on or not. [Connecting ECS to the Operator](ecs-operator-hosted.md#troubleshooting) lists the companion's errors. |
| A replaced job ends with `214` | The session was lost before the local process exited ([Exit codes](#exit-codes)), or the job started while the machine that runs `mirrord up` slept ([Limitations](#limitations)). |

A job whose image has no CA certificates, for example without the `ca-certificates` package, logs `no native root CA certificates found!` as a warning when it starts. The warning is harmless: the companion verifies the API server's certificate with `MIRRORD_OPERATOR_API_CA_DATA`, not with the image's certificates.

For connection and authentication problems, see [Connecting ECS to the Operator](ecs-operator-hosted.md#troubleshooting).
