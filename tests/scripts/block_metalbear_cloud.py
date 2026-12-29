"""Makes the cluster's DNS answer that no name under `metalbear.com` exists, so that the operator
that the `operator_install` tests install can't reach the MetalBear cloud.

The tests install the released operator, which has `https://app.metalbear.com` compiled in as its
cloud, with an API key that the cloud rejects. Each rejection logs a warning in production. Without
DNS for the zone, the operator's key exchange, license fetch and telemetry fail on the lookup and
never reach production.

On kind and minikube, `cluster_test` runs this program with the cluster's `KUBECONFIG` every time the
target runs, also on a cluster that it already set up. So the program adds the block only when it is
missing, and stops when the Corefile already names the zone some other way. It replaces the CoreDNS
pods on every run, so a run that patched the ConfigMap and failed before it replaced them doesn't
leave the next run with pods that haven't loaded the block yet. The tests check from inside the
cluster that the zone is blocked before they install anything.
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

# How long the new CoreDNS pods may take to be ready, and then the old ones to stop, the same time
# that the runner gives the cluster's system pods to be ready.
COREDNS_TIMEOUT = "120s"


def kubectl(*arguments):
    if not run(["kubectl", *arguments, *KUBE_SYSTEM]):
        sys.exit(f"`kubectl {' '.join(arguments)}` failed.")


def kubectl_output(*arguments):
    result = subprocess.run(["kubectl", *arguments, *KUBE_SYSTEM], capture_output=True, text=True, check=False)
    if result.returncode != 0:
        sys.exit(f"`kubectl {' '.join(arguments)}` failed: {result.stderr}")
    return result.stdout


def main():
    corefile = kubectl_output("get", "configmap", "coredns", "--output", "jsonpath={.data.Corefile}")
    if BLOCK not in corefile:
        if ZONE in corefile:
            sys.exit(
                f"The CoreDNS Corefile already mentions `{ZONE}`, but not as this block:\n{BLOCK}"
                "Remove that block from the `coredns` ConfigMap in `kube-system`, or delete the cluster."
            )
        patch = {"data": {"Corefile": BLOCK + corefile}}
        kubectl("patch", "configmap", "coredns", "--type", "merge", "--patch", json.dumps(patch))
    old_pods = kubectl_output("get", "pods", "--selector", "k8s-app=kube-dns", "--output", "name").split()
    if not old_pods:
        sys.exit("Found no CoreDNS pods with the label `k8s-app=kube-dns` in `kube-system`.")
    # The running pods would see the change only once the kubelet syncs the ConfigMap into them and
    # CoreDNS's `reload` plugin checks it again, which can take a while. New pods read it when they
    # start.
    kubectl("rollout", "restart", "deployment", "coredns")
    kubectl("rollout", "status", "deployment", "coredns", f"--timeout={COREDNS_TIMEOUT}")
    # `rollout status` doesn't count pods that are stopping, and a CoreDNS pod that is stopping
    # answers for a few more seconds. One that started before the patch may still resolve the zone.
    kubectl("wait", "--for=delete", *old_pods, f"--timeout={COREDNS_TIMEOUT}")


if __name__ == "__main__":
    main()
