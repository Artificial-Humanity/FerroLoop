#!/usr/bin/env python3
"""Check that vendor-literal allowances have not grown since a Git commit."""

import json
import re
import subprocess
import sys


def git(*args):
    return subprocess.check_output(["git", *args]).decode("utf-8")


def rust_rows(text):
    for line in text.split("\n"):
        line = line.removesuffix("\r")
        if line and not line.startswith("#"):
            path, family, count, value = line.split("\t", 3)
            if not re.fullmatch(r"[0-9]+", count):
                raise ValueError(f"invalid count in Rust baseline row: {line}")
            yield [path, family, json.loads(value), int(count)]


def ui_rows(text):
    rows = json.loads(text)
    if not isinstance(rows, list):
        raise ValueError("FerroDeck baseline must be a JSON array")
    yield from rows


BASELINES = {
    "crates/core/tests/vendor_literals.tsv": rust_rows,
    "ui/tests/vendorLiterals.baseline.json": ui_rows,
}


def read_baseline(revision, path, parse_rows):
    entry = git("ls-tree", "--full-tree", revision, "--", path)
    if not entry:
        return None
    mode, kind, object_id = entry.split("\t", 1)[0].split()
    if kind != "blob" or mode not in ("100644", "100755"):
        raise ValueError(f"{revision}:{path} must be a regular file")

    counts = {}
    try:
        for index, row in enumerate(parse_rows(git("cat-file", "blob", object_id)), 1):
            if not isinstance(row, list) or len(row) != 4:
                raise ValueError(f"invalid row {index}")
            file, family, value, count = row
            if (
                not isinstance(file, str)
                or not file
                or family not in ("vendor", "home", "env")
                or not isinstance(value, str)
                or type(count) is not int
                or count < 1
            ):
                raise ValueError(f"invalid row {index}: {row!r}")
            key = (file, family, value)
            if key in counts:
                raise ValueError(f"duplicate row {index}: {key!r}")
            counts[key] = count
    except ValueError as error:
        raise ValueError(f"{revision}:{path}: {error}") from error
    return counts


def check(base):
    if not re.fullmatch(r"[0-9a-f]{40}|[0-9a-f]{64}", base):
        raise ValueError("expected the full Git object ID of the base commit")
    if git("cat-file", "-t", base).strip() != "commit":
        raise ValueError(f"{base} is not a commit")

    problems = []
    for path, parse_rows in BASELINES.items():
        previous = read_baseline(base, path, parse_rows)
        current = read_baseline("HEAD", path, parse_rows)
        if current is None:
            problems.append(f"{path}: missing from HEAD")
        elif previous is None:
            print(f"{path}: first baseline, absent from {base}")
        else:
            for key, count in sorted(current.items()):
                prior = previous.get(key, 0)
                if count > prior:
                    file, family, value = key
                    problems.append(
                        f"{path}: {file}: {family} {json.dumps(value)} "
                        f"increased from {prior} to {count}"
                    )
    return problems


def main():
    if len(sys.argv) != 2:
        print(f"Usage: {sys.argv[0]} <base-commit>", file=sys.stderr)
        return 2
    try:
        problems = check(sys.argv[1])
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        problems = [str(error)]
    if problems:
        print("\n".join(problems), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
