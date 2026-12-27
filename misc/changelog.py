"""Validate, preview and collect CDK release notes from changelog.d."""

import argparse
import datetime
import re
from pathlib import Path

CHANGELOG = Path("CHANGELOG.md")
FRAGMENTS = Path("changelog.d")
CATEGORIES = ("Added", "Changed", "Deprecated", "Removed", "Fixed", "Security")


def read_fragments():
    if FRAGMENTS.is_symlink():
        raise ValueError("changelog.d must be a real directory")
    fragments = {}
    for path in sorted(FRAGMENTS.iterdir()):
        if path.name == "README.md":
            continue
        if (
            path.is_symlink()
            or not path.is_file()
            or not re.fullmatch(r"[a-z0-9]+(-[a-z0-9]+)*\.md", path.name)
        ):
            raise ValueError(f"{path}: expected a lowercase topic-name.md file")
        category, _, body = path.read_text(encoding="utf-8").strip().partition("\n")
        if category not in CATEGORIES:
            raise ValueError(f"{path}: expected one of {', '.join(CATEGORIES)}")
        if not body.startswith("\n"):
            raise ValueError(f"{path}: leave a blank line before the bullets")
        lines = body.strip("\n").splitlines()
        if not lines:
            raise ValueError(f"{path}: missing changelog bullet")
        for index, line in enumerate(lines):
            if index and (not line.strip() or line.startswith("  ")):
                continue
            if not re.fullmatch(r"- [^:\s]+: \S.*", line):
                raise ValueError(f"{path}: expected '- crate: Description', got {line!r}")
        fragments[path] = (category, "\n".join(lines))
    return fragments


def merge_notes(existing, fragments):
    # Preserve introductory prose and any hand-written sections such as Summary.
    parts = re.split(r"^### (.+)$", existing, flags=re.MULTILINE)
    sections = {}
    for heading, body in zip(parts[1::2], parts[2::2]):
        sections.setdefault(heading, []).append(body.strip())
    for category in CATEGORIES:
        for heading, body in fragments.values():
            if heading == category:
                sections.setdefault(category, []).append(body)
    blocks = [parts[0].strip()]
    for heading, entries in sections.items():
        blocks.extend([f"### {heading}", "\n".join(filter(None, entries))])
    return "\n\n".join(filter(None, blocks))


def run(command, version=None):
    fragments = read_fragments()
    content = CHANGELOG.read_text(encoding="utf-8")
    parts = re.split(r"^## \[Unreleased\]$", content, flags=re.MULTILINE)
    if len(parts) != 2:
        raise ValueError("expected exactly one ## [Unreleased] heading")
    prefix, remainder = parts
    pending, separator, released = remainder.partition("\n## ")
    history = (separator + released).lstrip("\n")
    notes = merge_notes(pending, fragments)
    unreleased = "## [Unreleased]\n\n"
    if command == "check":
        return
    if command == "preview":
        print(unreleased + notes)
        return

    if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
        raise ValueError("expected version X.Y.Z without a v prefix")
    if f"## [{version}]" in history:
        raise ValueError(f"{version} already exists in CHANGELOG.md")
    if not notes:
        raise ValueError("no pending release notes")
    today = datetime.datetime.now(datetime.timezone.utc).date()
    url = f"https://github.com/cashubtc/cdk/releases/tag/v{version}"
    heading = f"## [{version}]({url}) - {today}"
    updated = f"{prefix}{unreleased}{heading}\n\n{notes}\n\n{history}"
    # Finish writing the release before consuming any fragments.
    temporary = CHANGELOG.with_suffix(".md.tmp")
    with temporary.open("x", encoding="utf-8") as output:
        output.write(updated)
    temporary.replace(CHANGELOG)
    for path in fragments:
        path.unlink()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("check")
    commands.add_parser("preview")
    commands.add_parser("release").add_argument("version")
    try:
        run(**vars(parser.parse_args()))
    except (ValueError, OSError) as error:
        parser.error(str(error))
