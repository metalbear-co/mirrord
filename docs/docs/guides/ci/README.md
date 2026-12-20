---
title: CI and Preview Environments
description: Guides that run mirrord in a CI pipeline, so that tests and preview environments of a pull request run against a shared staging cluster.
tags:
  - team
  - enterprise
---

# CI and Preview Environments

These guides run mirrord in a CI pipeline. Each one runs the changed services of a pull request against a shared staging cluster, with no deploy of the change, so that its tests use the real services and data of staging. For why to do this, see [CI/CD Integration](../../use-cases/mirrord-for-ci.md) and [Preview Environments](../../use-cases/preview-environments.md).

| CI system | Guide |
|---|---|
| GitHub Actions | [Preview Environments in CI](../../use-cases/preview-environments-in-ci.md) |
| GitLab CI | [GitLab CI](../../use-cases/ci/gitlab-ci.md) |
| Jenkins | [Jenkins](../../use-cases/ci/jenkins.md) |
