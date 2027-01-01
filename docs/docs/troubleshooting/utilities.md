---
title: Utilities
date: 2026-02-02T12:59:39.000Z
description: Lightweight options that provide additional insight when debugging mirrord
---

# Troubleshooting Utilities

## Response Header Injection
Indicate whether the request was handled by mirrord.

{% hint style="info" %}
This feature requires at least mirrord-agent version **3.163.0**.
{% endhint %}

### Use Case
When debugging, it’s often useful to know how a response was handled by mirrord after being intercepted.
This option helps verify mirrord’s routing decisions and understand whether the intercepted traffic was forwarded to the local process or passed through to its original destination.

### Header behavior
When enabled, the mirrord agent automatically adds a `mirrord-agent` header to HTTP responses handled by mirrord.

#### Possible values for the header:
- `forwarded-to-client`: The mirrord agent intercepted the request, sent it to the local process, and then passed back the response (mirrord handled it).
- `passed-through`: The mirrord agent intercepted the request, sent it to its original destination, and then passed back the response (the request was not handled by the local process). For example, if a request doesn’t match active filters, it will be passed to the original destination.

Header injection is disabled by default.
You can enable it with the following configuration in the `mirrord.json` file:

```json
{
  "agent": {
    "inject_headers": true
  }
}
```

