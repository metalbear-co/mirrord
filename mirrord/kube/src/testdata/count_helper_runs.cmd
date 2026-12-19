@echo off
rem A fake kubeconfig exec credential helper that counts its runs.
rem
rem Usage: count_helper_runs.cmd <runs file> <ExecCredential file>
rem Appends one line to the runs file, then prints the ExecCredential.
echo run>>"%~1"
type "%~2"
