# Copyright 2026 The Servo Project Developers. See the COPYRIGHT
# file at the top-level directory of this distribution.
#
# Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
# http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
# <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
# option. This file may not be copied, modified, or distributed
# except according to those terms.

"""Chooses the CI jobs of an `ohos-main` pull request from the files it changes.

Every pull request runs the Linux unit tests and lint. On top of that:

- OHOS code: the OHOS build. The Linux WPT run never executes that code.
- The QuickJS workflow or the servo-quickjs pin: the QuickJS build, its devtools and unit tests and the
  whole QuickJS WPT suite.
- WPT tests or expectations: a Linux WPT run of the directories of those tests, with SpiderMonkey
  and QuickJS, or of the whole suites for more than `MAX_DIRECTORIES` directories. `./mach test-wpt`
  ignores `tests/wpt/include.ini` when it is given paths, so the run is told which directories
  that file skips.
- Files that no build or test reads, such as documentation: nothing.
- Anything else: the OHOS and QuickJS builds and the whole Linux WPT suite. The whole QuickJS WPT
  suite runs on every ohos-main push (ohos-main-wpt.yml).

The selections of the changed files add up, so other files that need a full run keep the QuickJS
WPT run of changed tests or of a changed QuickJS build.

The path lists are explicit on purpose: a path missing from them only costs a full run.
"""

from __future__ import annotations

import json
import logging
import math
import subprocess
import sys
import unittest
from collections.abc import Callable, Iterable

from .try_parser import Config, Workflow

# The jobs that every pull request runs.
ALWAYS = "linux-unit-tests lint"

# The jobs of a change to code that every platform builds.
FULL = f"{ALWAYS} linux-wpt ohos quickjs"

# Files that no build or test reads, besides Markdown files.
NOT_BUILT = (
    ".github/workflows/integrity.yml",
    "docs/",
)

# Code that is only built for OpenHarmony.
OHOS_ONLY = (
    ".github/workflows/ohos-emulator.yml",
    ".github/workflows/ohos-genui-min.yml",
    ".github/workflows/ohos.yml",
    "components/fonts/platform/freetype/ohos/",
    "components/media/backends/ohos/",
    "components/storage/client_storage_ohos_rdb.rs",
    "components/storage/indexeddb/engines/ohos_rdb.rs",
    "components/storage/ohos_rdb/",
    "components/storage/webstorage/engines/ohos_rdb.rs",
    "etc/ci/ohos_emulator_smoke_test.py",
    "justfile",
    "ports/arkweb/",
    "ports/servoshell/egl/ohos/",
    "ports/servoshell/platform/openharmony/",
    "support/openharmony/",
    "tests/wpt/tests/tools/wptrunner/wptrunner/browsers/servo_ohos.py",
)

# Files that only the QuickJS build reads.
QUICKJS_ONLY = (".github/workflows/quickjs.yml", "support/quickjs/")

# Test and expectation roots, mapped to the directory that holds their tests.
WPT_ROOTS = {
    "tests/wpt/tests/": "tests/wpt/tests/",
    "tests/wpt/meta/": "tests/wpt/tests/",
    "tests/wpt/mozilla/tests/": "tests/wpt/mozilla/tests/",
    "tests/wpt/mozilla/meta/": "tests/wpt/mozilla/tests/",
}

# The URL prefixes of the test roots, which the sections of the include manifest start with.
WPT_URL_PREFIXES = {"tests/wpt/tests/": "", "tests/wpt/mozilla/tests/": "_mozilla/"}

# Says which tests run. `./mach test-wpt` only reads it when it is given no paths.
INCLUDE_MANIFEST = "tests/wpt/include.ini"

# Generated from the tests that change with them.
WPT_MANIFESTS = ("tests/wpt/meta/MANIFEST.json", "tests/wpt/mozilla/meta/MANIFEST.json")

# Top-level WPT directories whose files are used by tests all over the suite.
WPT_SHARED = {"common", "fonts", "images", "interfaces", "media", "resources", "tools"}

# Directories of files that tests next to them use; a change there runs the parent directory.
WPT_SUPPORT = {"reference", "references", "resources", "support"}

# More directories than this run the whole suite.
MAX_DIRECTORIES = 30

# Files per WPT chunk.
FILES_PER_CHUNK = 1000


def is_not_built(path: str) -> bool:
    return path.startswith(NOT_BUILT) or path.endswith(".md")


