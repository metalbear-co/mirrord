---
title: "AWS Batch"
description: "Add the mirrord remote bootstrap to an AWS Batch job definition, so developers can attach to the jobs whose tags match, or replace them with local processes."
tags:
  - alpha
  - enterprise
---

# AWS Batch

{% hint style="warning" %}
Targeting AWS Batch jobs is in **alpha**, and may change without notice. It works only in the [Operator-hosted](operator-hosted.md) deployment mode. See [Required versions](README.md#required-versions) for the Operator, bootstrap image and CLI versions.
{% endhint %}

With mirrord, developers can run their local code against real AWS Batch jobs, with each job's environment and arguments. They pick the jobs by the tags the jobs were submitted with, and use them in one of three ways:

* **Attach to a job** with `mirrord exec` or an IDE extension. The job runs its own code, and your local process gets its environment, files and traffic.
* **Run alongside every matching job** with `mirrord up`. Each matching job gets its own local process, and still runs its own code.
* **Replace matching jobs** with `mirrord up` and `replace_task`. A matching job doesn't run its own code: your local process runs in its place, and the job ends with the local process's exit code.

**Platform engineers:** set up the jobs with the steps below. **Developers:** once your platform team has set this up, go to [Selecting jobs by their tags](#selecting-jobs-by-their-tags). Ask the platform team for the service name and environment of the jobs, and for the tags they carry.

## How it works

AWS Batch runs each job of a Fargate or EC2 compute environment as an Amazon ECS task. So you make a job targetable the same way as an [ECS task](ecs.md): the remote bootstrap goes into the job's application container. When the job starts, the bootstrap starts the **workload-companion**, the mirrord process that runs next to your application, connects to the Operator, and serves developers' sessions. The Operator reads the job's tags from AWS, so that developers can select jobs by them.

To set up the jobs:

1. Let the Operator read the jobs' tags ([Let the Operator read job tags](#let-the-operator-read-job-tags)).
2. Add the remote bootstrap to the job definition and name the workload ([Add the remote bootstrap](#add-the-remote-bootstrap)).
3. Connect the jobs to the Operator ([Connect the jobs to the Operator](#connect-the-jobs-to-the-operator)).
4. Optionally, let developers replace jobs ([Allow developers to replace jobs](#allow-developers-to-replace-jobs)).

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
| `<JOB_QUEUE>` | A job queue of the compute environment |

---

## Let the Operator read job tags

The Operator reads each job's tags itself, with `DescribeJobs`, when the job's workload-companion connects. Attach this statement to the Operator's IAM role:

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

The bootstrap needs three variables in the application container's environment:

| Variable | Value |
| --- | --- |
| `LD_PRELOAD` | The path of the bootstrap library, `/opt/mirrord/lib/libmirrord_remote_bootstrap.so` in the examples below. Without it, the image runs without mirrord. |
| `MIRRORD_REMOTE_SERVICE` | `<YOUR_SERVICE_NAME>`. Developers target the jobs as `serverless/<YOUR_SERVICE_NAME>`. |
| `MIRRORD_REMOTE_ENVIRONMENT` | `<YOUR_ENVIRONMENT>`. Developers set it as `target.namespace`. |

Every job of the job definition registers under that service, whichever queue it was submitted to. The bootstrap also sends the job's ID, which Batch sets in `AWS_BATCH_JOB_ID`, so that the Operator can read the job's tags.

A Batch job definition has one of two forms. Use the section for yours.

### With `ecsProperties`

A job definition with `ecsProperties` holds several containers, so a setup container copies the bootstrap into a shared volume, as in [Amazon ECS](ecs.md#add-the-remote-bootstrap). Unlike an ECS task definition, a Batch container has no `entryPoint`, so the shell goes into its `command`. Merge the example into your existing job definition, and keep its other settings:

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

Then add the variables to the container's `environment`:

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

## Connect the jobs to the Operator

A job authenticates as its job role, the way an ECS task authenticates as its task role. Follow [Connecting ECS to the Operator](ecs-operator-hosted.md) with the job role in place of the task role:

1. [Grant the ECS task access](ecs-operator-hosted.md#grant-the-ecs-task-access), once per cluster.
2. [Map the job role into the cluster](ecs-operator-hosted.md#map-the-ecs-task-role-into-the-cluster), with `--principal-arn <JOB_ROLE_ARN>`.
3. Make the EKS API server reachable from the compute environment's subnets:
   * **Public endpoint:** this applies to jobs outside the cluster's VPC, and to jobs in it while the endpoint's private access is off. The jobs need a route to the internet. On Fargate, set `"assignPublicIp": "ENABLED"` in the job definition's `networkConfiguration`, and put the compute environment in subnets that route to an internet gateway. Otherwise, give the compute environment's subnets a NAT gateway. The same route lets the jobs pull images from Amazon ECR. If the endpoint allows public access only from some CIDR ranges, include the jobs' public addresses.
   * **Private endpoint:** follow [Make the EKS API server reachable from ECS](ecs-operator-hosted.md#make-the-eks-api-server-reachable-from-ecs). When the endpoint's private access is on, jobs in the cluster's VPC always use the private endpoint, whatever their route, so they need this too.
4. Add the connection variables to the application container's `environment`: `containerProperties.environment`, or the `environment` of the application container in `ecsProperties`. [Add the connection variables](ecs-operator-hosted.md#add-the-connection-variables) shows how to get their values. Then register the new job definition revision.

### Example: a complete Fargate job definition

This job definition uses `containerProperties` and has everything mirrord needs: the job and execution roles, the bootstrap's variables, the connection variables, a route to a public EKS endpoint, and a log group for the workload-companion's messages. Add your own command and settings, and register it with `aws batch register-job-definition --cli-input-json file://job-definition.json`:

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

* **Execution role:** Fargate needs it to pull the image from Amazon ECR and to send the job's logs to CloudWatch Logs. The AWS managed policy `AmazonECSTaskExecutionRolePolicy` covers both.
* **Size:** size `resourceRequirements` for your job. The workload-companion runs inside the application container and needs little of it.
* **Private EKS endpoint:** leave out `networkConfiguration`, or set `assignPublicIp` to `DISABLED`, and reach the endpoint as in step 3.
* **Logs:** without `logConfiguration`, Batch sends the logs to the `/aws/batch/job` group.

## Allow developers to replace jobs

A job can be replaced only when it turns on **admission**. With admission on, each job waits before its application starts, and asks the Operator whether a developer wants to run it locally instead. When no developer does, the job starts its application as soon as the answer arrives, usually within a second. When a developer does, the job is **held**: its application never starts, and the job waits until the developer's local process exits, then ends with its exit code.

To turn on admission, add this to the application container's `environment`:

```json
{ "name": "MIRRORD_REMOTE_ADMISSION", "value": "1" }
```

| Variable | Value |
| --- | --- |
| `MIRRORD_REMOTE_ADMISSION` | `true` or `1` turns admission on. With any other value, or without the variable, the job starts right away and is never replaced. |
| `MIRRORD_REMOTE_ADMISSION_TIMEOUT` | How long a job waits for the Operator's answer, in whole seconds. Defaults to `5`. mirrord stops waiting one second before the timeout, so set it to `2` or more. With `0` or `1`, jobs are never replaced, and with `1` a job can still wait up to a second before it starts. |

{% hint style="warning" %}
When the Operator is unreachable, or older than the [required version](README.md#required-versions), no answer comes. Every job with admission on then waits the timeout minus one second, 4 seconds by default, before it starts its application. Turn admission on only for jobs used in development, and only with a supported Operator.
{% endhint %}

### Who can replace jobs

Any developer with client access to the jobs' environment and service can replace them. The chart's mirrord user ClusterRoles give that access for every environment and service ([Developer access](operator-hosted.md#developer-access)). To limit who can replace jobs, set the Helm value `operator.sessionsManagerUserRbac` to `false`. Then grant developers `proxy` on `serverlessclientassignments` and `get` on `serverlessdataplanes` through your own ClusterRole. List the `<environment>.<service>` names that each role may use in `resourceNames`, in lowercase, such as `[staging.report-generator]`.

### Retries and timeouts

A replaced job that loses its developer's session ends with `214` ([Exit codes](#exit-codes)). Its own code didn't run. To submit it again, retry on `214` in the job definition's retry strategy. Each attempt goes through admission again:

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

The time a local process runs counts against the replaced job's attempt duration. So give jobs used in development a long `timeout`, such as `{ "attemptDurationSeconds": 86400 }`.

---

## Selecting jobs by their tags

A job's tags are the tags it was submitted with: `--tags` of `aws batch submit-job`, or `tags` in `SubmitJob`. For example, this job matches the filter `company_id: "^1234$"` in the examples below:

```bash
aws batch submit-job --job-name report-1234 --job-queue <JOB_QUEUE> \
  --job-definition <YOUR_SERVICE_NAME> --tags company_id=1234
```

Only those tags count:

* The job definition's tags never become a job's tags, so a filter can't match them.
* `propagateTags`, on the job definition or on `submit-job`, copies tags to the job's ECS task only, not to the job.
* Tags added to a running job count from the next time mirrord in the job reconnects to the Operator.

Select jobs with two settings in the target:

* `target.tag_filter`: a mapping of tag names to regexes. A job matches when it has every named tag, each with a value that its regex matches. A regex matches anywhere in the value, so anchor it with `^` and `$` to match the whole value.
* `target.jq_filter`: a jq program run on `{"tags": {"<name>": "<value>", ...}}`. A job matches when the program outputs `true`.

With both set, a job must match both. An empty `tag_filter` without a `jq_filter` is refused, because it would match every job. Both settings need the Operator: `operator: true` in the config or in the [global configuration](../../installing-mirrord/global-configuration.md), or an [Operator login](../../managing-mirrord/sso.md). See [`target.tag_filter`](https://metalbear.com/mirrord/docs/config/options#target-tag_filter) and [`target.jq_filter`](https://metalbear.com/mirrord/docs/config/options#target-jq_filter).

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

* If no matching job runs yet, mirrord waits up to 10 minutes for one. Then it fails with `timed out connecting to the serverless target's agent through sessions-manager`.
* With Operator **3.244.0** or later, mirrord attaches to every matching job, including jobs that start later. Environment variables and files come from one of them. Your session ends once no matching job has been connected to it for 60 seconds (the default).
* With an older Operator, or with `operator.sessionsManagerMultiReplicaRouting: false`, mirrord attaches to one matching job, and the whole session stays on that job, reconnects included. When the job ends, your session ends too, within about 30 seconds, as a session ends when its target pod is gone.
* The job runs its own code. To run your code in its place, see [Replacing jobs](#replacing-jobs).

### A local process for every matching job

In `mirrord-up.yaml`, a service with a filter gets one local process for every matching job, including the jobs that start later:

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

Each local process starts with its job's environment, and is stopped when its job ends. The jobs still run their own code. The `mirrord up` page calls such a service task-driven, after the ECS task each job runs as: see [Tasks selected by tags](../multiple-concurrent-sessions.md#tasks-selected-by-tags).

The job's arguments are appended to `run.command`. They are everything after the job's program, a script path included. For a job that runs `python generate.py --id 1234`, they are `generate.py --id 1234`, so `run.command` is `["python"]`.

* If the job runs its program through a shell or a wrapper script, such as `["sh", "-c", "python generate.py"]` or an image whose `ENTRYPOINT` is a script, the local process gets the shell's or the script's arguments instead. Give the job its program directly, such as `["python", "generate.py", "--id", "1234"]`.
* If mirrord can't read the job's arguments, for example because they are longer than 64 KiB, `mirrord up` says why, and starts the local process with `run.command` alone.
* The arguments are part of the local process's command line, so other users of your machine can read them, for example with `ps`. If the arguments carry secrets, don't run `mirrord up` on a shared machine.

## Replacing jobs

With `replace_task: true` on the service, a matching job doesn't run its own code. The local process started for it runs in its place, and the job ends with the local process's exit code.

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

* Only jobs with admission turned on in their job definition are replaced ([Allow developers to replace jobs](#allow-developers-to-replace-jobs)). Other matching jobs run their own code.
* Only jobs that start while `mirrord up` runs are replaced. Jobs that already run aren't affected.
* When the filters of several developers match a job, the developer whose `mirrord up` started first gets it.
* Stop `mirrord up` only when your local processes are done: stopping it ends each replaced job with `214`.

### Exit codes

`214` means that mirrord lost the job before its local process exited. The job's own code didn't run, so the job can be retried ([Retries and timeouts](#retries-and-timeouts)).

| What happens | The job's exit code |
| --- | --- |
| The local process exits with a code | That code. A code outside `0` to `255` becomes `1`. |
| The local process is killed by a signal | `128` plus the signal's number, e.g. `137` for `SIGKILL`. `137` can also mean that mirrord ended the local process. |
| mirrord fails before it starts the local process | `214` |
| The `mirrord up` run ends while the job is held: you press Ctrl-C, another service exits, or `mirrord up` loses its watch for jobs | `214`, at once |
| `mirrord up` is killed without a chance to stop, such as with `kill -9` | `214`, within 30 seconds |
| mirrord's connection to the job breaks, and doesn't come back within 30 seconds | `214`, within 30 seconds |
| The developer's machine stops answering without closing its connection, for example when it sleeps | `214`, within about 60 seconds |
| The job is stopped with `aws batch terminate-job` | `143`, as for `SIGTERM`. `mirrord up` stops its local process about 30 seconds later. |

A local process that outlives a killed `mirrord up` doesn't keep its job held.

---

## Limitations

* **Operator-hosted mode only.** mirrord refuses `tag_filter`, `jq_filter` and `replace_task` without `operator: true`, and with MetalBear Cloud.
* **Replacing is `mirrord up` only.** `mirrord exec` and the IDE extensions attach to a job without replacing it.
* **No limit on matched jobs.** A `mirrord up` service starts a local process for every job that its filters match. A broad filter can start many local processes on your machine, so anchor your regexes.
* **No explanation when no job matches.** mirrord only says that it waits. The Operator logs a warning the first time it can't read job tags from AWS, and later failures only at debug level.
* **Operator restarts.** A replaced job survives an Operator restart only if mirrord connects to it again within 30 seconds. Otherwise, it ends with `214`, and `mirrord up` says that the job was lost and stops its local process. `mirrord up` registers again on its own.
* **A sleeping machine keeps taking jobs.** When the machine that runs `mirrord up` sleeps, or loses its network without closing its connections, the Operator still counts its `replace_task` services as running. They take the matching jobs that start meanwhile, also from a developer whose `mirrord up` started later. Each of these jobs ends with `214` after 30 seconds. This lasts until the connection to the Operator fails, which can take minutes. Stop `mirrord up` before you put the machine to sleep.
* **No `--debug`.** `mirrord up --debug` can't name a service with a filter.
* **Not shown in `mirrord ui`.** The matched jobs aren't listed there.
* All the [limitations of workloads outside Kubernetes](README.md#limitations) also apply.

## Troubleshooting

The bootstrap prints nothing by default, not even its errors. With `MIRRORD_LOG=warn` in the application container's `environment`, it prints its warnings and errors, such as `The workload-companion exited before it was ready, the application starts without mirrord`. The workload-companion prints its errors by default. [Collecting logs](../../troubleshooting/collecting-logs.md#workloads-outside-kubernetes) shows how to get more.

When mirrord waits and no job matches, check these causes:

* The job's tags don't match the filters ([Selecting jobs by their tags](#selecting-jobs-by-their-tags)).
* The job's bootstrap is older than the [required version](README.md#required-versions).
* The Operator's role lacks `batch:DescribeJobs` ([Let the Operator read job tags](#let-the-operator-read-job-tags)).
* The job sets `MIRRORD_REMOTE_SERVICE_REPLICA`. It replaces the ECS task ARN, which the Operator ties the job's tags to.

| Symptom | Likely cause |
| --- | --- |
| With `replace_task`, no job matches while many jobs start at once, for example the children of a large array job | AWS slows down the Operator's reads of the jobs' tags, and a job's admission deadline passes before the Operator knows its tags. The job then runs its own code. Raise `MIRRORD_REMOTE_ADMISSION_TIMEOUT` in the job definition. |
| A matched job runs its own code with `replace_task`, and `mirrord up` prints nothing about it | The job definition doesn't set `MIRRORD_REMOTE_ADMISSION`, the job started before `mirrord up`, or it started while `mirrord up` was reconnecting to the Operator. |
| `mirrord up` prints `a task matched that runs its own code, so nothing starts for it` | The job took too long to reach the Operator, and its admission deadline passed first. Raise `MIRRORD_REMOTE_ADMISSION_TIMEOUT` in the job definition. |
| `Read-only file system` or `Permission denied` under `/tmp` | The application container has no writable `/tmp` ([Prerequisites](#prerequisites)). |
| Every job with admission on waits about 4 seconds before it starts | Admission is on, but the job can't reach the Operator, or the Operator is older than the [required version](README.md#required-versions). A job waits the timeout minus one second, 4 seconds by default. |
| Every job runs without mirrord, and its log shows an error of the workload-companion right after the job starts | The workload-companion failed at once, for example because of a typo in the host of `MIRRORD_OPERATOR_API_URL`, or a `MIRRORD_OPERATOR_API_CA_DATA` of another cluster. The job then starts its application without mirrord, at once, whether admission is on or not. [Connecting ECS to the Operator](ecs-operator-hosted.md#troubleshooting) lists the workload-companion's errors. |
| A replaced job ends with `214` | The session was lost before the local process exited ([Exit codes](#exit-codes)), or the job started while the machine that runs `mirrord up` slept ([Limitations](#limitations)). |
| A held job logs `ERROR mirrord_protocol_io: failed to receive message` lines with `CloseFrame` code `4003` and reason `revoked` | The Operator restarted, which closes its connections. The lines are expected then, and harmless. |

A job whose image has no CA certificates, for example without the `ca-certificates` package, logs `no native root CA certificates found!` as a warning when it starts. The warning is harmless: the workload-companion verifies the API server's certificate with `MIRRORD_OPERATOR_API_CA_DATA`, not with the image's certificates.

For connection and authentication problems, see [Connecting ECS to the Operator](ecs-operator-hosted.md#troubleshooting).
