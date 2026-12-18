import json
import os
from pathlib import Path
import subprocess
import tempfile
import textwrap
import unittest


ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts/publish-crates.sh"
WORKFLOW = ROOT / ".github/workflows/CD.yaml"
TOOLS = {"mfn-test-affected", "miniflow-chat-ui"}

# The stub answers registry queries and records uploads, so ordering, idempotency and failure
# handling can be checked without touching crates.io.
STUB = """#!/usr/bin/env python3
import json
import os
from pathlib import Path
import sys

log = Path(os.environ["STUB_LOG"])
state = Path(os.environ["STUB_STATE"])
state.touch()
published = set(state.read_text().split())
args = sys.argv[1:]


def record(entry):
    with log.open("a") as handle:
        handle.write(json.dumps(entry) + "\\n")


def operands(args, valued=("--registry", "--index", "--package", "--config", "--manifest-path")):
    result = []
    index = 0
    while index < len(args):
        arg = args[index]
        if arg in valued:
            index += 2
            continue
        if not arg.startswith("-"):
            result.append(arg)
        index += 1
    return result


command = args[0]
if command == "metadata":
    sys.stdout.write(Path(os.environ["STUB_METADATA"]).read_text())
elif command == "info":
    name = operands(args[1:])[0].split("@")[0]
    record({"op": "info", "name": name, "cwd": os.getcwd()})
    sys.exit(0 if name in published else 101)
elif command == "publish":
    rest = args[1:]
    name = rest[rest.index("--package") + 1]
    dry = "--dry-run" in rest
    entry = {"op": "dry-run" if dry else "publish", "name": name}
    if "--config" in rest:
        entry["config"] = Path(rest[rest.index("--config") + 1]).read_text()
    record(entry)
    if dry:
        sys.exit(0)
    if name == os.environ.get("STUB_FAIL_ON"):
        print(f"stub: refusing to publish {name}", file=sys.stderr)
        sys.exit(1)
    # A rate limit rejects the upload, so the version stays unpublished.
    attempts = os.environ.get("STUB_RATE_LIMIT_FILE")
    seen = 0
    if attempts and Path(attempts).exists():
        seen = int(Path(attempts).read_text() or 0)
    if name == os.environ.get("STUB_RATE_LIMIT_ON") and seen < int(os.environ.get("STUB_RATE_LIMIT_TIMES", "1")):
        if attempts:
            Path(attempts).write_text(str(seen + 1))
        # The stub lives in a triple-quoted string, so build newlines explicitly.
        newline = chr(10)
        print(
            "error: failed to publish " + name + " v0.1.0 to registry at https://crates.io"
            + newline + "Caused by:"
            + newline + "  the remote server responded with an error (status 429 Too Many Requests): "
            "You have published too many new crates in a short period of time. "
            "Please try again after " + os.environ.get("STUB_RETRY_AFTER", "Sun, 06 Dec 2026 04:49:48 GMT")
            + " and see https://crates.io/docs/rate-limits for more details.",
            file=sys.stderr,
        )
        sys.exit(101)
    published.add(name)
    state.write_text("\\n".join(sorted(published)) + "\\n")
else:
    print(f"stub: unexpected {command}", file=sys.stderr)
    sys.exit(97)
"""


def package(name, dependencies=(), publish=None, version="0.1.0"):
    return {
        "name": name,
        "version": version,
        "publish": publish,
        "manifest_path": f"/workspace/crates/{name}/Cargo.toml",
        "dependencies": [
            {"name": dep, "path": f"/workspace/crates/{dep}", "kind": kind}
            for dep, kind in dependencies
        ],
    }


