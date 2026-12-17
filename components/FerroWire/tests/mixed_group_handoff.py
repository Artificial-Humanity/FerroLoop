#!/usr/bin/env python3
"""Run group handoff against both Wire builds in the FerroLoop test sandbox."""

import argparse
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
import time


ROOT = Path(__file__).resolve().parents[3]
FIXTURE = Path(__file__).with_name("fixtures") / "mixed_group_handoff.rs"
LIBRARIES = ("fl_wire", "fl_core", "fl_store", "serde_json")


def build_fixture(directory, build):
    command = ["cargo", "build", "--offline", "--locked", "--lib", "--message-format=json"]
    if build == "integrated":
        command += ["--package", "fl-wire"]
    else:
        command += ["--manifest-path", "components/FerroWire/Cargo.toml"]

    artifacts = {}
    with subprocess.Popen(command, cwd=ROOT, text=True, stdout=subprocess.PIPE) as cargo:
        for line in cargo.stdout:
            record = json.loads(line)
            if record.get("reason") == "compiler-message":
                diagnostic = record["message"].get("rendered")
                if diagnostic:
                    print(diagnostic, end="", flush=True)
            if record.get("reason") != "compiler-artifact":
                continue
            name = record["target"]["name"]
            if name in LIBRARIES:
                library = next((Path(p) for p in record["filenames"] if p.endswith(".rlib")), None)
                if library:
                    artifacts[name] = library
        if cargo.wait():
            raise subprocess.CalledProcessError(cargo.returncode, command)

    missing = set(LIBRARIES) - artifacts.keys()
    if missing:
        raise RuntimeError(f"{build} build did not report libraries {sorted(missing)}")

    executable = directory / build
    dependencies = artifacts["fl_core"].parent
    command = ["rustc", "--edition=2024", "-L", f"dependency={dependencies}", "-o", executable]
    if build == "integrated":
        command += ["--cfg", "integrated"]
    if linker := os.environ.get("CC"):
        command += ["-C", f"linker={linker}"]
    for name in LIBRARIES:
        command += ["--extern", f"{name}={artifacts[name]}"]
    subprocess.run([*command, FIXTURE], cwd=ROOT, check=True)
    return executable


@contextmanager
def child(command, environment):
    process = subprocess.Popen(command, env=environment)
    try:
        yield process
    finally:
        if process.poll() is None:
            process.kill()
        process.wait()


def await_listener(ready, process, timeout):
    deadline = time.monotonic() + timeout
    while not ready.is_file():
        if process.poll() is not None:
            raise RuntimeError(f"{ready.parent.name} exited with {process.returncode}")
        if time.monotonic() >= deadline:
            raise TimeoutError(f"waiting for listener in {ready.parent.name}")
        time.sleep(0.01)


def run_case(directory, name, origin, owners, expected, timeout, quiet_ms):
    shared = directory / name
    shared.mkdir()
    environment = {
        "PATH": os.environ["PATH"],
        "HOME": str(shared),
        "LANG": "C.UTF-8",
        "WIRE_FIXTURE_TIMEOUT_SECS": str(timeout),
        "WIRE_FIXTURE_QUIET_MS": str(quiet_ms),
    }
    if expected == "codex":
        queue = shared / "fake-codex"
        queue.write_text(
            '#!/bin/sh\n[ "$1 $2 $3 $4" = "queue --thread fixture-thread --message" ] || exit 1\n'
            'echo queued >> "$HOME/submissions"\n'
        )
        queue.chmod(0o700)
        environment["FL_WIRE_CODEX_BIN"] = str(queue)
    with ExitStack() as children:
        receivers = []
        for index, (binary, links) in enumerate(owners):
            node = f"owner{index}"
            process = children.enter_context(
                child([binary, "receive", shared, node, str(links), expected], environment)
            )
            receivers.append(process)
            await_listener(shared / node / "address", process, timeout)

        subprocess.run(
            [origin, "send", shared, expected, *(str(links) for _, links in owners)],
            env=environment,
            timeout=5 * timeout + quiet_ms / 1000,
            check=True,
        )
        for process in receivers:
            if process.wait(timeout=timeout):
                raise subprocess.CalledProcessError(process.returncode, process.args)
    print(f"PASS {name}", flush=True)


def positive_int(value):
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError("expected a positive integer")
    return number


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--timeout", type=positive_int, default=15, help="seconds per readiness wait")
    parser.add_argument("--quiet-ms", type=positive_int, default=750, help="observe webhooks and the legacy link")
    options = parser.parse_args()
    os.environ.setdefault("CARGO_BUILD_JOBS", "1")

    with TemporaryDirectory(prefix="fl-group-") as tmp:
        directory = Path(tmp)
        integrated = build_fixture(directory, "integrated")
        standalone = build_fixture(directory, "standalone")
        cases = [
            ("integrated-to-standalone", integrated, [(standalone, 1)], "handoff"),
            ("mixed-retry", integrated, [(standalone, 1)], "retry"),
            ("codex-unread", integrated, [(standalone, 1)], "codex"),
            ("standalone-to-integrated-parallel", standalone, [(integrated, 2)], "handoff"),
            ("missing-capability", standalone, [(integrated, 1)], "downgrade"),
            ("distinct-owners", standalone, [(integrated, 1), (standalone, 1)], "overlap"),
        ]
        for name, origin, owners, expected in cases:
            run_case(directory, name, origin, owners, expected, options.timeout, options.quiet_ms)


if __name__ == "__main__":
    main()
