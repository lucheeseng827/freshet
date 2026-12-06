#!/usr/bin/env python3
"""Print a workspace's publishable crates in the order crates.io must receive them.

    python3 .github/scripts/crate_order.py core   # the planner core, its own workspace
    python3 .github/scripts/crate_order.py .      # everything built on it

A crate is publishable unless its manifest says `publish = false`. Each one is
printed after every publishable crate of the same workspace it depends on, because
crates.io refuses a crate whose dependency it does not have yet. A dev-dependency
with no version is dropped from the published manifest, so it does not order
anything. Ties are broken by name, so the order is the same on every run.

The release workflow publishes the crates in this order, one `cargo publish -p`
each. Standard library only; it needs `cargo` on PATH.
"""

import json
import subprocess
import sys


def publish_order(workspace):
    out = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1", "--locked"],
        cwd=workspace,
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    packages = json.loads(out)["packages"]
    # `publish` is null when any registry may take the crate, [] for `publish = false`.
    publishable = {p["name"]: p for p in packages if p["publish"] is None}
    needs = {}
    for name, package in publishable.items():
        needs[name] = set()
        for dep in package["dependencies"]:
            if dep["name"] not in publishable or dep["name"] == name:
                continue
            if dep["kind"] == "dev" and dep["req"] == "*":
                continue
            needs[name].add(dep["name"])
    order = []
    while needs:
        ready = sorted(name for name, deps in needs.items() if not deps)
        if not ready:
            raise SystemExit(f"crate_order: a dependency cycle among {sorted(needs)}")
        for name in ready:
            order.append(name)
            del needs[name]
        for deps in needs.values():
            deps.difference_update(ready)
    return order


def main(argv):
    if len(argv) != 2:
        print(__doc__.strip().splitlines()[0], file=sys.stderr)
        print("usage: crate_order.py <workspace-dir>", file=sys.stderr)
        return 2
    for name in publish_order(argv[1]):
        print(name)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
