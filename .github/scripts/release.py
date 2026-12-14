"""Plan incremental builds and assemble a complete, verified marketplace release."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import tempfile
import tomllib
from pathlib import Path

NAME = re.compile(r"[a-z][a-z0-9-]*")
VERSION = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+")
TARGETS = {
    f"{arch}-{platform}"
    for arch in ("aarch64", "x86_64")
    for platform in ("apple-darwin", "unknown-linux-gnu")
}


def require(ok, reason):
    if not ok:
        raise ValueError(reason)


def command(root, *args):
    return subprocess.check_output(args, cwd=root, text=True).strip()


def read(path):
    return tomllib.loads(path.read_text())


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def inventory(root):
    result = {}
    for path in sorted((root / "primitives").glob("*/manifest.toml")):
        name = path.parent.name
        require(NAME.fullmatch(name), f"Invalid primitive name {name}")
        data = read(path)
        targets = data["binaries"]["targets"]
        require(set(targets) <= TARGETS and targets, f"Unsupported targets for {name}")
        result[name] = ("rust" if (path.parent / "Cargo.toml").exists() else "deno", targets)
    require(result, "Empty marketplace")
    return result


def inputs(root):
    """Compare tracked runtime files and each binary's resolved production dependencies."""
    files = {}
    for path in command(root, "git", "ls-files", "-z").split("\0"):
        if not path:
            continue
        parts = Path(path).parts
        if parts[0] == "primitives" and len(parts) >= 3:
            if parts[2] in {"README.md", "tests", "examples", "Cargo.toml", "manifest.toml"}:
                continue
            if path.endswith("_test.ts"):
                continue
            files.setdefault(parts[1], {})[path] = digest(root / path)
        elif parts[0] in {".cargo", "rust-toolchain", "rust-toolchain.toml"}:
            files.setdefault("workspace", {})[path] = digest(root / path)

    workspace = read(root / "Cargo.toml")
    meta = workspace["workspace"]
    version = meta["package"]["version"]
    # A release number and a new workspace member alone change no implementation.
    global_settings = {k: v for k, v in workspace.items() if k != "workspace"}
    global_settings["resolver"] = meta["resolver"]
    global_settings["package"] = {k: v for k, v in meta["package"].items() if k != "version"}
    global_settings["files"] = files.get("workspace")
    locked = {
        (p["name"], p["version"]): (p["source"], p.get("checksum"))
        for p in read(root / "Cargo.lock")["package"]
        if "source" in p
    }

    def local(package):
        manifest = read(root / "primitives" / package / "Cargo.toml")
        manifest.pop("dev-dependencies", None)
        for dependency, spec in manifest.get("dependencies", {}).items():
            if isinstance(spec, dict) and spec.get("path") and spec.get("version") == version:
                spec.pop("version")
            if isinstance(spec, dict) and spec.get("workspace"):
                spec["inherited"] = meta["dependencies"][dependency]
        return manifest, files.get(package)

    result = {}
    for name, (language, _) in inventory(root).items():
        if language == "deno":
            result[name] = files.get(name)
            continue
        tree = command(
            root,
            "cargo",
            "tree",
            "--color",
            "never",
            "--locked",
            "--target",
            "all",
            "-p",
            name,
            "--prefix",
            "none",
            "--edges",
            "normal,build",
            "--format",
            "{p}|{f}",
        )
        graph = {}
        for row in tree.splitlines():
            package, ver, *_ = row.split("|", 1)[0].split()
            key = (package, ver.removeprefix("v"))
            features = row.split("|", 1)[1].removesuffix(" (*)")
            if key in locked:
                graph[package, ver, features] = locked[key]
            else:
                graph[package, features] = local(package)
        result[name] = global_settings, graph
    return result


def archive(name, version, target):
    require(
        NAME.fullmatch(name) and VERSION.fullmatch(version) and target in TARGETS,
        "Invalid archive coordinates",
    )
    return f"{name}-{version}-{target}.tar.gz"


def select(current, old, new, previous):
    reuse, builds = {}, {}
    for name, (language, targets) in current.items():
        source = previous.get(name)
        if source and old.get(name) is not None and old[name] == new[name]:
            version = source["primitive"]["version"]
            if source["binaries"]["targets"] == {t: archive(name, version, t) for t in targets}:
                reuse[name] = version
                continue
        for target in targets:
            job = builds.setdefault(
                target,
                {
                    "target": target,
                    "os": "macos-15-intel" if "apple" in target else "ubuntu-latest",
                    "rust": [],
                    "deno": [],
                },
            )
            job[language].append(name)
    return reuse, list(builds.values())


