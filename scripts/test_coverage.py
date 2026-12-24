import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import pr_validation


class CoverageTests(unittest.TestCase):
    def test_default_branch_validation_stays_independent_of_macos_availability(self):
        root = Path(__file__).resolve().parent.parent
        ci = (root / ".github/workflows/CI.yaml").read_text()
        # An unavailable macOS runner must not block main success records or graphs.
        self.assertNotIn("macos", ci.lower())
        # The main-branch ruleset requires this exact status context.
        self.assertIn("name: check (ubuntu-latest)", ci)
        self.assertIn("needs: [lint, check, coverage]", ci)
        nightly = (root / ".github/workflows/Nightly.yaml").read_text()
        # macOS runners are unavailable; the nightly suite is Linux-only while they stay down.
        # Assert on the matrix and step conditions, not on raw text, so comments stay allowed.
        self.assertIn("runner: [ubuntu-latest]", nightly)
        self.assertNotIn("runs-on: macos", nightly)
        self.assertNotIn("if: matrix.runner == 'macos-14'", nightly)
        self.assertIn("nix build --no-link -L", nightly)
        # Pin Crane dependency artifacts with a GC root so cache-nix-action GC
        # reclaims source-specific outputs instead of mf-cli-deps.
        for workflow in (ci, nightly):
            self.assertIn("cache-source: \"deps\"", workflow)
            self.assertIn("--out-link \"$RUNNER_TEMP/nix-gc-roots/check-deps\"", workflow)
            self.assertIn(".#legacyPackages.x86_64-linux.check-deps", workflow)

    def test_codecov_reporting_cannot_block_validation(self):
        root = Path(__file__).resolve().parent.parent
        for filename in ["CI.yaml", "Nightly.yaml"]:
            with self.subTest(workflow=filename):
                workflow = (root / ".github/workflows" / filename).read_text()
                # External reporting must not gate the local coverage decision.
                self.assertNotIn("fail_ci_if_error: true", workflow)
                self.assertIn("fail_ci_if_error: false", workflow)

    def test_workflows_run_selected_packages_together_before_reporting(self):
        root = Path(__file__).resolve().parent.parent
        for filename in ["CI.yaml", "Nightly.yaml"]:
            with self.subTest(workflow=filename):
                workflow = (root / ".github/workflows" / filename).read_text()
                steps = re.findall(
                    r"      - name: Coverage tests\n(.*?)(?=      - name:)",
                    workflow, re.DOTALL,
                )
                self.assertEqual(len(steps), 1)
                self.assertIn("scripts/run-cov.sh --test-selected\n", steps[0])
                self.assertLess(workflow.index("name: Generate coverage reports"),
                                workflow.index("name: Prune coverage build cache"))
                self.assertLess(workflow.index("name: Prune coverage build cache"),
                                workflow.index("name: Upload coverage artifact"))
                if filename == "CI.yaml":
                    self.assertIn(
                        "if: steps.selection.outputs.scoped != 'true' || "
                        "steps.selection.outputs.run == 'true'",
                        steps[0],
                    )

    def test_full_selected_empty_and_failed_test_reports(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            env = dict(os.environ)
            for name in [
                "CARGO", "CARGO_TARGET_DIR", "CARGO_ENCODED_RUSTFLAGS", "CARGO_BUILD_TARGET",
                "MF_TEST_SOURCE_CONFIG", "MF_TEST_TARGET_DIR", "RUSTFLAGS", "LLVM_PROFILE_FILE",
                "NEXTEST_PROFILE", "MF_TEST_BUILD_CACHE_SESSION",
                "MF_COVERAGE_REPORT_FORMAT",
                "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_DEBUG",
            ]:
                env.pop(name, None)
            env["MF_TEST_BUILD_CACHE_DIR"] = str(root / "target/fixture-cache")
            env["MF_TEST_BUILD_CACHE_SESSION"] = "inherited-session"

            def execute(*args):
                return subprocess.run(args, cwd=root, env=env, capture_output=True, text=True)

            (root / "src").mkdir()
            (root / "scripts").mkdir()
            (root / ".config").mkdir()
            (root / ".config/nextest.toml").write_text('''experimental = ["setup-scripts"]
[scripts.setup.check-session]
command = ["python3", "scripts/check-session.py"]
[[profile.default.scripts]]
filter = "all()"
setup = "check-session"
''')
            (root / "scripts/check-session.py").write_text('''import os
from pathlib import Path
import subprocess
import json
import shutil
import tempfile
session = os.environ["MF_TEST_BUILD_CACHE_SESSION"]
assert session != "inherited-session"
assert session == Path("target/coverage/build-cache-session").read_text().strip()
assert os.environ["CARGO_PROFILE_DEV_DEBUG"] == os.environ.get("MF_EXPECTED_DEBUG", "0")
assert os.environ["CARGO_PROFILE_TEST_DEBUG"] == os.environ.get("MF_EXPECTED_DEBUG", "0")
binary = Path(os.environ["MF_COVERAGE_BINARIES_DIR"]) / "standalone-fixture"
with tempfile.TemporaryDirectory() as directory:
    source = Path(directory).resolve() / "fixture.rs"
    shutil.copyfile("fixture.rs", source)
    subprocess.run(["rustc", "--edition=2024", "-Cinstrument-coverage", str(source), "-o", str(binary)], check=True)
    subprocess.run([str(binary)], check=True)
    binary.with_suffix(".paths.json").write_text(json.dumps({str(source): "fixture.rs"}))
''')
            for script in ["run-cov.sh", "coverage-rustc.sh", "prune-test-cache.py", "cargo_cache.py", "coverage_selection.py"]:
                destination = root / "scripts" / script
                shutil.copyfile(Path(__file__).resolve().parent / script, destination)
                shutil.copymode(Path(__file__).resolve().parent / script, destination)
            (root / "tools/test-affected").mkdir(parents=True)
            shutil.copyfile(Path(__file__).resolve().parent.parent / "tools/test-affected/run-tests.py",
                            root / "tools/test-affected/run-tests.py")
            (root / "Cargo.toml").write_text('''[package]
name = "coverage-fixture"
version = "0.1.0"
edition = "2024"

[workspace]
members = ["other", "empty"]
exclude = ["dependency"]

[dependencies]
coverage-dependency = { path = "dependency" }
''')
            (root / "dependency/src").mkdir(parents=True)
            (root / "dependency/Cargo.toml").write_text('''[package]
name = "coverage-dependency"
version = "0.1.0"
edition = "2024"
''')
            (root / "dependency/src/lib.rs").write_text("pub fn value() -> u32 { 1 }\n")
            (root / "empty/src").mkdir(parents=True)
            (root / "empty/Cargo.toml").write_text('''[package]
name = "empty-fixture"
version = "0.1.0"
edition = "2024"
''')
            (root / "empty/src/lib.rs").write_text("pub fn empty_value() -> u32 { 0 }\n")
            (root / "other/src").mkdir(parents=True)
            (root / "other/Cargo.toml").write_text('''[package]
name = "unselected-fixture"
version = "0.1.0"
edition = "2024"
''')
            other_source = root / "other/src/lib.rs"
            other_source.write_text('''pub fn other_value() -> u32 { 3 }
#[test]
fn other_matches() { assert_eq!(other_value(), 3); }
''')
            (root / "build.rs").write_text('fn main() { println!("cargo:rerun-if-changed=build.rs"); }\n')
            (root / "fixture.rs").write_text('fn main() { assert_eq!(2 + 2, 4); }\n')
            (root / "src/lib.rs").write_text("pub mod alpha;\npub mod beta;\n")
            for module, value in [("alpha", 1), ("beta", 2)]:
                (root / "src" / f"{module}.rs").write_text(f'''pub fn value() -> u32 {{
    {value}
}}

#[cfg(test)]
mod tests {{
    #[test]
    fn value_matches() {{
        assert_eq!(super::value(), {value});
    }}
    #[test]
    #[ignore]
    fn explicit_check() {{
        assert_eq!(super::value(), {value});
    }}
}}
''')
            result = execute("cargo", "generate-lockfile", "--offline")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            def git(*args):
                result = execute("git", *args)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                return result.stdout.strip()

            git("init", "-q", "-b", "main")
            for key, value in [("user.name", "Fixture"), ("user.email", "fixture@example.com"),
                               ("commit.gpgsign", "false"), ("core.hooksPath", "/dev/null")]:
                git("config", key, value)
            (root / ".gitignore").write_text("/target/\n/plan.json\n")
            git("add", ".")
            git("commit", "-qm", "test(ci): coverage base")
            base = git("rev-parse", "HEAD")
            alpha = root / "src/alpha.rs"
            alpha.write_text(alpha.read_text().replace("    1\n", "    1 + 0\n"))
            library = root / "src/lib.rs"
            library.write_text(library.read_text() + "pub use alpha::value as exported_value;\n")
            git("add", ".")
            git("commit", "-qm", "test(ci): executable increment")
            head = git("rev-parse", "HEAD")
            result = execute("bash", "scripts/run-cov.sh")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            report = root / "target/coverage/result/lcov.info"
            blocks = report.read_text().split("end_of_record")
            for module in ["alpha", "beta"]:
                block = next(block for block in blocks if any(
                    line.startswith("SF:") and line.endswith(f"src/{module}.rs")
                    for line in block.splitlines()
                ))
                self.assertTrue(any(
                    line.startswith("DA:") and int(line.split(",")[1]) > 0
                    for line in block.splitlines()
                ), block)
            self.assertGreater((root / "target/coverage/result/cobertura.xml").stat().st_size, 0)
            full_mappings = pr_validation.read_lcov(root, report)
            env["MF_COVERAGE_REPORT_FORMAT"] = "lcov"
            result = execute("bash", "scripts/run-cov.sh", "--report")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(pr_validation.read_lcov(root, report), full_mappings)
            self.assertIn("Coverage timing (grcov):", result.stderr)
            self.assertIn("other/src/lib.rs", report.read_text())
            for source in ["build.rs", "fixture.rs"]:
                block = next(block for block in blocks if f"SF:{source}\n" in block)
                self.assertTrue(any(line.startswith("DA:") and int(line.split(",")[1]) > 0
                                    for line in block.splitlines()), block)
            provenance = json.loads(report.with_name("source.json").read_text())
            self.assertNotIn("CARGO_PROFILE_DEV_DEBUG", provenance["input_environment"])
            self.assertNotIn("CARGO_PROFILE_TEST_DEBUG", provenance["input_environment"])
            context = {"merge": head, "tree": git("rev-parse", "HEAD^{tree}"),
                       "signature": {key: provenance[key] for key in ("toolchain", "target", "profile")}}
            context["signature"]["coverage_target"] = 95
            context["signature"]["environment"] = provenance["input_environment"]
            comparison = {"base": base, "head": head}
            plan = comparison | {"comparison_mode": "snapshot", "packages": ["coverage-fixture"], "ignored_files": []}
            coverage = pr_validation.evaluate_coverage(root, context, comparison, plan, report)
            self.assertEqual(coverage["status"], "passed")
            self.assertGreater(coverage["total"], 0)
            self.assertEqual(coverage["covered"], coverage["total"])

            dependencies = list((root / "target/coverage/build/debug/deps").glob("libcoverage_dependency-*.rlib"))
            self.assertTrue(dependencies)
            stale_binary = root / "target/stale-binary"
            binary = next(path for path in (root / "target/coverage/build/debug/deps").glob("coverage_fixture-*")
                          if path.is_file() and not path.suffix)
            shutil.copyfile(binary, stale_binary)
            before_pruning = report.read_bytes()
            result = execute("bash", "scripts/run-cov.sh", "--prune-cache")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertEqual(report.read_bytes(), before_pruning)
            self.assertTrue(all(path.is_file() for path in dependencies))
            self.assertFalse(list((root / "target/coverage/build/debug/deps").glob("libcoverage_fixture-*.rlib")))

            # A compiler-cache backup is not a current published Cargo artifact.
            backup = root / "target/coverage/build/debug/deps/.kache-prestage-fixture"
            shutil.copyfile(stale_binary, backup)
            changed = alpha.read_text().replace(
                "assert_eq!(super::value(), 1);",
                "assert_eq!(super::value(), 1); assert_eq!(super::mapping_marker(), 2);", 1)
            alpha.write_text("// Shift current executable lines.\n" * 20 + changed
                             + "\npub fn mapping_marker() -> u32 { 2 }\n")
            old_profile = root / "default_123_0_456.profraw"
            old_profile.write_text("Profiles from an earlier session must not be consumed.")
            # Separate steps must accumulate profiles without cleaning earlier crates.
            env.update(CARGO_PROFILE_DEV_DEBUG="1", CARGO_PROFILE_TEST_DEBUG="1", MF_EXPECTED_DEBUG="1")
            result = execute("bash", "scripts/run-cov.sh", "--prepare")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            provenance = json.loads(report.with_name("source.json").read_text())
            self.assertEqual(provenance["input_environment"]["CARGO_PROFILE_DEV_DEBUG"], "1")
            self.assertEqual(provenance["input_environment"]["CARGO_PROFILE_TEST_DEBUG"], "1")
            binary = next(path for path in (root / "target/coverage/build/debug/deps").glob("coverage_fixture-*")
                          if path.is_file() and not path.suffix)
            self.assertFalse(report.exists())
            self.assertFalse(report.with_name("cobertura.xml").exists())
            result = execute("bash", "scripts/run-cov.sh", "--prune-cache")
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            session = root / "target/coverage/build-cache-session"
            prepared_session = session.read_text()
            self.assertTrue(prepared_session.strip())
            isolated_env = dict(env)
            isolated_env.pop("LLVM_PROFILE_FILE", None)
            result = subprocess.run([str(binary), "--exact", "alpha::tests::value_matches"],
                                    cwd=root, env=isolated_env, capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertGreater(len(list(root.glob("default*.profraw"))), 1)
            # Package steps must reuse the shared build, never compile again.
            original_source = other_source.read_text()
            other_source.write_text('compile_error!("Package steps must reuse binaries");\n')
            for package in ["coverage-fixture", "unselected-fixture", "empty-fixture"]:
                result = execute("bash", "scripts/run-cov.sh", "--test-package", package)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(report.exists())
            result = execute("bash", "scripts/run-cov.sh", "--test-package", "coverage-fixture", "--run-ignored", "only")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("explicit_check", result.stdout + result.stderr)
            self.assertIn("2 passed", result.stdout + result.stderr)
            self.assertEqual(session.read_text(), prepared_session)
            other_source.write_text(original_source)
            result = execute("bash", "scripts/run-cov.sh", "--report")
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            blocks = report.read_text().split("end_of_record")
            for filename in ["src/alpha.rs", "src/beta.rs", "other/src/lib.rs"]:
                block = next(block for block in blocks if any(
                    line.startswith("SF:") and line.endswith(filename)
                    for line in block.splitlines()
                ))
                self.assertTrue(any(
                    line.startswith("DA:") and int(line.split(",")[1]) > 0
                    for line in block.splitlines()
                ), block)

            self.assertTrue(backup.exists())
            alpha_block = next(block for block in blocks if any(
                line.startswith("SF:") and line.endswith("src/alpha.rs") for line in block.splitlines()))
            self.assertTrue(all(int(line[3:].split(",")[0]) > 20
                                for line in alpha_block.splitlines() if line.startswith("DA:")))
            self.assertFalse((root / "target/coverage/report-binaries").exists())
            self.assertEqual(list(root.glob("default*.profraw")), [old_profile])
            self.assertTrue(list((root / "target/coverage/data").glob("subprocess-*.profraw")))
            old_profile.unlink()

            # A package outside the plan must not even compile, and its old
            # coverage mappings must not leak from the preceding full run.
            other_source.write_text('compile_error!("Unselected package must not compile");\n')
            plan = root / "plan.json"
            plan.write_text(json.dumps({"packages": ["coverage-fixture"]}))
            result = execute("bash", "scripts/run-cov.sh", "--affected-plan", str(plan))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotEqual(session.read_text(), prepared_session)
            self.assertNotIn("other/src/lib.rs", report.read_text())
            self.assertIn("src/alpha.rs", report.read_text())

            # The combined CI phase runs all selected packages without rebuilding.
            for args in [("--prepare", "--affected-plan", str(plan)), ("--test-selected",), ("--report",)]:
                result = execute("bash", "scripts/run-cov.sh", *args)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("other/src/lib.rs", report.read_text())
            self.assertIn("src/alpha.rs", report.read_text())

            # Exact selection runs the requested test and retains partial LCOV locally.
            exact = {"packages": [], "baseline_packages": ["coverage-fixture"], "tests": [
                {"package": "coverage-fixture", "binary": "coverage-fixture", "name": "alpha::tests::value_matches"}]}
            plan.write_text(json.dumps(exact))
            for args in [("--prepare", "--affected-plan", str(plan)), ("--test-selected",), ("--report",)]:
                result = execute("bash", "scripts/run-cov.sh", *args)
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                if args[0] == "--test-selected":
                    self.assertIn("1 passed", result.stdout + result.stderr)
            selection = json.loads(report.with_name("selection.json").read_text())
            self.assertEqual(selection["partial_packages"], ["coverage-fixture"])
            self.assertEqual(selection["report_packages"], [])
            self.assertTrue(report.is_file())
            self.assertFalse((report.parent / "crates/coverage-fixture.lcov").exists())

            # Missing identities widen to the baseline rather than silently skipping.
            exact["tests"][0]["name"] = "missing"
            plan.write_text(json.dumps(exact))
            result = execute("bash", "scripts/run-cov.sh", "--affected-plan", str(plan))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            selection = json.loads(report.with_name("selection.json").read_text())
            self.assertIsNotNone(selection["fallback"])
            self.assertEqual(selection["report_packages"], ["coverage-fixture"])
            self.assertNotIn("other/src/lib.rs", (report.parent / "crates/coverage-fixture.lcov").read_text())
            self.assertNotIn("dependency/src/lib.rs", (report.parent / "crates/coverage-fixture.lcov").read_text())
            plan.write_text(json.dumps({"packages": ["coverage-fixture"]}))

            source = root / "src/alpha.rs"
            source.write_text(source.read_text().replace("    1", "    99"))
            result = execute("bash", "scripts/run-cov.sh", "--affected-plan", str(plan), "-E", "test(alpha::tests::value_matches)")
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("alpha::tests::value_matches", result.stdout + result.stderr)
            self.assertFalse(report.exists())

            result = execute("bash", "scripts/run-cov.sh", "--prepare", "--affected-plan", str(plan))
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            result = execute("bash", "scripts/run-cov.sh", "--test-package", "coverage-fixture")
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertFalse(report.exists())

            plan.write_text(json.dumps({"packages": []}))
            for phase in [(), ("--prepare",)]:
                report.write_text("stale coverage")
                result = execute("bash", "scripts/run-cov.sh", *phase, "--affected-plan", str(plan))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn("No affected Rust package tests", result.stdout)
                self.assertFalse(report.exists())
                self.assertFalse((root / "target/coverage/binaries.json").exists())

            for invalid in [{}, {"packages": [], "tests": [{"name": "selected"}]},
                            {"packages": ["coverage-fixture"], "tests": None}]:
                plan.write_text(json.dumps(invalid))
                result = execute("bash", "scripts/run-cov.sh", "--affected-plan", str(plan))
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertFalse(report.exists())

    def test_coverage_rustc_wrapper_instruments_workspace_and_skips_third_party(self):
        wrapper = Path(__file__).resolve().parent / "coverage-rustc.sh"
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory).resolve()
            fake_rustc = root / "fake-rustc"
            fake_rustc.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\"\n")
            fake_rustc.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if k != "MF_COVERAGE_INNER_RUSTC_WRAPPER"}

            def invoke(*args):
                result = subprocess.run(
                    [str(wrapper), str(fake_rustc), *args],
                    cwd=root, env=env, capture_output=True, text=True, check=True,
                )
                return result.stdout.splitlines()

            self.assertEqual(invoke("-vV"), ["-vV"])
            self.assertIn("-Cinstrument-coverage", invoke("--crate-name", "mf_runtime", "crates/mf-runtime/src/lib.rs"))
            self.assertIn("-Cinstrument-coverage", invoke("--crate-name", "runner", "/tmp/gen/src/main.rs"))
            self.assertEqual(
                invoke("--crate-name", "mf_runtime", "-Cinstrument-coverage", "crates/mf-runtime/src/lib.rs").count("-Cinstrument-coverage"),
                1,
            )
            for third_party in [
                "/home/runner/.cargo/registry/src/index/serde-1.0/src/lib.rs",
                "/home/runner/.cargo/git/checkouts/gpui/src/lib.rs",
                str(root / "target/coverage-fixtures/vendor/tokio-1.0/src/lib.rs"),
                "/nix/store/abc-source/src/lib.rs",
            ]:
                with self.subTest(third_party=third_party):
                    self.assertNotIn("-Cinstrument-coverage", invoke("--crate-name", "dep", third_party))


if __name__ == "__main__":
    unittest.main()
