#!/bin/sh
# A fake kubeconfig exec credential helper that counts its runs.
#
# Usage: count_helper_runs.sh <runs file> <ExecCredential file>
# Appends one line to the runs file, then prints the ExecCredential.
echo run >> "$1"
cat "$2"