def fixture_metadata():
    return json.dumps({"packages": [
        package("mf-runtime-derive"),
        package("mf-telemetry"),
        package("mf-runtime", [("mf-runtime-derive", None), ("mf-telemetry", None)]),
        # A dev-dependency must also be published before the package that declares it.
        package("mfn-code", [("mf-runtime", None)]),
        package("mf-protocol"),
        package("mf-web", [("mf-runtime", None), ("mf-protocol", None)]),
        package("mf-cli", [
            ("mf-runtime", None),
            ("mf-web", None),
            ("mfn-code", "dev"),
        ]),
        package("mfn-test-affected", publish=[]),
        package("mf-legacy", version="0.2.0"),
    ]})


class PublishHarness(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="mf-publish-test.")
        self.addCleanup(self.temp.cleanup)
        base = Path(self.temp.name)
        self.log = base / "log.jsonl"
        self.state = base / "state.txt"
        metadata = base / "metadata.json"
        metadata.write_text(fixture_metadata())
        self.stub = base / "cargo"
        self.stub.write_text(STUB)
        self.stub.chmod(0o755)
        self.env = dict(os.environ, CARGO=str(self.stub))
        self.env.update(STUB_METADATA=str(metadata), STUB_LOG=str(self.log), STUB_STATE=str(self.state))
        self.log.touch()

    def entries(self, op=None):
        rows = [json.loads(line) for line in self.log.read_text().splitlines()]
        return [row for row in rows if op is None or row["op"] == op]

    def run_script(self, *args, fail_on=None, **extra):
        env = dict(self.env)
        if fail_on:
            env["STUB_FAIL_ON"] = fail_on
        env.update({key: str(value) for key, value in extra.items()})
        return subprocess.run(
            ["bash", str(SCRIPT), *args], cwd=ROOT, env=env,
            capture_output=True, text=True,
        )

    def published_order(self):
        return [row["name"] for row in self.entries("publish")]


class PublishOrdering(PublishHarness):
    def test_dependencies_are_published_before_their_dependents(self):
        result = self.run_script("--package", "mf-cli")
        self.assertEqual(result.returncode, 0, result.stderr)
        order = self.published_order()
        self.assertEqual(len(order), 7, order)
        self.assertEqual(len(set(order)), len(order), order)
        dependencies = {
            "mf-runtime": ["mf-runtime-derive", "mf-telemetry"],
            "mfn-code": ["mf-runtime"],
            "mf-web": ["mf-runtime", "mf-protocol"],
            # The dev-dependency must precede mf-cli as well.
            "mf-cli": ["mf-runtime", "mf-web", "mfn-code"],
        }
        for dependent, required in dependencies.items():
            for dependency in required:
                self.assertLess(order.index(dependency), order.index(dependent), order)

    def test_registry_probes_never_run_inside_the_workspace(self):
        result = self.run_script("--package", "mf-cli")
        self.assertEqual(result.returncode, 0, result.stderr)
        probes = self.entries("info")
        self.assertTrue(probes)
        for probe in probes:
            self.assertFalse(Path(probe["cwd"]).is_relative_to(ROOT), probe)

    def test_every_upload_is_verified_before_the_next_package(self):
        result = self.run_script("--package", "mf-cli")
        self.assertEqual(result.returncode, 0, result.stderr)
        events = [(row["op"], row["name"]) for row in self.entries()]
        for index, (op, name) in enumerate(events):
            if op == "publish":
                self.assertEqual(events[index + 1], ("info", name), events)

    def test_an_already_released_version_is_not_uploaded_again(self):
        first = self.run_script("--package", "mf-cli")
        self.assertEqual(first.returncode, 0, first.stderr)
        self.log.write_text("")
        second = self.run_script("--package", "mf-cli")
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(self.published_order(), [])
        self.assertIn("already published", second.stdout)

    def test_an_interrupted_release_resumes_with_the_remaining_packages(self):
        self.state.write_text("mf-runtime-derive\nmf-telemetry\nmf-runtime\n")
        result = self.run_script("--package", "mf-cli")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.published_order(),
            ["mf-protocol", "mf-web", "mfn-code", "mf-cli"],
        )

    def test_a_failed_upload_stops_before_its_dependents(self):
        result = self.run_script("--package", "mf-cli", fail_on="mf-runtime")
        self.assertNotEqual(result.returncode, 0)
        order = self.published_order()
        self.assertNotIn("mf-cli", order)
        self.assertNotIn("mf-web", order)
        self.assertNotIn("mfn-code", order)

    def test_a_subset_only_publishes_its_own_dependencies(self):
        result = self.run_script("--package", "mf-web")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            self.published_order(),
            ["mf-protocol", "mf-runtime-derive", "mf-telemetry", "mf-runtime", "mf-web"],
        )


