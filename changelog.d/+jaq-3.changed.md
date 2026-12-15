jq filters (`header_jq` HTTP filters and queue splitting's `jq_filter`) are now checked and run with jaq 3, which can change whether some filters match:

- Indexing `null` produces `null` instead of an error, so `.missing.field == null` is `true`. `null | has("key")` is `false` instead of an error.
- `fromjson` reads every JSON value in a string, so a string holding two or more values produces one output per value instead of an error.
- `f as $x | g` binds with the same precedence as in jq.
- A filter that raises an error before its first `true` or `false` doesn't match, as jq stops at the first error. Before, mirrord skipped the error and a later `true` matched. Add `?` to a step that can fail: `.items[] | .sku? == "A1"` instead of `.items[] | .sku == "A1"`.
- A `header_filter_jq` filter can be at most 4 KiB. The agent refuses a longer one when the app listens on the port, and ends the session with an error.
- The agent runs `header_filter_jq` filters in separate processes. A filter that uses more than 250 milliseconds of CPU time or 16 MiB of memory on a header, or recurses too deep, doesn't match the request, and neither does one that runs past `agent.jaq_time_limit`.

See the [jaq 3.0.0 release notes](https://github.com/01mf02/jaq/releases/tag/v3.0.0) for the full list.
