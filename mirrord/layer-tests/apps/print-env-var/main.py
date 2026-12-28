"""Prints what this process got of one environment variable, as `<name>=<value>`.

An unset variable prints as `<name>=None`.
"""

import os
import sys

name = sys.argv[1]
print(f"{name}={os.environ.get(name)}", flush=True)