class PublishRateLimit(PublishHarness):
    def test_a_rate_limited_upload_is_retried_until_it_succeeds(self):
        result = self.run_script(
            "--package", "mf-web",
            STUB_RATE_LIMIT_ON="mf-protocol",
            STUB_RATE_LIMIT_TIMES=2,
            STUB_RATE_LIMIT_FILE=Path(self.temp.name) / "rate-limit.txt",
            STUB_RETRY_AFTER="Thu, 01 Jan 1970 00:00:00 GMT",
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        # The rejected attempts must not mark the version as published.
        self.assertEqual(self.published_order().count("mf-protocol"), 3)
        self.assertIn("was rate limited; retrying", result.stderr)
        self.assertEqual(
            self.state.read_text().split(),
            ["mf-protocol", "mf-runtime", "mf-runtime-derive", "mf-telemetry", "mf-web"],
        )

    def test_a_rate_limit_that_never_clears_stops_without_uploading_twice(self):
        result = self.run_script(
            "--package", "mf-protocol",
            STUB_RATE_LIMIT_ON="mf-protocol",
            STUB_RATE_LIMIT_TIMES=99,
            STUB_RATE_LIMIT_FILE=Path(self.temp.name) / "rate-limit.txt",
            STUB_RETRY_AFTER="Thu, 01 Jan 1970 00:00:00 GMT",
            MF_PUBLISH_MAX_ATTEMPTS=3,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rate limit 3 times", result.stderr)
        # One initial attempt plus two retries, and nothing was recorded as published.
        self.assertEqual(len(self.entries("publish")), 3)
        self.assertEqual(self.state.read_text(), "")

    def test_an_advertised_window_beyond_the_cap_fails_instead_of_waiting(self):
        result = self.run_script(
            "--package", "mf-protocol",
            STUB_RATE_LIMIT_ON="mf-protocol",
            STUB_RATE_LIMIT_TIMES=1,
            STUB_RATE_LIMIT_FILE=Path(self.temp.name) / "rate-limit.txt",
            STUB_RETRY_AFTER="Fri, 01 Jan 2100 00:00:00 GMT",
            MF_PUBLISH_MAX_WAIT_SECONDS=60,
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("above the 60s cap", result.stderr)
        self.assertEqual(len(self.entries("publish")), 1)

    def test_a_non_rate_limit_failure_is_not_retried(self):
        result = self.run_script("--package", "mf-protocol", fail_on="mf-protocol")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(len(self.entries("publish")), 1)
        self.assertNotIn("rate limited", result.stderr)


class PublishValidation(PublishHarness):
    def test_unpublishable_unknown_and_mismatched_packages_are_rejected(self):
        for name, message in [
            ("mfn-test-affected", "not publishable"),
            ("mf-legacy", "differs from mf-cli"),
            ("no-such-package", "unknown package"),
        ]:
            with self.subTest(name=name):
                result = self.run_script("--package", name)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
        self.assertEqual(self.entries(), [])

    def test_dry_run_uploads_nothing_and_skips_registry_probes(self):
        result = self.run_script("--package", "mf-cli", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.entries("publish"), [])
        self.assertEqual(self.entries("info"), [])
        self.assertEqual(len(self.entries("dry-run")), 7)

    def test_dry_run_patches_only_the_dependencies_of_each_package(self):
        result = self.run_script("--package", "mf-cli", "--dry-run")
        self.assertEqual(result.returncode, 0, result.stderr)
        patches = {row["name"]: row["config"] for row in self.entries("dry-run")}
        self.assertTrue(patches["mf-cli"].startswith("[patch.crates-io]\n"))
        # Dev-dependencies of transitive dependencies are not resolved during packaging.
        self.assertNotIn("mfn-code", patches["mf-web"])
        self.assertIn("mf-runtime", patches["mf-web"])
        self.assertIn("mfn-code", patches["mf-cli"])
        self.assertEqual(patches["mf-runtime-derive"], "[patch.crates-io]\n")

    def test_help_and_invalid_arguments(self):
        self.assertEqual(self.run_script("--help").returncode, 0)
        for args in [("--registry",), ("--package",), ("--unknown",)]:
            with self.subTest(args=args):
                self.assertEqual(self.run_script(*args).returncode, 2)


class ReleasePackageCoverage(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.metadata = json.loads(subprocess.check_output(
            ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"], cwd=ROOT,
        ))
        cls.packages = {p["name"]: p for p in cls.metadata["packages"]}

    def default_packages(self):
        text = SCRIPT.read_text()
        block = text.split("release_packages=(\n", 1)[1].split("\n)", 1)[0]
        return {line.strip() for line in block.splitlines() if line.strip()}

    def test_the_release_set_covers_every_publishable_cli_dependency(self):
        cli = self.packages["mf-cli"]
        reachable = set()
        pending = ["mf-cli"]
        while pending:
            name = pending.pop()
            if name in reachable:
                continue
            reachable.add(name)
            pending.extend(
                dep["name"] for dep in self.packages[name]["dependencies"] if dep.get("path")
            )
        def is_publishable(pkg):
            return pkg["publish"] is None or "crates-io" in pkg["publish"]

        publishable = {
            name for name in reachable if is_publishable(self.packages[name])
        }
        workspace_publishable = {
            name for name, pkg in self.packages.items() if is_publishable(pkg)
        }
        self.assertTrue(publishable.issubset(self.default_packages()), publishable - self.default_packages())
        self.assertEqual(self.default_packages(), workspace_publishable)
        self.assertFalse(TOOLS & self.default_packages())
        self.assertFalse(TOOLS & reachable)

    def test_every_released_package_has_registry_metadata(self):
        for name in self.default_packages():
            with self.subTest(name=name):
                package = self.packages[name]
                self.assertTrue(package["description"], name)
                self.assertTrue(package["license"], name)
                self.assertEqual(package["version"], self.packages["mf-cli"]["version"])

    def test_cd_builds_and_lints_only_and_publishes_before_the_release(self):
        workflow = WORKFLOW.read_text()
        self.assertIn("bash scripts/publish-crates.sh", workflow)
        self.assertIn("CARGO_REGISTRY_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}", workflow)
        package = workflow.split("  package:\n", 1)[1].split("\n  publish:", 1)[0]
        publish = workflow.split("  publish:\n", 1)[1].split("\n  release:", 1)[0]
        release = workflow.split("  release:\n", 1)[1]
        # Tests and Clippy belong to the pull request suite, so the release only builds.
        self.assertNotIn("cargo test", package)
        self.assertNotIn("cargo clippy", package)
        self.assertIn("cargo build --locked --release", package)
        self.assertIn("actionlint", package)
        # Publishing is irreversible, so it runs after the archives are built.
        self.assertIn("needs: package", publish)
        self.assertLess(publish.index("publish-crates.sh"), publish.index("check-release-support.sh"))
        # The ownership probe runs `cargo owner --list`, which needs registry credentials too.
        self.assertEqual(publish.count("CARGO_REGISTRY_TOKEN: ${{ secrets.CRATES_IO_TOKEN }}"), 2)
        self.assertIn("needs: publish", release)
        for name in TOOLS:
            self.assertNotIn(name, publish)


if __name__ == "__main__":
    unittest.main()
