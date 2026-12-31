# Telemetry / Analytics

mirrord sends anonymous usage statistics to our systems.
We don't store IP addresses, and a random key is used as an identifier for each user. In mirrord for Teams, a random key identifying the operator used is sent as well.

Data collected is session duration and what features were used (steal/mirror/fs mode, etc).
This helps us to improve the product and by better understanding our users.
Types of data sent:
1. Feature on/off
2. Feature enum value (steal/mirror, read/write)
3. Feature count (how many ports in `listen_ports`)

When there's an error, we send the name of the error (out of a hard-coded list, so there's no risk of any sensitive data being sent).

## Commands

mirrord reports each run of a mirrord command with an anonymous event that has the name of the command, such as `exec` or `operator status`. The name comes from a fixed list of mirrord's own commands. No argument, flag value, path or config value is included.

The command doesn't send the event itself, so it doesn't wait for the server. It adds the event to the file `~/.mirrord/command-reports.jsonl`, which holds only the events, the time at which each was added, and up to where the file has been sent. A separate `mirrord report-command` process, which the commands that run within the same second share, removes the file about a second later, sends its events, and exits. It ends itself when it hasn't finished about 6 seconds after it started.

The command adds the event while it runs. A command that ends sooner waits until the event is in the file, which takes about a millisecond, and for a second at most when the file system of `~/.mirrord` doesn't answer.

mirrord sends these events on a best-effort basis, and each event at most once. An event is lost when `mirrord report-command` is stopped before it sends the event, or when it can't reach the server in time.

These runs send no such event:
- process 1 of a container, which starts no `mirrord report-command`. Its event is sent only if another command in the same container starts one.
- a command that mirrord's help hides: mostly commands that mirrord itself and the IDE extensions run, and a few commands that are alpha, deprecated or not supported on the platform, such as `mirrord vpn`
- a `mirrord` process that mirrord itself started: each service that `mirrord up` runs, the daemon of `mirrord ui`, and the commands that `mirrord tui` runs
- `mirrord completions` and `mirrord up list`, which are made for shells and IDE extensions to run in the background. A person who runs them sends no event either.
- a run that only prints help or the version, such as `mirrord exec --help` or `mirrord help exec`, and a command line that mirrord rejects. `mirrord container` is the exception: it can send the event even when it rejects the container command after `--`, or only prints its help.
- a run whose config file only the command itself can read, such as a config on standard input (`-f -`) or from a pipe (`-f <(...)`)
- a run on Windows: mirrord sends this event on Linux and macOS only
- a run with a limit on the size of the files that it writes (`ulimit -f`), or with `~/.mirrord` on a file system that doesn't support file locks

The command decides whether the event is off before it adds the event to the file. The event is off when one of these turns telemetry off:
- `MIRRORD_TELEMETRY=false`, or `--no-telemetry` on a command that has the flag
- `telemetry: false` in the mirrord config file that `-f` or `MIRRORD_CONFIG_FILE` names, or in the user-wide `~/.mirrord/mirrord.json`, which `mirrord config set telemetry false` writes. As for the events of a session, `MIRRORD_TELEMETRY=true` overrides these files. They turn this event off for every command, also for one that doesn't read them itself, such as `mirrord mcp`.
- `common.telemetry: false` in the `mirrord-up.yaml` that `-f` names, and for `mirrord up` and `mirrord preview` also in the one of the working directory

mirrord doesn't fill in the templates of a config file for this decision. So a file that mentions `telemetry` and has a template tag (`{{` or `{%`) turns the event off, as does a file that mentions `telemetry` and isn't valid, or that can't be read.

## `mirrord mcp`

`mirrord mcp` sends one anonymous event when an MCP client connects. The event has which client it is, out of a fixed list, and, when the version of the client is a semantic version, its major, minor and patch numbers. `mirrord mcp` also sends one event for each tool call, with the name of the tool, how the call ended and how long it took. No tool argument or result is included, and a call to a tool that `mirrord mcp` doesn't have reports no name.

The events of this section don't follow a mirrord config file. To disable them, use the environment variable below.

## `mirrord up`

`mirrord up` emits one additional anonymous event per invocation summarizing the multi-service configuration: the number of services, which YAML fields are populated and across how many services, which run types (`exec` / `container`) are used, whether a custom `--key` was provided, the success/failure outcome, and (on failure) a coarse error category (`config_validation` / `service_crash` / `internal_error`). No service names, config values, target paths, or command arguments are included.

The opt-out below disables this event as well; setting `common.telemetry: false` in `mirrord-up.yaml` is honored the same way as `telemetry: false` in a regular mirrord config.

## `mirrord tui`

The terminal interface sends reports on the following events:
- TUI start
- a mirrord session was launched from the targets view
- preview environments were stopped - with how many that one command stopped
- TUI exit - with how many times each tab was switched to

Every one of these carries a random identifier for the run, so the events of a single run can be grouped;
it is generated per run and is not stored or reused. No target names, namespaces, cluster identifiers or
config values are included.

The opt-out below disables all of it.

## `mirrord operator install` and `mirrord operator uninstall`

Each run of `mirrord operator install` and `mirrord operator uninstall` sends one anonymous event with the outcome of the run and how long it took. The outcome is success, failure, that the user declined the confirmation prompt, or that the user stopped the command (for example with Ctrl+C). For `mirrord operator uninstall`, the outcome can also be that no operator was installed. When the run fails or is stopped, the event also has the step that it ended in, from a fixed list (for example "fetching the manifest" or "waiting for the operator"). The `mirrord operator install` event also has whether an API key was given, with `--api-key` or `--from-signup`, and whether the command created the organization's operator API key.

No API key, claim URL, cluster ID, Kubernetes context, namespace name or manifest content is included.

These commands do not read a mirrord config file. To disable their events, use the environment variable below.

## Disabling

Telemetry can be disabled by specifying the following in the mirrord config file:
```json
{"telemetry": false}
```

Alternatively, on the commands that have the flag, such as `mirrord exec` and `mirrord wizard`, it is disabled via command-line flag:

```bash
mirrord wizard --no-telemetry
```

The environment variable `MIRRORD_TELEMETRY=false` also turns off the event of each command that the "Commands" section describes. It is the only way to disable the other events of `mirrord operator install`, `mirrord operator uninstall` and `mirrord mcp`, which don't follow a mirrord config file:

```bash
MIRRORD_TELEMETRY=false mirrord operator install
```
