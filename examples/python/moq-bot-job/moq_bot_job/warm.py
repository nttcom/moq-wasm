"""Imports a bot module ahead of its request and runs it as `__main__` once one arrives."""

import importlib
import json
import os
import runpy
import sys


def main() -> None:
    module = sys.argv[1]
    ready_fd = int(sys.argv[2])
    importlib.import_module(module)
    os.write(ready_fd, b"1")
    os.close(ready_fd)
    line = sys.stdin.readline()
    if not line:
        return
    request = json.loads(line)
    sys.argv = [module, *request["args"]]
    os.environ.update(request["env"])
    # Only its dependencies stay imported; runpy warns when the module itself is in sys.modules.
    del sys.modules[module]
    runpy.run_module(module, run_name="__main__", alter_sys=True)


if __name__ == "__main__":
    main()
