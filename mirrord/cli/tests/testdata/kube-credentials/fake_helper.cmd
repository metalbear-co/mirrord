@echo off
rem A fake kubeconfig exec credential helper for `kube_credential_helper_runs.rs`.
rem
rem Usage: fake_helper.cmd <folder> <user>
rem
rem Appends "<process> <user>" to <folder>\runs-<TEST_RUN_TAG>, where <process> says which mirrord
rem process ran it. Prints <folder>\credential-<TEST_RUN_TAG>.json, then replaces that file with
rem <folder>\next-credential-<TEST_RUN_TAG>.json, if there is one, for the next run.
setlocal
set "process=cli"
if defined MIRRORD_UP_SERVICE set "process=service"
if defined MIRRORD_AGENT_CONNECT_INFO set "process=intproxy"
>>"%~1\runs-%TEST_RUN_TAG%" echo %process% %~2
type "%~1\credential-%TEST_RUN_TAG%.json"
if exist "%~1\next-credential-%TEST_RUN_TAG%.json" move /y "%~1\next-credential-%TEST_RUN_TAG%.json" "%~1\credential-%TEST_RUN_TAG%.json" >nul
