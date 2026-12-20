---
title: End-to-End Tests
description: Guides that run a browser test suite against a shared staging cluster, with the services that you changed running on your machine or in CI.
tags:
  - team
  - enterprise
---

# End-to-End Tests

These guides run a browser test suite against the frontend of a shared staging cluster. mirrord sends the requests of the tests to the services that you changed, which run on your machine or in CI, and all other requests go to staging as usual. Other developers and agents use the same staging at the same time.

| Test runner | Guide |
|---|---|
| Playwright | [Playwright](../../using-mirrord/connecting-tools/playwright.md) |
| Cypress | [Cypress](../../using-mirrord/connecting-tools/cypress.md) |
