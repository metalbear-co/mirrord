---
title: Playwright
date: 2026-11-27T00:00:00.000Z
lastmod: 2026-11-27T00:00:00.000Z
draft: false
toc: true
tags:
  - team
  - enterprise
description: "Run your Playwright suite against a shared staging cluster, with the services that you changed running on your machine."
---

# Playwright

Use mirrord to run your Playwright suite against a shared staging cluster before you deploy a change. The services that you changed run on your machine with `mirrord up`, and the rest of the app runs in staging. Playwright adds a header to the requests of the browser, and mirrord sends only the requests with your header to your machine. All other requests go to the deployed services, so other users of staging do not see your change.

Without mirrord, to run the suite against a change, you deploy the change to staging, where it affects all users, or you spin up a separate environment for it. A separate environment takes time to spin up, costs money, and is different from staging. With mirrord, you run the suite against real staging as soon as you change the code. An AI coding agent can use the same steps to check its own change.

![The test runner opens the staging frontend in a browser. The browser sends requests with the header baggage: mirrord-session=alice, and the frontend propagates the header to the greeting service. The mirrord agent matches the header and sends the request through the operator to the changed greeting service on your machine. Requests from other users have no header, and the deployed greeting service handles them.](../.gitbook/assets/e2e-tests-header-routing.svg)

The examples on this page use a frontend that serves a page. The JavaScript of the page calls `/api/greeting` on the frontend, and the frontend calls the `greeting` service. You change `greeting` so that it returns `hello from my change`. The deployed `greeting` returns `hello from staging`.

## Prerequisites

