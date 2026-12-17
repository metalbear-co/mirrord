"""Makes the cluster's DNS answer that no name under `metalbear.com` exists, so that the operator
that the `operator_install` tests install can't reach the MetalBear cloud.

The tests install the released operator, which has `https://app.metalbear.com` compiled in as its
cloud, with an API key that the cloud rejects. Each rejection logs a warning in production. Without
DNS for the zone, the operator's key exchange, license fetch and
telemetry fail on the lookup and never reach production.

`cluster_test` runs this program with the cluster's `KUBECONFIG` every time the target runs, also on
a cluster that it already set up, so the program changes CoreDNS only when its zone is missing. The
tests check from inside the cluster that the zone is blocked before they install anything.
"""

import json
import subprocess
import sys

from mirrord_tools import run

# The server block that CoreDNS serves for the zone. CoreDNS sends a query to the block of the
# longest zone that holds the name, so this block takes the zone from the cluster's catch-all block.
# `template` answers every query in the zone with NXDOMAIN and forwards nothing.
ZONE = "metalbear.com:53"
BLOCK = f"""{ZONE} {{
    template ANY ANY {{
        rcode NXDOMAIN
    }}
}}
"""

KUBE_SYSTEM = ["--namespace", "kube-system"]

# How long the restarted CoreDNS may take to roll out. Its image is already on the node, so this
# only waits for its pods to start, and the runner gives the system pods the same time to be ready.
ROLLOUT_TIMEOUT = "120s"


def kubectl(*arguments):
    if not run(["kubectl", *arguments, *KUBE_SYSTEM]):
        sys.exit(f"`kubectl {' '.join(arguments)}` failed.")


def main():
    corefile = subprocess.run(
        ["kubectl", "get", "configmap", "coredns", *KUBE_SYSTEM, "--output", "jsonpath={.data.Corefile}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if corefile.returncode != 0:
        sys.exit(f"Failed to read the CoreDNS ConfigMap: {corefile.stderr}")
    if ZONE in corefile.stdout:
        return

    patch = {"data": {"Corefile": BLOCK + corefile.stdout}}
    kubectl("patch", "configmap", "coredns", "--type", "merge", "--patch", json.dumps(patch))
    # The running pods would see the change only once the kubelet syncs the ConfigMap into them and
    # CoreDNS's `reload` plugin checks it again, which can take a minute or more. New pods read it
    # when they start, so the block holds before the tests start.
    kubectl("rollout", "restart", "deployment", "coredns")
    kubectl("rollout", "status", "deployment", "coredns", f"--timeout={ROLLOUT_TIMEOUT}")


if __name__ == "__main__":
    main()