def wpt_directory(path: str) -> str | None:
    """The test directory to run for a changed WPT file: "" for a manifest, None for a file that is
    not a test or expectation, or that is used by tests all over the suite."""
    if path in WPT_MANIFESTS:
        return ""
    for root, tests in WPT_ROOTS.items():
        if path.startswith(root):
            parts = path.removeprefix(root).split("/")[:-1]
            for i, part in enumerate(parts):
                if part in WPT_SUPPORT:
                    parts = parts[:i]
                    break
            if not parts or (tests == "tests/wpt/tests/" and parts[0] in WPT_SHARED):
                return None
            return tests + "/".join(parts)
    return None


def outermost(directories: Iterable[str]) -> list[str]:
    result: list[str] = []
    for directory in sorted(directories):
        if not any(directory == other or directory.startswith(other + "/") for other in result):
            result.append(directory)
    return result


def parse_include_manifest(text: str) -> dict[str, bool]:
    """The `skip` value of every section of an include manifest, by the URL path of the section
    ("" for the top level). Sections nest by two spaces of indentation."""
    skips: dict[str, bool] = {}
    path: list[str] = []
    for line in text.splitlines():
        entry = line.strip()
        depth = (len(line) - len(line.lstrip())) // 2
        if entry.startswith("[") and entry.endswith("]"):
            path = [*path[:depth], entry[1:-1]]
        elif entry.startswith("skip:"):
            skips["/".join(path[:depth])] = entry.removeprefix("skip:").strip() == "true"
    return skips


def is_skipped(skips: dict[str, bool], url_path: str) -> bool:
    parts = url_path.split("/") if url_path else []
    for length in range(len(parts), -1, -1):
        if (skip := skips.get("/".join(parts[:length]))) is not None:
            return skip
    return False


def manifest_paths(skips: dict[str, bool], directory: str) -> tuple[list[str], list[str]]:
    """The paths to run and the paths to exclude for a run of `directory` that follows the include
    manifest: the directory unless the manifest skips it, and below it every directory where the
    manifest changes between skipping and running."""
    root, prefix = next(item for item in WPT_URL_PREFIXES.items() if directory.startswith(item[0]))
    url_path = prefix + directory.removeprefix(root)
    include = [] if is_skipped(skips, url_path) else [directory]
    exclude = []
    for section in sorted(skips):
        if section.startswith(url_path + "/") and skips[section] != is_skipped(skips, section.rpartition("/")[0]):
            (exclude if skips[section] else include).append(root + section.removeprefix(prefix))
    return include, exclude


def select(changed: Iterable[str], count_files: Callable[[str], int], include_manifest: str = "") -> Config:
    """Chooses the jobs for the changed paths. `count_files` returns the number of files in a
    directory of the merged tree, 0 if it does not exist. `include_manifest` is the text of
    `INCLUDE_MANIFEST` in the merged tree."""
    ohos = quickjs = full = False
    directories = set()
    for path in changed:
        if is_not_built(path):
            continue
        if path.startswith(OHOS_ONLY):
            ohos = True
        elif path.startswith(QUICKJS_ONLY):
            quickjs = True
        elif (directory := wpt_directory(path)) is None:
            full = True
        elif directory:
            directories.add(directory)

    counts = {directory: count_files(directory) for directory in outermost(directories)}
    skips = parse_include_manifest(include_manifest)
    paths = {directory: manifest_paths(skips, directory) for directory, count in counts.items() if count}
    counts = {directory: counts[directory] for directory, (include, _) in paths.items() if include}
    too_many = len(counts) > MAX_DIRECTORIES

    if full or too_many:
        config = Config(FULL)
    else:
        # The WPT run is added after the unit tests, so that both share one Linux job.
        jobs = [
            ALWAYS,
            *(["ohos"] if ohos else []),
            *(["quickjs"] if quickjs or counts else []),
            *(["linux-wpt"] if counts else []),
        ]
        config = Config(" ".join(jobs))
    # The paths to run come first: the options of `./mach test-wpt` cannot stand between them.
    wpt_args = " ".join(
        [f"./{path}" for directory in counts for path in paths[directory][0]]
        + [f"--exclude ./{path}" for directory in counts for path in paths[directory][1]]
    )
    number_of_wpt_chunks = min(20, math.ceil(sum(counts.values()) / FILES_PER_CHUNK))
    for job in config.matrix:
        if job.workflow is Workflow.QUICKJS and (quickjs or counts):
            job.wpt = True
            # A change to the QuickJS build runs the whole suite.
            if not quickjs and not too_many:
                job.wpt_args, job.number_of_wpt_chunks = wpt_args, number_of_wpt_chunks
            job.update_name()
        elif job.workflow is Workflow.LINUX and counts and not full and not too_many:
            job.wpt_args, job.number_of_wpt_chunks = wpt_args, number_of_wpt_chunks
    return config


