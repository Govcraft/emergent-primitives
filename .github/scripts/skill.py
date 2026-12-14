"""Check the pinned Emergent skill against this checkout and build a portable ZIP."""

import argparse
import re
import tomllib
from hashlib import sha256
from pathlib import Path
from zipfile import ZIP_DEFLATED, ZipFile, ZipInfo

ROOT = Path(__file__).resolve().parents[2]
REFERENCE = "references/marketplace.md"


def render(root, guide):
    """Generate flags from the catalog. Require separate, authored usage guidance."""
    lines = [
        "# Marketplace flags",
        "",
        "Generated from the marketplace manifests. Follow a primitive's link for",
        "payloads and composition rules. Topic lists are example declarations.",
        "Check the installed binary for differences when targeting older releases.",
        "",
    ]
    manifests = sorted((root / "primitives").glob("*/manifest.toml"))
    if not manifests:
        raise ValueError("No marketplace manifests")
    sections = {}
    for section in re.split(r"(?m)^## ", guide)[1:]:
        title, _, body = section.partition("\n")
        sections[title] = body.strip()
    for path in manifests:
        doc = tomllib.loads(path.read_text())
        name = path.parent.name
        kind = doc["primitive"]["kind"]
        if name != doc["primitive"]["name"]:
            raise ValueError(f"Unexpected manifest name in {path}")
        heading = f"{name} ({kind.title()})"
        if not sections.get(heading):
            raise ValueError(f"Missing usage section in primitives.md for {name}")
        anchor = f"{name}-{kind}"
        lines += [
            f"## [{name}](primitives.md#{anchor})",
            "",
            doc["primitive"]["description"],
            "",
        ]
        for key in ("subscribes", "publishes"):
            topics = doc.get("messages", {}).get(key, [])
            if topics:
                lines += [f"**{key}** " + ", ".join(f"`{t}`" for t in topics), ""]
        for arg in doc.get("args", []):
            flags = [f"`--{arg['long']}`"]
            if "short" in arg:
                flags.append(f"`-{arg['short']}`")
            required = " (required)" if arg.get("required") else ""
            lines.append(f"- {', '.join(flags)}{required}  {arg['description']}")
        lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def check(root, skill, update=False):
    guide = (skill / "references/primitives.md").read_text()
    expected = render(root, guide)
    reference = skill / REFERENCE
    if update:
        reference.write_text(expected)
    if reference.read_text() != expected:
        raise ValueError("Stale marketplace reference. Run skill.py SKILL_DIR --update")
    entry = (skill / "SKILL.md").read_text()
    if "name: emergent\n" not in entry or REFERENCE not in entry:
        raise ValueError("Unexpected skill entry point or missing marketplace link")
    files = [skill / "SKILL.md", *sorted((skill / "references").glob("*.md"))]
    for path in files:
        if path.resolve() != path:
            raise ValueError(f"Unexpected symlink: {path}")
        for link in re.findall(r"\]\(([^) #]+)(?:#[^)]*)?\)", path.read_text()):
            if ":" not in link and (path.parent / link).resolve() not in files:
                raise ValueError(f"Unpackaged reference in {path.name}: {link}")
    return files


def package(skill, files, dest):
    dest.mkdir(parents=True, exist_ok=True)
    archive = dest / "emergent-skill.zip"
    with ZipFile(archive, "w") as bundle:
        for path in files:
            info = ZipInfo("emergent/" + path.relative_to(skill).as_posix())
            info.external_attr = 0o100644 << 16
            bundle.writestr(info, path.read_bytes(), compress_type=ZIP_DEFLATED)
    digest = sha256(archive.read_bytes()).hexdigest()
    (dest / "emergent-skill.zip.sha256").write_text(f"{digest}  {archive.name}\n")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("skill", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--update", action="store_true")
    mode.add_argument("--out", type=Path)
    args = parser.parse_args()
    source = args.skill.resolve()
    checked = check(ROOT, source, args.update)
    if args.out:
        package(source, checked, args.out)
    print(f"Verified {len(checked)} skill files against marketplace manifests")
