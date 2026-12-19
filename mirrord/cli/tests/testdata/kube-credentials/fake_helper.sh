#!/bin/sh
# A fake kubeconfig exec credential helper for `kube_credential_helper_runs.rs`.
#
# Usage: fake_helper.sh <folder> <user>
#
# Appends "<process> <user>" to <folder>/runs-<TEST_RUN_TAG>, where <process> says which mirrord
# process ran it. Prints <folder>/credential-<TEST_RUN_TAG>.json, then replaces that file with
# <folder>/next-credential-<TEST_RUN_TAG>.json, if there is one, for the next run.
process=cli
if [ -n "${MIRRORD_UP_SERVICE+set}" ]; then process=service; fi
if [ -n "${MIRRORD_AGENT_CONNECT_INFO+set}" ]; then process=intproxy; fi
echo "$process $2" >> "$1/runs-$TEST_RUN_TAG"
cat "$1/credential-$TEST_RUN_TAG.json"
if [ -f "$1/next-credential-$TEST_RUN_TAG.json" ]; then
  mv "$1/next-credential-$TEST_RUN_TAG.json" "$1/credential-$TEST_RUN_TAG.json"
fi