def git(*args: str) -> str:
    return subprocess.run(["git", *args], stdout=subprocess.PIPE, text=True, check=True).stdout


def main() -> None:
    base = sys.argv[1]
    changed = git("diff", "--name-only", "--no-renames", base, "HEAD").splitlines()

    def count_files(directory: str) -> int:
        return len(git("ls-tree", "-r", "--name-only", "HEAD", "--", directory).splitlines())

    with open(INCLUDE_MANIFEST) as include_manifest:
        print(select(changed, count_files, include_manifest.read()).to_json())


if __name__ == "__main__":
    main()


class TestSelect(unittest.TestCase):
    FILES = {
        "tests/wpt/tests/css/css-flexbox": 2500,
        "tests/wpt/tests/dom/nodes": 400,
        "tests/wpt/mozilla/tests/mozilla/svg": 30,
    }

    INCLUDE_MANIFEST = """skip: true
[_mozilla]
  skip: false
  [mozilla]
    [webgl]
      [slow]
        skip: true
[css]
  skip: false
  [css-sizing]
    [contain-intrinsic-size]
      skip: true
      [parsing]
        skip: false
  [css-speech]
    skip: true
[dom]
  skip: false
"""

    def select(self, *changed: str) -> dict:
        def count_files(directory: str) -> int:
            return self.FILES.get(directory, 0)

        return json.loads(select(changed, count_files, self.INCLUDE_MANIFEST).to_json())

    def jobs(self, *changed: str) -> list[tuple[str, bool, bool, str, int]]:
        return [
            (job["workflow"], job["unit_tests"], job["wpt"], job["wpt_args"], job["number_of_wpt_chunks"])
            for job in self.select(*changed)["matrix"]
        ]

    LINUX = ("linux", True, False, "", 20)
    LINT = ("lint", False, False, "", 20)
    OHOS = ("ohos", False, False, "", 20)
    QUICKJS = ("quickjs", False, False, "", 20)
    QUICKJS_WPT = ("quickjs", False, True, "", 20)

    def test_shared_code_runs_everything(self) -> None:
        full = json.loads(Config(FULL).to_json())
        self.assertEqual(
            self.jobs("components/layout/flow.rs"),
            [("linux", True, True, "", 20), self.LINT, self.OHOS, self.QUICKJS],
        )
        self.assertEqual(self.select("components/layout/flow.rs"), full)
        self.assertEqual(self.select("ports/arkweb/src/lib.rs", "Cargo.lock"), full)
        self.assertEqual(self.select("components/storage/webstorage/mod.rs"), full)

    def test_ohos_only(self) -> None:
        self.assertEqual(
            self.jobs(
                "ports/arkweb/src/lib.rs",
                "components/fonts/platform/freetype/ohos/font_list.rs",
                "etc/ci/ohos_emulator_smoke_test.py",
            ),
            [self.LINUX, self.LINT, self.OHOS],
        )

    def test_quickjs_workflow(self) -> None:
        self.assertEqual(
            self.jobs(".github/workflows/quickjs.yml", "support/quickjs/cargo-config.toml", "ports/arkweb/src/lib.rs"),
            [self.LINUX, self.LINT, self.OHOS, self.QUICKJS_WPT],
        )

    def test_quickjs_pin_and_tests(self) -> None:
        self.assertEqual(
            self.jobs("support/quickjs/cargo-config.toml", "tests/wpt/meta/dom/nodes/Node-cloneNode.html.ini"),
            [("linux", True, True, "./tests/wpt/tests/dom/nodes", 1), self.LINT, self.QUICKJS_WPT],
        )

    def test_not_built_only(self) -> None:
        self.assertEqual(
            self.jobs("docs/ohos-sync/STACK.md", "README.md", ".github/workflows/integrity.yml"),
            [self.LINUX, self.LINT],
        )

    def test_tests_run_their_directories(self) -> None:
        self.assertEqual(
            self.jobs(
                "tests/wpt/tests/css/css-flexbox/align-items-001.html",
                "tests/wpt/tests/css/css-flexbox/support/test.css",
                "tests/wpt/meta/dom/nodes/Node-cloneNode.html.ini",
                "tests/wpt/meta/MANIFEST.json",
            ),
            [
                ("linux", True, True, "./tests/wpt/tests/css/css-flexbox ./tests/wpt/tests/dom/nodes", 3),
                self.LINT,
                ("quickjs", False, True, "./tests/wpt/tests/css/css-flexbox ./tests/wpt/tests/dom/nodes", 3),
            ],
        )

    def test_tests_follow_the_include_manifest(self) -> None:
        self.FILES = {"tests/wpt/tests/css/css-sizing": 1300, "tests/wpt/mozilla/tests/mozilla/webgl": 30}
        sizing = "./tests/wpt/tests/css/css-sizing"
        webgl = "./tests/wpt/mozilla/tests/mozilla/webgl"
        wpt_args = (
            f"{webgl} {sizing} {sizing}/contain-intrinsic-size/parsing"
            f" --exclude {webgl}/slow --exclude {sizing}/contain-intrinsic-size"
        )
        self.assertEqual(
            self.jobs(
                "tests/wpt/meta/css/css-sizing/abspos-auto-sizing-fit-content-percentage-001.html.ini",
                "tests/wpt/mozilla/meta/mozilla/webgl/clearcolor.html.ini",
            ),
            [("linux", True, True, wpt_args, 2), self.LINT, ("quickjs", False, True, wpt_args, 2)],
        )

    def test_skipped_directories_run_nothing(self) -> None:
        self.FILES = {
            "tests/wpt/tests/css/css-sizing/contain-intrinsic-size": 60,
            "tests/wpt/tests/css/css-speech": 20,
        }
        parsing = "./tests/wpt/tests/css/css-sizing/contain-intrinsic-size/parsing"
        self.assertEqual(
            self.jobs("tests/wpt/tests/css/css-sizing/contain-intrinsic-size/auto-001.html"),
            [("linux", True, True, parsing, 1), self.LINT, ("quickjs", False, True, parsing, 1)],
        )
        self.assertEqual(self.jobs("tests/wpt/tests/css/css-speech/test.html"), [self.LINUX, self.LINT])

    def test_mozilla_tests_and_ohos_code(self) -> None:
        self.assertEqual(
            self.jobs("tests/wpt/mozilla/meta/mozilla/svg/svg-text-web-font.html.ini", "ports/arkweb/src/lib.rs"),
            [
                ("linux", True, True, "./tests/wpt/mozilla/tests/mozilla/svg", 1),
                self.LINT,
                self.OHOS,
                ("quickjs", False, True, "./tests/wpt/mozilla/tests/mozilla/svg", 1),
            ],
        )

    def test_shared_test_files_run_everything(self) -> None:
        full = json.loads(Config(FULL).to_json())
        self.assertEqual(self.select("tests/wpt/tests/resources/testharness.js"), full)
        self.assertEqual(self.select("tests/wpt/meta/__dir__.ini"), full)
        self.assertEqual(self.select("tests/wpt/include.ini"), full)

    def test_removed_tests_run_nothing(self) -> None:
        self.assertEqual(self.jobs("tests/wpt/tests/css/css-gone/test.html"), [self.LINUX, self.LINT])

    def test_too_many_directories_run_everything(self) -> None:
        changed = [f"tests/wpt/tests/css/dir{i}/test.html" for i in range(MAX_DIRECTORIES + 1)]
        self.FILES = {f"tests/wpt/tests/css/dir{i}": 1 for i in range(MAX_DIRECTORIES + 1)}
        self.assertEqual(self.jobs(*changed), [("linux", True, True, "", 20), self.LINT, self.OHOS, self.QUICKJS_WPT])

    def test_quickjs_pin_and_shared_code(self) -> None:
        self.assertEqual(
            self.jobs(
                "python/servo/platform/linux_packages/apt/apt_common.txt",
                "support/quickjs/cargo-config.toml",
                "tests/wpt/mozilla/meta/mozilla/svg/svg-text-web-font.html.ini",
            ),
            [("linux", True, True, "", 20), self.LINT, self.OHOS, self.QUICKJS_WPT],
        )

    def test_tests_and_shared_code(self) -> None:
        self.assertEqual(
            self.jobs("components/layout/flow.rs", "tests/wpt/meta/dom/nodes/Node-cloneNode.html.ini"),
            [
                ("linux", True, True, "", 20),
                self.LINT,
                self.OHOS,
                ("quickjs", False, True, "./tests/wpt/tests/dom/nodes", 1),
            ],
        )


def run_tests() -> bool:
    verbosity = 1 if logging.getLogger().level >= logging.WARN else 2
    suite = unittest.TestLoader().loadTestsFromTestCase(TestSelect)
    return unittest.TextTestRunner(verbosity=verbosity).run(suite).wasSuccessful()
