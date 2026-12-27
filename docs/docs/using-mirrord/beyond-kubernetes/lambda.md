---
title: "AWS Lambda"
description: "Add the mirrord Lambda layer to an AWS Lambda function and connect it to the MetalBear Cloud sessions-manager, so developers can handle its invocations locally with mirrord."
tags:
  - alpha
  - team
  - enterprise
---

# AWS Lambda

{% hint style="warning" %}
Targeting AWS Lambda functions is in **alpha**, and may change without notice.
{% endhint %}

This guide makes an AWS Lambda function targetable as a [workload outside Kubernetes](README.md). A developer runs the function's handler **locally**, and the invocations meant for them run on their machine instead of in Lambda. Their handler has the function's network, environment variables, and deployed files while it runs. The function is connected to the [MetalBear Cloud sessions-manager](metalbear-cloud.md), so you don't need a Kubernetes cluster or the mirrord Operator. At a glance, the setup is:

1. Publish the mirrord layer and add it to the function ([Add the layer](#add-the-layer)).
2. Set the layer's variables on the function ([Set the variables](#set-the-variables)).
3. Allow outbound HTTPS from the function to MetalBear ([Allow outbound HTTPS](#allow-outbound-https)).
4. [Verify](#verify) that a developer session handles a tagged invocation.

Only invocations tagged with a developer's session key reach their machine. Every other invocation runs in Lambda as before, and starts nothing.

## Prerequisites

1. A MetalBear account and an [API key](README.md#api-key), `<API_KEY>`, generated at [app.metalbear.com](https://app.metalbear.com).
2. A function deployed as a **.zip file archive**, on an **Amazon Linux 2023** runtime: Node.js 20 and later, Python 3.12 and later, Java 21 and later, .NET 8 and later, Ruby 3.3 and later, or `provided.al2023`. Container image functions and Amazon Linux 2 runtimes aren't supported.
3. The function's timeout set to at least **30 seconds**. A developer's handler must answer before it.
4. The AWS CLI, with permission to publish layers and update the function's configuration.

Throughout this guide, replace:

| Placeholder | Value |
| --- | --- |
| `<REGION>` | The AWS region the function runs in |
| `<FUNCTION_NAME>` | The name of the function |
| `<YOUR_ENVIRONMENT>` | A name for the environment the function runs in, e.g. `staging` |
| `<LAYER_ARN>` | The ARN of the layer version from [Add the layer](#add-the-layer) |

`<YOUR_ENVIRONMENT>` is free-form: it's how a developer names the function they want. It must be identical on the function and in developers' mirrord configs.

---

## Add the layer

{% hint style="info" %}
TODO: where the layer zip is published, and its versions.
{% endhint %}

Publish the layer zip for the function's architecture, `arm64` or `x86_64`, in the function's region:

```bash
aws lambda publish-layer-version --region <REGION> \
  --layer-name mirrord \
  --zip-file fileb://mirrord-lambda-hub-arm64.zip \
  --compatible-architectures arm64 \
  --query LayerVersionArn --output text
```

The command prints the layer version's ARN, `<LAYER_ARN>`. Add it to the function, next to its other layers:

```bash
aws lambda update-function-configuration --region <REGION> \
  --function-name <FUNCTION_NAME> \
  --layers <LAYER_ARN>
```

`--layers` replaces the function's layer list, so include the ARNs of its existing layers too.

## Set the variables

Add these to the function's environment variables:

| Variable | Value |
| --- | --- |
| `AWS_LAMBDA_EXEC_WRAPPER` | `/opt/mirrord/bin/mirrord-lambda-hub` |
| `MIRRORD_REMOTE_ENVIRONMENT` | `<YOUR_ENVIRONMENT>`. Developers set it as `target.namespace`. |
| `MIRRORD_SESSIONS_MANAGER_API_KEY` | `<API_KEY>` |

Developers target the function as `serverless/<FUNCTION_NAME>`. To give it another name, set `MIRRORD_REMOTE_SERVICE`.

```bash
aws lambda update-function-configuration --region <REGION> \
  --function-name <FUNCTION_NAME> \
  --environment 'Variables={AWS_LAMBDA_EXEC_WRAPPER=/opt/mirrord/bin/mirrord-lambda-hub,MIRRORD_REMOTE_ENVIRONMENT=<YOUR_ENVIRONMENT>,MIRRORD_SESSIONS_MANAGER_API_KEY=<API_KEY>}'
```

`--environment` replaces the function's variables, so include its existing ones too. Anyone who can read the function's configuration can read the API key. To keep it from them, encrypt the variable with a [customer managed KMS key](https://docs.aws.amazon.com/lambda/latest/dg/configuration-envvars-encryption.html) that they can't use.

A `provided.al2023` function ignores `AWS_LAMBDA_EXEC_WRAPPER`. Start its `bootstrap` through the wrapper instead:

```bash
#!/bin/sh
exec /opt/mirrord/bin/mirrord-lambda-hub ./my-handler
```

Optional variables:

| Variable | Default | Value |
| --- | --- | --- |
| `MIRRORD_HUB_ATTACH_TIMEOUT` | `20` | How many seconds a tagged invocation waits for a session to take it, before it runs in Lambda. At most half of the invocation's remaining time is used. |
| `MIRRORD_HUB_INVOCATION_PORT` | `8080` | The local port the layer offers invocations on. Change it if the function listens on `8080` itself. |
| `MIRRORD_HUB_LOG` | `info` | The layer's log filter. |

{% hint style="warning" %}
Don't add the layer to a function whose Function URL has the auth type `NONE`. Anyone who can invoke the function can tag an invocation, and make it wait for the attach timeout.
{% endhint %}

## Allow outbound HTTPS

The function only makes outbound connections, to the hosts in [Network access](metalbear-cloud.md#network-access). A function that isn't attached to a VPC has internet access. A function attached to a VPC needs a route to the internet through a NAT gateway, and a security group that allows outbound TCP 443.

---

## Verify

1. **Untagged invocations**: invoke the function as usual. It answers as before.
2. **Developer session**: with the [developer setup](metalbear-cloud.md#developer-setup), start the handler locally, as in [Running your handler locally](#running-your-handler-locally), and send a tagged invocation. It reaches the local handler, and the function's CloudWatch logs show `A mirrord session served an invocation`.

## Running your handler locally

Developers use a mirrord config with `"operator": false`, a `serverless/` target, and `steal` mode:

```json
{
  "operator": false,
  "target": {
    "path": "serverless/<FUNCTION_NAME>",
    "namespace": "<YOUR_ENVIRONMENT>"
  },
  "key": "<YOUR_SESSION_KEY>",
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^baggage: .*mirrord-session={{ key }}.*$"
        }
      }
    }
  }
}
```

and run the handler with `mirrord exec`, under a [runtime interface client](https://docs.aws.amazon.com/lambda/latest/dg/runtimes-api.html) for its language, for example:

```bash
mirrord exec -f mirrord.json -- python -m awslambdaric app.handler
```

mirrord serves the Lambda Runtime API to the command, so a handler built with a custom runtime, such as one using `aws-lambda-go` or Rust's `lambda_runtime`, runs as it is. The session starts with the first tagged invocation, and the command starts once it does. Without `steal` mode, mirrord refuses to start the session.

Tag an invocation with a `baggage` entry `mirrord-session=<YOUR_SESSION_KEY>`:

| Invocation | Where the tag goes |
| --- | --- |
| Function URL, API Gateway HTTP API | The `baggage` header, for example `curl -H "baggage: mirrord-session=<YOUR_SESSION_KEY>" ...` |
| `aws lambda invoke` | `custom.baggage` in the client context, for example `--client-context $(echo -n '{"custom":{"baggage":"mirrord-session=<YOUR_SESSION_KEY>"}}' \| base64)` |
| SQS | A `baggage` message attribute. A batch is tagged only when all its messages carry the same one. |

The `header_filter` matches the `baggage` of an invocation with an HTTP request, so several developers can share the function, each with their own key.

### Files

The handler reads the function's deployed code, in `/var/task`, and EFS mounts, under `/mnt`, from the function. It reads `/tmp` and `/opt`, which holds the function's layers, from your machine, unless [`feature.fs.read_only`](https://metalbear.com/mirrord/docs/config#feature.fs.read_only) names them. Name only the directories you need, such as `^/opt/my-layer(/|$)`: a broad `^/opt/` also sends your local tools' own reads under `/opt`, such as those of a Homebrew Python, to the function.

***

## How It Works

1. **A tagged invocation starts an agent.** The layer starts a mirrord agent in the function's execution environment, which registers with sessions-manager.
2. **Your session takes the invocation.** It runs on your machine, while Lambda waits for its answer. Until then, your handler has the function's network, environment variables, and files.
3. **The agent stops before the answer.** The layer stops the agent, and returns your handler's answer, or its error, as the invocation's result.
4. **Unclaimed invocations run in Lambda.** If no session takes a tagged invocation within the attach timeout, the function runs it.

## Limitations

* **`steal` mode only.** Mirroring isn't supported.
* **Between invocations, the session has no agent.** DNS lookups, file operations, and new connections wait for the next tagged invocation. The session stays open however long that takes, until you stop `mirrord exec`.
* **Connections close with the invocation.** Connections the handler opens during an invocation close when it's answered, so connection pools must reconnect.
* **Concurrent invocations.** Your handler gets one invocation at a time. A new outgoing connection can go through the agent of another concurrent invocation, and then closes when that invocation is answered.
* **The tag isn't authenticated.** See the warning in [Set the variables](#set-the-variables).
* **The execution role's permissions.** Your handler gets the function's environment, including the credentials of its execution role.

## Troubleshooting

The layer's messages appear in the function's CloudWatch logs. For problems that don't depend on the platform, see [MetalBear Cloud Sessions-Manager](metalbear-cloud.md#troubleshooting).

| Symptom | Likely cause |
| --- | --- |
| `mirrord is disabled for this execution environment, running the function without it` | The layer can't start. The rest of the message says why, such as a runtime on Amazon Linux 2 ([Prerequisites](#prerequisites)). |
| Tagged invocations run in Lambda after a delay, with `No mirrord session took the invocation` | No session with that key is running, the key doesn't match the session's `header_filter`, or `MIRRORD_REMOTE_ENVIRONMENT` doesn't match `target.namespace`. |
| `The invocation has too little time left for a mirrord session` | The function's timeout is too short ([Prerequisites](#prerequisites)). |
| `an AWS Lambda target needs feature.network.incoming.mode set to steal` | Set `feature.network.incoming.mode` to `steal` in the mirrord config. |
| A connection timeout to sessions-manager or `app.metalbear.com` | Outbound HTTPS is blocked ([Allow outbound HTTPS](#allow-outbound-https)). |