You can see all the agent configuration options [here](https://metalbear.com/mirrord/docs/config#agent).

## Latency Diagnose
The `mirrord diagnose latency` command helps identify network latency issues between your local environment and the target workload. It measures round-trip time (RTT) across multiple iterations and reports latency statistics, making it useful when mirrord feels slow or requests take longer than expected.

### When to use this
Use this command if you experience:

- Slow request/response times when using mirrord
- Unexpected delays compared to running locally or in-cluster
- Network issues between your machine and the Kubernetes cluster

```bash
mirrord diagnose latency [OPTIONS]
```
Options

`-f, --config-file <CONFIG_FILE>`: Specify a config file to use.

`-h, --help`: Print help information.

#### Example
```bash
mirrord diagnose latency
```

```bash
...
* 89/100 iterations completed, last iteration took 397ms
...
✓ Latency statistics: min=40ms, max=397ms, avg=47ms
  ✓ using operator
    ✓ operator license valid
    ✓ user credentials prepared
    ✓ session started
      ✓ connected to the target

```
**Iterations:** mirrord performs multiple RTT checks to smooth out transient spikes.

**min / max / avg:**
- `min` represents best-case latency
- `max` highlights potential spikes or instability
- `avg` is usually the most useful indicator for overall performance

## Session Timings
The `mirrord diagnose timings` command shows where the time of your latest session went. This is useful when a session takes long to start, or when your application starts or responds slower with mirrord than without it, and you want to know what the time goes to.

The output has up to three sections:

- **Session start** is what the operator did before your application could start, phase by phase. It is shown for sessions that use an operator which records it.
- **Application calls** is what your application then waited on mirrord for. While your application runs, mirrord counts every call it does not leave to your machine: name lookups, file operations, outgoing connections. Those calls go through mirrord to the cluster. A read that mirrord answers from data it already fetched is counted too, and shows as a fast call. Calls mirrord leaves to your machine are not counted, and neither is your application's own code.
- **Incoming requests** is how long your application took to answer the requests other services sent it through mirrord, per route. It is shown for sessions that steal or mirror HTTP traffic.

Nothing has to be turned on. The calls are counted where mirrord intercepts them, so the language of your application does not matter.

```bash
mirrord diagnose timings [OPTIONS]
```
Options

`--session <SESSION>`: Show this session instead of the latest one of this machine. The id is what `mirrord exec` prints as "session ID".

`-f, --config-file <CONFIG_FILE>`: Config file to use for reaching the operator. Without it, the session's own cluster is asked.

`--json`: Print one JSON object with a key per section (`session_start`, `application`). Every key is `null` when this machine has no session to show.

`-h, --help`: Print help information.

#### Example
```bash
mirrord diagnose timings
```

```bash
Session:  5E1D5B32275A0332 (deployment/sqs-consumer, mirrord 3.292.0)
Started:  2026-11-25T01:11:54Z

Session start
What the operator did before your application could start.
The start took 1 min 18 s. The longest phase was queue_splits (waiting for the queue split to be ready), 93% of it: 1 min 13 s.

+---------------------+--------------------------------------------------------+------------+-------+------------------+
| Phase               | What it is                                             |       Took | Share | Kubernetes calls |
+---------------------+--------------------------------------------------------+------------+-------+------------------+
| target_lookup       | finding the target and checking your permissions on it |     1.29 s |    1% | 3 calls, 180 ms  |
| config_and_policies | reading the configuration and policies of the target   |     686 ms |    0% | 5 calls, 410 ms  |
| session_acquire     | registering the session                                |     977 ms |    1% | 2 calls, 95 ms   |
| queue_splits        | waiting for the queue split to be ready                | 1 min 13 s |   93% | 41 calls, 2.30 s |
| agent_create        | creating the agent                                     |     705 ms |    0% | 1 call, 48 ms    |
| agent_wait_ready    | waiting for the agent to start and accept connections  |     1.45 s |    1% |                  |
| agent_connect       | connecting to the agent                                |     177 ms |    0% |                  |
| total               |                                                        | 1 min 18 s |       |                  |
+---------------------+--------------------------------------------------------+------------+-------+------------------+

Slowest Kubernetes calls:
 310 ms  PATCH /apis/apps/v1/namespaces/*/deployments/*                                 (queue_splits)
 190 ms  LIST /apis/policies.mirrord.metalbear.co/v1alpha/namespaces/*/mirrordpolicies  (config_and_policies)
  62 ms  GET /apis/apps/v1/namespaces/*/deployments/*                                   (target_lookup)

Application calls
What your application waited on mirrord for. Updated 2026-11-25T01:13:40Z (1s ago).

+------------------+-------+----------+----------+
| Kind             | Calls |    Total |  Slowest |
+------------------+-------+----------+----------+
| file stat        |    44 |   7.65 s | 206.0 ms |
| name lookup      |     3 | 693.7 ms | 299.6 ms |
| file read        |     2 | 366.0 ms | 203.1 ms |
| file open        |     1 | 200.4 ms | 200.4 ms |
| outgoing connect |     1 |   1.5 ms |   1.5 ms |
| all              |    51 |   8.91 s | 299.6 ms |
+------------------+-------+----------+----------+

Slowest calls:
 299.6 ms  name lookup  redis.queue-splitting.svc.cluster.local
 230.6 ms  name lookup  redis.queue-splitting.svc.cluster.local
 206.0 ms  file stat    /srv/demo-app/plugins/plugin-22.yaml

Suggestions:
- 40 file lookups under `/srv/demo-app/plugins` went to the cluster (about 6.94 s) and every one came back "not found". Add "(?-i)^/srv/demo-app/plugins/" to `feature.fs.not_found` to give the same answer without the round trip, or to `feature.fs.local` if those files are on your machine.

Incoming requests
How long your application took to answer the requests mirrord sent it.

+---------------+----------+---------+----------+--------+
| Route         | Requests |   Total |  Slowest | Failed |
+---------------+----------+---------+----------+--------+
| POST /orders  |       12 |  1.56 s | 420.0 ms |      1 |
| GET /orders/* |      340 |  1.02 s |  35.2 ms |      0 |
| GET /health   |       96 | 48.0 ms |   2.1 ms |      0 |
+---------------+----------+---------+----------+--------+
```

**Phase:** the operator's own name for a step, with a few words on what it is. A phase the session did not need is not listed.

**Took / Share:** how long a phase took, and its part of the whole start. The line above the table names the longest phase, which is where to look first. A phase marked "did not finish" is the one the start stopped in. When the session connected more than once while it started, a **Connect** column says which connect each phase belongs to.

**Kubernetes calls:** how many requests the operator made to the Kubernetes API during a phase, and how long they took together. The slowest of them are listed under the table with the phase they belong to. Names in a request are replaced by `*`, so the list shows which kind of object was slow, not which one. The column is empty for a phase that made no call, and for an operator that does not count them yet.

**Keeping session start timings across operator restarts:** the operator keeps the timings of its most recent sessions in memory, so a restart or an upgrade of the operator forgets them. To keep them, give the operator a file on a volume that outlives its pod, with these Helm values:

```yaml
operator:
  extraEnv:
    OPERATOR_SESSION_TIMINGS_FILE: /var/lib/mirrord/session-timings.json
  extraVolumes:
    - name: session-timings
      persistentVolumeClaim:
        claimName: mirrord-operator-session-timings
  extraVolumeMounts:
    - name: session-timings
      mountPath: /var/lib/mirrord
```

The folder must be writable by the operator. The operator reads the file when it starts, and writes it every 10 seconds while sessions start and once more when it stops. An `emptyDir` volume instead keeps the timings across a container restart only. With more than one operator replica, give each replica a file of its own: replicas that share one file overwrite each other's timings.

**Sessions on several clusters:** the operator you connect to gathers the steps that the operator of every cluster took for your session. The session start section then shows all of them on one timeline: **At** is when a step started, counted from the session's first step, and **Cluster** is where it ran. A **By cluster** table sums up each cluster's part, and the last line names the cluster that finished last and its slowest step, which is usually why the start took as long as it did.

**Calls:** how many calls of that kind mirrord handled instead of your machine. Most of them are a round trip to the cluster; a read answered from data mirrord already fetched is not.

**Total / Slowest:** how long your application waited for those answers, all together and for the single longest call. Time spent sending and receiving data over connections is not included.

**Slowest calls:** the slowest single calls, each at least a tenth of a second, with what they were for: the host of a name lookup, the path of a file operation, the address of a connection.

**Suggestions:** printed only when the numbers alone settle what to change, so most sessions show none.

**Incoming requests:** one row per method and route, with how many requests mirrord sent your application there, how long it took to start answering them in total and at the slowest, and how many failed (no answer, or a 5xx status). The route is the path without its query string, with every part that looks like an id replaced by `*`: query strings and headers are never kept, because they can carry your users' data. A request mirrord had to send again counts once per attempt.

The application's numbers are kept in `~/.mirrord/timings`, one file per session, and never leave your machine. The 10 newest are kept, and older ones are removed once they are a day old. They follow the application within about a second, and a process that is killed keeps its calls in the summary. Sessions started with `mirrord container` leave no file. To turn the counting off, set [`experimental.call_timings`](https://metalbear.com/mirrord/docs/config#experimental-call_timings) to `false`.

The operator keeps the start of recent sessions in memory, so a session it no longer remembers, or an operator that does not record this yet, shows one line under "Session start" and the application's numbers below it.