* The [mirrord CLI](https://metalbear.com/mirrord/docs/reference/cli).
* [Playwright Test](https://playwright.dev/docs/intro) in your project.
* Access to the staging cluster from your machine or CI runner.
* The [mirrord operator](https://metalbear.com/mirrord/docs/getting-started/quick-start/install-the-operator), with a Team or Enterprise license. With the operator, many developers and CI jobs can use the same service at the same time.
* A frontend that [propagates the header](#propagate-the-header) to the services that you change.

## Run the changed service with mirrord up

Put a `mirrord-up.yaml` file in the directory of the service:

```yaml
services:
  greeting:
    target:
      path: deployment/greeting
      namespace: staging
    http_filter:
      header_filter: '^baggage: (?:.*, *)?mirrord-session={{ key }}(?:[,; ]|$)'
    run:
      command: ["node", "greeting.js"]
```

The service uses the default `split` mode. mirrord steals only the requests that match `header_filter`, and the deployed `greeting` handles all other requests. `{{ key }}` is the session key that you give with `--key`.

The filter matches `mirrord-session` only at the start of the header value or after a comma. Thus a baggage member such as `other-mirrord-session=alice-e2e` does not match. The filter ends at a delimiter: a comma, a semicolon, a space, or the end of the header. Thus the key `alice-e2e` does not match the header of the key `alice-e2e2`. In mirrord older than `3.300.1`, the default filter of `mirrord up` has no delimiters, so set your own filter.

Use only lowercase letters, digits, `-`, and `_` in the key. mirrord puts the key into the filter as regular expression text, so other characters, such as `+` or `.`, can change the match.

Start the service with a key that only your test run uses:

```sh
mirrord up --key alice-e2e
```

When the session is ready, `mirrord up` shows `Ready!`:

```
greeting: session started
greeting: Session key: alice-e2e
greeting: running process
greeting: Ready!
```

{% hint style="info" %}
When an AI agent or a script starts `mirrord up` with no terminal, set `MIRRORD_PROGRESS_MODE=simple` to get one line for each progress step. Add `--no-ui` if you do not need `mirrord ui`.
{% endhint %}

See [mirrord up](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions) for all the options of `mirrord-up.yaml`.

## Add the header in Playwright

The header is `baggage: mirrord-session=<key>`. Give the key to Playwright in the `MIRRORD_KEY` environment variable.

### Add the header to every request

Set `extraHTTPHeaders` in the `use` section of `playwright.config.ts`. Playwright sends these headers with every request of the page, including requests to other hosts ([`extraHTTPHeaders`](https://playwright.dev/docs/api/class-testoptions#test-options-extra-http-headers)):

```ts
import { defineConfig } from '@playwright/test';

export default defineConfig({
  use: {
    baseURL: process.env.BASE_URL,
    extraHTTPHeaders: {
      baggage: `mirrord-session=${process.env.MIRRORD_KEY}`,
    },
  },
});
```

To set the header for one browser context only, pass `extraHTTPHeaders` to [`browser.newContext()`](https://playwright.dev/docs/api/class-browser#browser-new-context).

The tests do not change. To make a test without the header, clear `extraHTTPHeaders` with `test.use()`:

```ts
import { test, expect } from '@playwright/test';

test('shows the greeting from my change', async ({ page }) => {
  await page.goto('/');
  await expect(page.locator('#greeting')).toHaveText('hello from my change');
});

test.describe('without the header', () => {
  test.use({ extraHTTPHeaders: {} });

  test('shows the staging greeting', async ({ page }) => {
    await page.goto('/');
    await expect(page.locator('#greeting')).toHaveText('hello from staging');
  });
});
```

### Add the header to some hosts only

When the page also calls third-party hosts, such as an analytics service or a CDN, send the header only to your staging hosts. Use [`page.route()`](https://playwright.dev/docs/api/class-page#page-route) and [`route.continue()`](https://playwright.dev/docs/api/class-route#route-continue) with a URL pattern. Do not set `extraHTTPHeaders` for these tests:

```ts
import { test, expect } from '@playwright/test';

test.use({ extraHTTPHeaders: {} });

test.beforeEach(async ({ page, baseURL }) => {
  await page.route(`${baseURL}/**`, async (route) => {
    const headers = {
      ...route.request().headers(),
      baggage: `mirrord-session=${process.env.MIRRORD_KEY}`,
    };
    await route.continue({ headers });
  });
});

test('adds the header only to staging requests', async ({ page }) => {
  await page.goto('/');
  await expect(page.locator('#greeting')).toHaveText('hello from my change');
});
```

See [Modify requests](https://playwright.dev/docs/network#modify-requests) on playwright.dev.

## Propagate the header

mirrord sees only the request that reaches `greeting`. The browser sends the header to the frontend, and the frontend makes a new request to `greeting`. The frontend must copy the header to that request. If it does not, the filter does not match, and the deployed `greeting` answers.

* If your services use OpenTelemetry, enable W3C `baggage` propagation. Then the header goes to the next service with no other change.
* If you use a header other than `baggage`, the frontend must copy that header name.

{% hint style="info" %}
**Let your AI agent set this up.** The [`mirrord-header-propagation`](https://github.com/metalbear-co/skills/tree/main/skills/mirrord-header-propagation) skill finds the HTTP, gRPC, and queue flows in your services and enables `baggage` propagation. [Install the mirrord skills](https://metalbear.com/mirrord/docs/use-cases/using-mirrord-with-ai/ai-skills-plugin), then ask your agent to *"propagate the mirrord session header across my services."*
{% endhint %}

For more information, see [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation).

## Run the suite on your machine

1. Start the changed service with `mirrord up --key alice-e2e`.
2. In a second terminal, set the key and the URL of the staging frontend:

   ```sh
   export MIRRORD_KEY=alice-e2e
   export BASE_URL=https://staging.example.com
   ```

3. Run the suite:

   ```sh
   npx playwright test
   ```

4. Stop `mirrord up` with `Ctrl+C`.

The output shows that the test with the header gets the local greeting, and the tests without it get the staging greeting:

```
Running 3 tests using 2 workers
  ✓  1 tests/greeting.spec.ts:3:1 › shows the greeting from my change (545ms)
  ✓  2 tests/greeting-route.spec.ts:15:1 › adds the header only to staging requests (602ms)
  ✓  3 tests/greeting.spec.ts:11:3 › without the header › shows the staging greeting (110ms)
  3 passed (2.1s)
```

## Run the suite in CI

In CI, use `mirrord ci start`. It starts the service in the background and returns, so the next step can run the tests. The session does not take a seat. On the Enterprise plan, the command needs a CI API key. See [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci).

`mirrord ci start` takes the arguments of `mirrord exec` and reads a `mirrord.json` file. It does not read `mirrord-up.yaml`. Put the same target and filter in a `mirrord.json` file:

```json
{
  "target": {
    "path": "deployment/greeting",
    "namespace": "staging"
  },
  "feature": {
    "network": {
      "incoming": {
        "mode": "steal",
        "http_filter": {
          "header_filter": "^baggage: (?:.*, *)?mirrord-session={{ key }}(?:[,; ]|$)"
        }
      }
    }
  }
}
```

`mirrord ci start` returns when the local process starts, before the steal is active. A request that you send at once can still go to the deployed service. Wait until your change answers through staging, then run the tests.

This script works in most CI systems. It makes a unique key from the run ID and the attempt number of GitHub Actions, and a random suffix. Parallel jobs and matrix entries of one run share the run ID, so the random suffix keeps their keys different. Use the run ID of your CI system:

```bash
export MIRRORD_KEY="ci-${GITHUB_RUN_ID}-${GITHUB_RUN_ATTEMPT}-$(openssl rand -hex 4)"
export MIRRORD_PROGRESS_MODE=simple
export BASE_URL=https://staging.example.com

mirrord ci start -f mirrord.json --key "$MIRRORD_KEY" -- node greeting.js

# Wait until requests with the header reach the local service.
ready=0
for i in $(seq 1 60); do
  if curl -s --max-time 5 -H "baggage: mirrord-session=$MIRRORD_KEY" "$BASE_URL/api/greeting" \
    | grep -q "my change"; then
    ready=1
    break
  fi
  sleep 1
done
if [ "$ready" -ne 1 ]; then
  echo "The local service did not get the requests with the header." >&2
  mirrord ci stop
  exit 1
fi

status=0
npx playwright test || status=$?
mirrord ci stop
exit $status
```

The script stops with an error if your change does not answer in 60 tries, so the tests never run against staging only. Replace the `grep` check with a check that only your change passes, for example a version field in the response. On the Enterprise plan, set the `MIRRORD_CI_API_KEY` secret. `mirrord ci start` shows this output, and then the tests run:

```
session started
Session key: ci-<run ID>-<attempt>-<random>
running process
Ready!
mirrord ci files will be stored in .../mirrord/node-1795808950-oXG65na
child pid: 72642
```

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| The tests with the header get the staging response. A request with the header sent directly to the service gets your response. | The frontend does not propagate the header. See [Propagate the header](#propagate-the-header). To see the headers that reach the service, use [`mirrord dump`](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/inspect-live-traffic). |
| The first tests in CI get the staging response, and the later tests pass. | `mirrord ci start` returns before the steal is active. Wait until your change answers, then run the tests. |
| Your session gets the requests of another key, such as `alice-e2e2`. | The filter has no delimiter after the key. End the filter with a delimiter group, as in [the example](#run-the-changed-service-with-mirrord-up). |
| A call from the page to an API on a different origin fails with a CORS error. | `baggage` is not a CORS-safelisted header, so the browser sends a preflight request. Allow `baggage` in `Access-Control-Allow-Headers` of the API, or add the header only to some hosts with `page.route()`. |
| The progress output of `mirrord up` or `mirrord ci start` is unclear in a log file. | There is no terminal. Set `MIRRORD_PROGRESS_MODE=simple`. |

## FAQ

### Do other developers see my change?

No. mirrord sends only the requests with your key to your machine. The deployed service handles all other requests.

### Can several developers and CI jobs run the suite at the same time?

Yes. Give each run a unique key, and use a filter that ends at a delimiter.

### Can I use a header other than `baggage`?

Yes. Change `header_filter` and the header name in `extraHTTPHeaders`. The frontend must then propagate that header name. With `baggage`, OpenTelemetry can propagate the header for you.

### Does `extraHTTPHeaders` send the header to third-party hosts?

Yes. Playwright sends it with every request of the page. To send it only to your hosts, use [`page.route()`](#add-the-header-to-some-hosts-only).

### Why do I use `mirrord up` on my machine and `mirrord ci start` in CI?

`mirrord up` runs in the foreground and stops when you stop it. `mirrord ci start` runs the service in the background, so the CI job can continue to the tests. The CI session does not take a seat.

### Do I need the mirrord browser extension?

No. Playwright adds the header. To send the header from your own browser, see [Debugging from Browser](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic/debug-from-browser).

## See also

* [Cypress](cypress.md)
* [mirrord up](https://metalbear.com/mirrord/docs/using-mirrord/multiple-concurrent-sessions)
* [Filtering Incoming Traffic](https://metalbear.com/mirrord/docs/using-mirrord/incoming-traffic/filter-incoming-traffic)
* [Header Propagation](https://metalbear.com/mirrord/docs/sharing-the-cluster/header-propagation)
* [mirrord for CI](https://metalbear.com/mirrord/docs/use-cases/mirrord-for-ci)
* [Preview Environments in CI](../ci/preview-environments-in-ci.md)
