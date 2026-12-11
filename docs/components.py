#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# SPDX-License-Identifier: Apache-2.0

"""Add workspace component READMEs and changelogs to mdBook."""

import json
import os
import re
import subprocess
import sys
from collections.abc import Iterable
from pathlib import Path
from typing import Any


def chapter(
    name: str,
    content: str,
    path: str,
    source_path: str,
    parent_names: list[str],
    number: list[int],
) -> dict[str, dict[str, Any]]:
    """Create an mdBook chapter with its output path and sidebar hierarchy."""
    return {
        "Chapter": {
            "name": name,
            "content": content,
            "number": number,
            "sub_items": [],
            "path": path,
            "source_path": source_path,
            "parent_names": parent_names,
        }
    }


def component_links(content: str, names: Iterable[str]) -> str:
    """Update changelog and known sibling-crate links without crawling files."""
    content = re.sub(r"(?<=\]\()(?:\./)?CHANGELOG\.md(?=[#)])", "changelog.md", content)
    for name in names:
        content = re.sub(
            rf"(?<=\]\()\.\./{re.escape(name)}(?:/(?:README\.md)?)?(?=[#)])",
            f"../{name}/index.md",
            content,
        )
    return content


def add_components(context: dict[str, Any], book: dict[str, Any]) -> dict[str, Any]:
    """Append workspace README pages and changelog children to the HTML book."""
    book_root = Path(context["root"])
    repository = book_root.parent
    source_root = book_root / context["config"]["book"].get("src", "src")
    result = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=repository,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
        encoding="utf-8",
    )
    metadata = json.loads(result.stdout)
    members = set(metadata["workspace_members"])
    packages = sorted(
        (package for package in metadata["packages"] if package["id"] in members),
        key=lambda package: package["name"],
    )
    if not packages:
        return book

    names = [package["name"] for package in packages]
    next_number = 1 + max(
        (item["Chapter"]["number"][0] for item in book["sections"] if item.get("Chapter", {}).get("number")),
        default=0,
    )
    book["sections"].append({"PartTitle": "Components"})
    for number, package in enumerate(packages, start=next_number):
        name = package["name"]
        package_root = Path(package["manifest_path"]).parent
        if not package.get("readme"):
            raise ValueError(f"{name}: a package README is required for component documentation")
        readme = package_root / package["readme"]
        changelog = package_root / "CHANGELOG.md"
        component = chapter(
            name,
            component_links(readme.read_text(encoding="utf-8"), names),
            f"components/{name}/index.md",
            Path(os.path.relpath(readme, source_root)).as_posix(),
            [],
            [number],
        )
        component["Chapter"]["sub_items"].append(
            chapter(
                "Changelog",
                component_links(changelog.read_text(encoding="utf-8"), names),
                f"components/{name}/changelog.md",
                Path(os.path.relpath(changelog, source_root)).as_posix(),
                [name],
                [number, 1],
            )
        )
        book["sections"].append(component)
    return book


def main() -> None:
    """Handle mdBook's renderer probe or transform its JSON input on stdin."""
    if len(sys.argv) > 1 and sys.argv[1] == "supports":
        sys.exit(0 if sys.argv[2:] == ["html"] else 1)
    context, book = json.load(sys.stdin)
    json.dump(add_components(context, book), sys.stdout)


if __name__ == "__main__":
    main()
