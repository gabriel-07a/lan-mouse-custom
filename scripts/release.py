#!/usr/bin/env python3
"""Plan a release: its version, tag and title, and its notes.

Versions follow SemVer with a beta channel:

    v0.3.0-beta.1 < v0.3.0-beta.2 < ... < v0.3.0

The version being worked on is the one in Cargo.toml. A beta publishes the
next `beta.N` of it; the stable release publishes it plain, and only from a
commit already published as a beta of that version (what was tested is what
ships). Once it is stable, Cargo.toml must move to the next version before
another beta.

The notes are the hand-written summary in docs/releases/<version>.md (Portuguese,
required) followed by the commits since the previous release, grouped by their
conventional-commit type. Everything after NOTES_MARKER is the generated list:
the app shows only the summary before it.

Usage:
    scripts/release.py plan --channel beta|stable --notes-out FILE [--github-output FILE]
    scripts/release.py --self-test
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NOTES_MARKER = "<!-- changes -->"

GROUPS = [
    ("feat", "Novidades"),
    ("fix", "Correções"),
    ("perf", "Desempenho"),
]
OTHER_GROUP = "Outras mudanças (testes, CI, documentação, refatoração)"

COMMIT = re.compile(r"^(?P<type>[a-z]+)(?:\((?P<scope>[^)]*)\))?(?P<bang>!)?:\s*(?P<subject>.+)$")
TAG = re.compile(r"^v(?P<major>\d+)\.(?P<minor>\d+)\.(?P<patch>\d+)(?:-beta\.(?P<beta>\d+))?$")


class ReleaseError(Exception):
    """A release that must not be published, with the reason."""


@dataclass(frozen=True, order=False)
class Version:
    major: int
    minor: int
    patch: int
    # None = stable; a beta comes before the stable release of its version
    beta: int | None = None

    @classmethod
    def parse(cls, text: str) -> "Version | None":
        match = TAG.match(text if text.startswith("v") else "v" + text)
        if not match:
            return None
        beta = match.group("beta")
        return cls(
            int(match.group("major")),
            int(match.group("minor")),
            int(match.group("patch")),
            int(beta) if beta is not None else None,
        )

    def key(self) -> tuple[int, int, int, int, int]:
        # stable sorts after every beta of the same version
        return (self.major, self.minor, self.patch, 1 if self.beta is None else 0, self.beta or 0)

    def __lt__(self, other: "Version") -> bool:
        return self.key() < other.key()

    @property
    def base(self) -> "Version":
        return Version(self.major, self.minor, self.patch)

    @property
    def semver(self) -> str:
        core = f"{self.major}.{self.minor}.{self.patch}"
        return core if self.beta is None else f"{core}-beta.{self.beta}"

    @property
    def tag(self) -> str:
        return "v" + self.semver

    @property
    def title(self) -> str:
        core = f"Lan Mouse {self.major}.{self.minor}.{self.patch}"
        return core if self.beta is None else f"{core} beta {self.beta}"

    @property
    def debian(self) -> str:
        # `~` sorts before the release in dpkg, as a beta must
        core = f"{self.major}.{self.minor}.{self.patch}"
        return core if self.beta is None else f"{core}~beta.{self.beta}"


def plan_version(channel: str, current: Version, tags: dict[str, str], head: str) -> Version:
    """The version to publish. `tags` maps release tags to their commits."""
    versions = {v: commit for tag, commit in tags.items() if (v := Version.parse(tag))}
    if current in versions:
        raise ReleaseError(
            f"{current.tag} is already released: move Cargo.toml to the next version first"
        )
    betas = sorted(v for v in versions if v.base == current and v.beta is not None)
    if channel == "beta":
        return Version(current.major, current.minor, current.patch, (betas[-1].beta + 1) if betas else 1)
    if channel == "stable":
        if not betas:
            raise ReleaseError(f"publish a beta of {current.semver} before the stable release")
        last = betas[-1]
        if versions[last] != head:
            raise ReleaseError(
                f"the stable release must be the commit already tested as {last.tag} "
                f"({versions[last][:7]}), not {head[:7]}: publish a new beta first"
            )
        return current
    raise ReleaseError(f"unknown channel {channel!r}")


def previous_release(new: Version, tags: dict[str, str], is_ancestor) -> str | None:
    """The release the notes start from: the newest earlier release in the
    history of this commit. A stable release counts from the previous stable
    one (its betas are part of the same story); a beta from any release."""
    candidates = []
    for tag in tags:
        version = Version.parse(tag)
        if version is None or not version < new:
            continue
        if new.beta is None and version.beta is not None:
            continue
        if is_ancestor(tag):
            candidates.append((version, tag))
    return max(candidates, key=lambda c: c[0].key())[1] if candidates else None


def render_changes(subjects: list[str]) -> str:
    grouped: dict[str, list[str]] = {title: [] for _, title in GROUPS}
    others: list[str] = []
    types = dict(GROUPS)
    for subject in subjects:
        match = COMMIT.match(subject.strip())
        if not match:
            others.append(subject.strip())
            continue
        line = match.group("subject").strip()
        if match.group("scope"):
            line = f"{line} ({match.group('scope')})"
        if match.group("bang"):
            line = f"**mudança incompatível:** {line}"
        title = types.get(match.group("type"))
        (grouped[title] if title else others).append(line)
    parts = []
    for _, title in GROUPS:
        if grouped[title]:
            parts.append(f"### {title}\n" + "\n".join(f"- {line}" for line in grouped[title]))
    if others:
        body = "\n".join(f"- {line}" for line in others)
        parts.append(
            f"<details><summary>{OTHER_GROUP}: {len(others)}</summary>\n\n{body}\n\n</details>"
        )
    return "\n\n".join(parts) if parts else "_Nenhum commit novo._"


def render_notes(summary: str, previous: str | None, subjects: list[str]) -> str:
    since = f"desde {previous}" if previous else "nesta versão"
    return (
        f"{summary.strip()}\n\n{NOTES_MARKER}\n\n## Mudanças {since}\n\n"
        f"{render_changes(subjects)}\n"
    )


# --------------------------------------------------------------- repository


def git(*args: str) -> str:
    return subprocess.run(
        ["git", *args], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.strip()


def cargo_version(path: Path) -> str:
    in_package = False
    for line in path.read_text().splitlines():
        stripped = line.strip()
        if stripped.startswith("["):
            in_package = stripped == "[package]"
        elif in_package and stripped.startswith("version"):
            return stripped.split("=", 1)[1].strip().strip('"')
    raise ReleaseError(f"no [package] version in {path}")


def check_versions_in_sync(version: str) -> None:
    gpui = cargo_version(ROOT / "lan-mouse-gpui" / "Cargo.toml")
    nsis = re.search(
        r'!define APPVERSION "([^"]+)"',
        (ROOT / "installer" / "windows" / "lan-mouse-custom.nsi").read_text(),
    )
    for name, other in [("lan-mouse-gpui/Cargo.toml", gpui), ("the NSIS fallback", nsis and nsis.group(1))]:
        if other != version:
            raise ReleaseError(f"Cargo.toml is {version} but {name} is {other}")


def plan(channel: str, notes_out: Path, github_output: Path | None) -> Version:
    current_text = cargo_version(ROOT / "Cargo.toml")
    current = Version.parse(current_text)
    if current is None or current.beta is not None:
        raise ReleaseError(f"Cargo.toml version {current_text!r} is not X.Y.Z")
    check_versions_in_sync(current_text)
    head = git("rev-parse", "HEAD")
    tags = {}
    for tag in git("tag", "--list", "v*").splitlines():
        if Version.parse(tag):
            tags[tag] = git("rev-list", "-n", "1", tag)
    version = plan_version(channel, current, tags, head)

    summary_file = ROOT / "docs" / "releases" / f"{current.semver}.md"
    if not summary_file.exists() or not summary_file.read_text().strip():
        raise ReleaseError(
            f"write the release summary in {summary_file.relative_to(ROOT)} first"
        )

    def is_ancestor(tag: str) -> bool:
        return (
            subprocess.run(
                ["git", "merge-base", "--is-ancestor", tag, "HEAD"], cwd=ROOT, capture_output=True
            ).returncode
            == 0
        )

    previous = previous_release(version, tags, is_ancestor)
    span = f"{previous}..HEAD" if previous else "HEAD"
    subjects = [s for s in git("log", "--no-merges", "--format=%s", span).splitlines() if s]
    notes_out.write_text(render_notes(summary_file.read_text(), previous, subjects))

    outputs = {
        "version": version.semver,
        "tag": version.tag,
        "title": version.title,
        "debian_version": version.debian,
        "prerelease": "true" if version.beta is not None else "false",
        "previous": previous or "",
    }
    if github_output:
        with github_output.open("a") as out:
            for key, value in outputs.items():
                out.write(f"{key}={value}\n")
    for key, value in outputs.items():
        print(f"{key}: {value}")
    return version


# -------------------------------------------------------------------- tests


def self_test() -> None:
    import unittest

    head = "c" * 40

    class Tests(unittest.TestCase):
        def test_versions_order_betas_before_the_release(self):
            order = ["v0.2.24", "v0.3.0-beta.1", "v0.3.0-beta.2", "v0.3.0-beta.10", "v0.3.0", "v0.3.1-beta.1"]
            parsed = [Version.parse(t) for t in order]
            self.assertEqual(sorted(parsed, key=Version.key), parsed)
            self.assertIsNone(Version.parse("main-55bea18"))
            self.assertIsNone(Version.parse("v0.3.0-rc.1"))
            beta = Version.parse("v0.3.0-beta.2")
            self.assertEqual((beta.title, beta.debian), ("Lan Mouse 0.3.0 beta 2", "0.3.0~beta.2"))

        def test_betas_count_up_from_one(self):
            current = Version(0, 3, 0)
            self.assertEqual(plan_version("beta", current, {"v0.2.24": "a"}, head).tag, "v0.3.0-beta.1")
            tags = {"v0.3.0-beta.1": "a", "v0.3.0-beta.2": "b", "main-55bea18": "x"}
            self.assertEqual(plan_version("beta", current, tags, head).tag, "v0.3.0-beta.3")

        def test_stable_ships_only_the_tested_beta(self):
            current = Version(0, 3, 0)
            with self.assertRaisesRegex(ReleaseError, "publish a beta"):
                plan_version("stable", current, {}, head)
            with self.assertRaisesRegex(ReleaseError, "already tested as v0.3.0-beta.2"):
                plan_version("stable", current, {"v0.3.0-beta.1": head, "v0.3.0-beta.2": "b" * 40}, head)
            tags = {"v0.3.0-beta.1": "a" * 40, "v0.3.0-beta.2": head}
            self.assertEqual(plan_version("stable", current, tags, head).tag, "v0.3.0")

        def test_a_released_version_must_be_bumped(self):
            with self.assertRaisesRegex(ReleaseError, "next version"):
                plan_version("beta", Version(0, 2, 24), {"v0.2.24": "a"}, head)

        def test_notes_start_at_the_previous_release_in_history(self):
            tags = {t: "x" for t in ["v0.2.24", "v0.3.0-beta.1", "v0.3.0-beta.2", "v0.9.1", "v0.1.0"]}
            everything = lambda tag: True
            self.assertEqual(previous_release(Version(0, 3, 0, 3), tags, everything), "v0.3.0-beta.2")
            # the stable release covers all of its betas
            self.assertEqual(previous_release(Version(0, 3, 0), tags, everything), "v0.2.24")
            # tags outside this history (an upstream v0.9.1) never count
            self.assertEqual(
                previous_release(Version(0, 3, 0, 1), tags, lambda tag: tag != "v0.2.24"), "v0.1.0"
            )
            self.assertIsNone(previous_release(Version(0, 0, 1, 1), tags, everything))

        def test_changes_are_grouped_by_type(self):
            notes = render_notes(
                "Resumo.\n",
                "v0.2.24",
                [
                    "feat(layout): literal edge mapping",
                    "fix: the cursor comes back",
                    "test: more cases",
                    "Merge something odd",
                    "feat!: new wire format",
                ],
            )
            summary, changes = notes.split(NOTES_MARKER)
            self.assertEqual(summary.strip(), "Resumo.")
            self.assertIn("## Mudanças desde v0.2.24", changes)
            self.assertIn("### Novidades\n- literal edge mapping (layout)\n- **mudança incompatível:** new wire format", changes)
            self.assertIn("### Correções\n- the cursor comes back", changes)
            self.assertIn(f"{OTHER_GROUP}: 2", changes)
            self.assertNotIn("### Desempenho", changes)
            self.assertIn("_Nenhum commit novo._", render_notes("x", None, []))

    result = unittest.TextTestRunner(verbosity=2).run(
        unittest.defaultTestLoader.loadTestsFromTestCase(Tests)
    )
    sys.exit(0 if result.wasSuccessful() else 1)


def main() -> None:
    if sys.argv[1:] == ["--self-test"]:
        self_test()
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    plan_cmd = sub.add_parser("plan")
    plan_cmd.add_argument("--channel", choices=["beta", "stable"], required=True)
    plan_cmd.add_argument("--notes-out", type=Path, required=True)
    plan_cmd.add_argument("--github-output", type=Path)
    args = parser.parse_args()
    try:
        plan(args.channel, args.notes_out, args.github_output)
    except ReleaseError as error:
        print(f"::error::{error}")
        sys.exit(1)


if __name__ == "__main__":
    main()