def plan(root, base, output):
    previous, old, new = {}, {}, {}
    if base:
        require(base.startswith("v") and VERSION.fullmatch(base[1:]), "Invalid previous tag")
        subprocess.run(["git", "merge-base", "--is-ancestor", base, "HEAD"], cwd=root, check=True)
        bundle = read(output / "previous.toml")
        require("v" + bundle["version"] == base, "Mismatched previous catalog")
        previous = bundle["manifests"]
        with tempfile.TemporaryDirectory() as tmp:
            prior = Path(tmp) / "previous"
            command(root, "git", "worktree", "add", "--detach", str(prior), base)
            try:
                old, new = inputs(prior), inputs(root)
                # Compiler flag and packaging changes require new binaries.
                recipe = Path(".github/scripts/package.sh")
                if (prior / recipe).is_file() and (prior / recipe).read_bytes() != (
                    root / recipe
                ).read_bytes():
                    old = {}
            finally:
                command(root, "git", "worktree", "remove", str(prior))
    reuse, jobs = select(inventory(root), old, new, previous)
    output.mkdir(exist_ok=True)
    (output / "reuse.toml").write_text("".join(f'{n} = "{v}"\n' for n, v in reuse.items()))
    matrix = json.dumps({"include": jobs}, separators=(",", ":"))
    print(f"Reusing {len(reuse)} primitives, {len(jobs)} build jobs\n{matrix}")
    if "GITHUB_OUTPUT" in os.environ:
        with open(os.environ["GITHUB_OUTPUT"], "a") as f:
            print(f"matrix={matrix}\nbuild={str(bool(jobs)).lower()}", file=f)


def reuse_files(bundle, reuse):
    return {file for name in reuse for file in bundle[name]["binaries"]["targets"].values()}


def verify(directory, reuse, prior_sums):
    """Reject partial, extra or modified archives. Generate sidecars only after verification."""
    catalog = read(directory / "manifests.toml")
    bundle = catalog["manifests"]
    expected = set()
    for name, entry in bundle.items():
        version = reuse.get(name, catalog["version"])
        require(entry["primitive"]["version"] == version, f"Unexpected version for {name}")
        for target, filename in entry["binaries"]["targets"].items():
            require(filename == archive(name, version, target), f"Unexpected filename {filename}")
            expected.add(filename)
    require(
        expected and expected == {p.name for p in directory.glob("*.tar.gz")},
        "Release archives do not match catalog",
    )
    reused = reuse_files(bundle, reuse)
    sums = []
    for filename in sorted(expected):
        sha = digest(directory / filename)
        if filename in reused:
            require(prior_sums.get(filename) == sha, f"Previous checksum mismatch for {filename}")
        line = f"{sha}  {filename}\n"
        (directory / (filename + ".sha256")).write_text(line)
        sums.append(line)
    (directory / "checksums.txt").write_text("".join(sums))


def assemble(directory, base, versions):
    reuse = read(versions)
    prior_sums = {}
    if reuse:
        require(base and VERSION.fullmatch(base.removeprefix("v")), "Missing previous tag")
        names = reuse_files(read(directory / "manifests.toml")["manifests"], reuse)
        with tempfile.TemporaryDirectory() as tmp:
            command(".", "gh", "release", "download", base, "-p", "checksums.txt", "-D", tmp)
            for line in (Path(tmp) / "checksums.txt").read_text().splitlines():
                sha, name = line.split()
                require(name not in prior_sums, f"Duplicate checksum {name}")
                prior_sums[name] = sha
        command(
            ".",
            "gh",
            "release",
            "download",
            base,
            "-D",
            str(directory),
            *(f"--pattern={name}" for name in sorted(names)),
        )
    verify(directory, reuse, prior_sums)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("task", choices=["plan", "assemble"])
    parser.add_argument("--base", default="")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--versions", type=Path)
    args = parser.parse_args()
    if args.task == "plan":
        plan(Path.cwd(), args.base, args.out)
    else:
        assemble(args.out, args.base, args.versions)
