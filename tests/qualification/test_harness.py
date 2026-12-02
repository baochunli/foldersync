#!/usr/bin/env python3
"""Unit and safety-guardrail tests for the FolderSync qualification harness."""

from __future__ import annotations

import hashlib
import json
import os
import plistlib
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import common  # noqa: E402
import run_drive_qualification  # noqa: E402


@unittest.skipUnless(sys.platform == "darwin", "packaging requires macOS tools")
class PackagingIconTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.repo = self.root / "repo"
        packaging = self.repo / "packaging"
        self.default = packaging / "icon" / "FolderSync.icns"
        self.default.parent.mkdir(parents=True)
        self.default.write_text("built-in icon")
        self.sidebar = packaging / "icon" / "FolderSyncSidebarTemplate.pdf"
        self.sidebar.write_bytes(b"%PDF-1.4\n%fake sidebar template\n")
        self.override = self.root / "override.icns"
        self.override.write_text("custom icon")
        self.build = packaging / "build-app.sh"
        shutil.copyfile(common.REPO_ROOT / "packaging" / self.build.name, self.build)

        rclone = self.repo / ".tools" / "rclone" / "test" / "rclone"
        rclone.parent.mkdir(parents=True)
        rclone.write_bytes(b"fake rclone")
        rclone.chmod(0o755)
        digest = hashlib.sha256(rclone.read_bytes()).hexdigest()
        (packaging / "qualification-manifest.toml").write_text(
            f'[nsh]\nversion = "0.6.1"\n[rclone]\nversion = "test"\n'
            f'[rclone.osx-arm64]\narchive_sha256 = "{digest}"\nbinary_sha256 = "{digest}"\n'
        )

        # Stop after icon staging, before building or signing any app.
        self.nsh = self.root / "nsh"
        self.nsh.write_text(
            '#!/bin/bash\nset -eu\n'
            'if [[ "$1" == --version ]]; then echo "nsh 0.6.1"; exit; fi\n'
            'while [[ "$1" != --out ]]; do shift; done\n'
            'cat "${2%/*}/AppIcon.icns"\nexit 42\n'
        )
        self.nsh.chmod(0o755)
        # The selection tests use text fixtures. Actual ICNS decoding uses macOS iconutil.
        iconutil = self.root / "iconutil"
        iconutil.write_text("#!/bin/sh\nexit 0\n")
        iconutil.chmod(0o755)
        (self.root / "home").mkdir()
        (self.root / "state").mkdir()

    def package(self, *args: str, env_icon: str = "") -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", str(self.build), "--arch", "arm64", "--nsh-bin", str(self.nsh), *args],
            env={
                **os.environ,
                "PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}",
                "HOME": str(self.root / "home"),
                "FOLDERSYNC_STATE_DIR": str(self.root / "state"),
                "FOLDERSYNC_ICON": env_icon,
            },
            capture_output=True, text=True,
        )

    def test_default_icon_is_staged_without_override(self) -> None:
        result = self.package()
        self.assertEqual(result.stdout.splitlines()[-1], self.default.read_text())
        self.assertEqual(result.returncode, 42, result.stderr)

    def test_default_icon_requires_regular_file_and_real_directories(self) -> None:
        self.default.unlink()
        with self.subTest("missing"):
            self.assertIn("bundled icon", self.package().stderr)
        self.default.mkdir()
        with self.subTest("directory"):
            self.assertIn("bundled icon", self.package().stderr)
        self.default.rmdir()
        self.default.symlink_to(self.override)
        with self.subTest("symlinked file"):
            self.assertIn("bundled icon", self.package().stderr)
        self.default.unlink()
        self.sidebar.unlink()
        self.default.parent.rmdir()
        self.default.parent.symlink_to(self.root, target_is_directory=True)
        (self.root / self.default.name).write_text("symlinked directory")
        with self.subTest("symlinked directory"):
            self.assertIn("bundled icon", self.package().stderr)

    def test_sidebar_icon_requires_regular_file_and_real_directories(self) -> None:
        self.sidebar.unlink()
        with self.subTest("missing"):
            result = self.package()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("sidebar template", result.stderr)
        self.sidebar.mkdir()
        with self.subTest("directory"):
            result = self.package()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("sidebar template", result.stderr)
        self.sidebar.rmdir()
        other_pdf = self.root / "other.pdf"
        other_pdf.write_bytes(b"%PDF-1.4\n")
        self.sidebar.symlink_to(other_pdf)
        with self.subTest("symlinked file"):
            result = self.package()
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("sidebar template", result.stderr)
        self.sidebar.unlink()
        self.default.unlink()
        self.sidebar.parent.rmdir()
        self.sidebar.parent.symlink_to(self.root, target_is_directory=True)
        (self.root / self.sidebar.name).write_bytes(b"%PDF-1.4\n")
        with self.subTest("symlinked directory with app icon override"):
            result = self.package("--icon", str(self.override))
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("sidebar template", result.stderr)

    def test_packaged_app_stages_sidebar_template_and_preserves_app_icon_override(self) -> None:
        # Build minimal fake repo artifacts so build-app.sh completes bundle staging
        # without compiling Rust/Swift or invoking real codesign.
        (self.repo / "NOTICE").write_text("notice\n")
        (self.repo / "LICENSE").write_text("mit\n")
        notices = self.repo / "packaging" / "notices"
        notices.mkdir(parents=True)
        (notices / "NSH-LICENSE-APACHE-2.0.txt").write_text("apache\n")
        (notices / "RCLONE-LICENSE-MIT.txt").write_text("mit\n")
        fonts = self.repo / "apps" / "sync-ui" / "assets" / "fonts"
        fonts.mkdir(parents=True)
        (fonts / "OFL.txt").write_text("ofl\n")

        ext_build = self.repo / "apps" / "finder-extension" / "build.sh"
        ext_build.parent.mkdir(parents=True)
        ext_build.write_text(
            "#!/bin/bash\nset -eu\nout=\"\"\nent=\"\"\n"
            "while [[ $# -gt 0 ]]; do\n"
            "  case \"$1\" in\n"
            "    --out) out=\"$2\"; shift 2 ;;\n"
            "    --entitlements-out) ent=\"$2\"; shift 2 ;;\n"
            "    --bundle-id|--version|--build|--arch) shift 2 ;;\n"
            "    *) shift ;;\n"
            "  esac\n"
            "done\n"
            "mkdir -p \"$out/FolderSyncFinder.appex/Contents/MacOS\"\n"
            "printf 'stub' > \"$out/FolderSyncFinder.appex/Contents/MacOS/FolderSyncFinder\"\n"
            "printf '<plist version=\"1.0\"><dict/></plist>' > \"$ent\"\n"
        )
        ext_build.chmod(0o755)

        full_nsh = self.root / "nsh-full"
        full_nsh.write_text(
            "#!/bin/bash\nset -eu\n"
            "if [[ \"$1\" == --version ]]; then echo 'nsh 0.6.1'; exit; fi\n"
            "while [[ \"$1\" != --out ]]; do shift; done\n"
            "out=\"$2\"\n"
            "mkdir -p \"$out/FolderSync.app/Contents/MacOS\" \"$out/FolderSync.app/Contents/Resources\"\n"
            "printf '#!/bin/sh\\n' > \"$out/FolderSync.app/Contents/MacOS/FolderSync\"\n"
            "chmod 755 \"$out/FolderSync.app/Contents/MacOS/FolderSync\"\n"
            "cat > \"$out/FolderSync.app/Contents/Info.plist\" <<'PLIST'\n"
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n"
            "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n"
            "<plist version=\"1.0\"><dict>\n"
            "  <key>CFBundleIdentifier</key><string>dev.foldersync.app</string>\n"
            "  <key>CFBundleShortVersionString</key><string>1.0.0</string>\n"
            "  <key>CFBundleVersion</key><string>1</string>\n"
            "</dict></plist>\n"
            "PLIST\n"
        )
        full_nsh.chmod(0o755)

        fake_codesign = self.root / "codesign"
        fake_codesign.write_text("#!/bin/sh\nexit 0\n")
        fake_codesign.chmod(0o755)

        for label, extra_args, expected_app_icon in (
            ("default", (), self.default.read_bytes()),
            ("override", ("--icon", str(self.override)), self.override.read_bytes()),
        ):
            with self.subTest(mode=label):
                out_dir = self.repo / "target" / f"pkg-{label}"
                result = subprocess.run(
                    ["bash", str(self.build), "--arch", "arm64", "--nsh-bin", str(full_nsh), "--out", str(out_dir), *extra_args],
                    env={
                        **os.environ,
                        "PATH": f"{self.root}{os.pathsep}{os.environ['PATH']}",
                        "HOME": str(self.root / "home"),
                        "FOLDERSYNC_STATE_DIR": str(self.root / "state"),
                        "FOLDERSYNC_ICON": "",
                    },
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                app = out_dir / "FolderSync.app"
                self.assertEqual((app / "Contents" / "Resources" / "AppIcon.icns").read_bytes(), expected_app_icon)
                sidebar_out = app / "Contents" / "Resources" / "FolderSyncSidebarTemplate.pdf"
                self.assertTrue(sidebar_out.is_file())
                self.assertEqual(sidebar_out.read_bytes(), self.sidebar.read_bytes())
                plist = plistlib.loads((app / "Contents" / "Info.plist").read_bytes())
                self.assertEqual(plist["CFBundleIconFile"], "AppIcon")
                self.assertEqual(
                    plist["CFBundleIcons"]["CFBundlePrimaryIcon"]["CFBundleSymbolName"],
                    "FolderSyncSidebarTemplate",
                )

    def build_mock_host(self) -> Path:
        # build.sh requires its output and generated handoff state under the repo's
        # target/. Use the private fixture repo so its cleanup owns both paths.
        target_dir = self.repo / "target"
        if self.repo.is_symlink() or target_dir.is_symlink():
            raise ValueError(f"refusing symlinked mock-host target or ancestor: {target_dir}")
        target_dir.mkdir(exist_ok=True)
        out_dir = Path(tempfile.mkdtemp(prefix="test-finder-sidebar-", dir=target_dir))
        ext_dir = Path("apps") / "finder-extension"
        shutil.copytree(common.REPO_ROOT / ext_dir, self.repo / ext_dir)
        result = subprocess.run(
            ["bash", str(self.repo / ext_dir / "build.sh"), "--with-mock-host", "--no-sign", "--out", str(out_dir)],
            env={
                **os.environ,
                "HOME": str(self.root / "home"),
                "FOLDERSYNC_STATE_DIR": str(self.root / "state"),
            },
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return out_dir / "FolderSyncHost.app"

    def test_finder_extension_mock_host_stages_sidebar_template_and_plist_key(self) -> None:
        bundled_pdf = common.REPO_ROOT / self.sidebar.relative_to(self.repo)
        self.assertTrue(bundled_pdf.is_file())
        self.assertTrue(bundled_pdf.read_bytes().startswith(b"%PDF-"))
        shutil.copyfile(bundled_pdf, self.sidebar)

        host_app = self.build_mock_host()
        sidebar_out = host_app / "Contents" / "Resources" / "FolderSyncSidebarTemplate.pdf"
        self.assertTrue(sidebar_out.is_file(), "mock host app must contain FolderSyncSidebarTemplate.pdf")
        self.assertEqual(sidebar_out.read_bytes(), bundled_pdf.read_bytes())
        host_plist = plistlib.loads((host_app / "Contents" / "Info.plist").read_bytes())
        self.assertEqual(
            host_plist["CFBundleIcons"]["CFBundlePrimaryIcon"]["CFBundleSymbolName"],
            "FolderSyncSidebarTemplate",
        )
        appex_plist = plistlib.loads(
            (host_app / "Contents" / "PlugIns" / "FolderSyncFinder.appex" / "Contents" / "Info.plist").read_bytes()
        )
        self.assertEqual(appex_plist["NSExtension"]["NSExtensionPointIdentifier"], "com.apple.FinderSync")

    def test_finder_extension_mock_host_refuses_symlinked_target(self) -> None:
        outside = self.root / "outside"
        sentinel = outside / f"test-finder-sidebar-{os.getpid()}" / "keep.txt"
        sentinel.parent.mkdir(parents=True)
        sentinel.write_text("keep")
        target = self.repo / "target"
        target.symlink_to(outside, target_is_directory=True)

        try:
            with self.assertRaisesRegex(ValueError, "symlinked.*target"):
                self.build_mock_host()
        finally:
            self.assertTrue(target.is_symlink())
            self.assertEqual(set(outside.rglob("*")), {sentinel.parent, sentinel})
            self.assertEqual(sentinel.read_text(), "keep")

    def test_sidebar_renderer_rejects_unsupported_svg(self) -> None:
        icon_dir = common.REPO_ROOT / "packaging" / "icon"
        renderer = self.root / "render_sidebar_pdf"
        env = {
            **os.environ,
            "HOME": str(self.root / "home"),
            "FOLDERSYNC_STATE_DIR": str(self.root / "state"),
        }
        subprocess.run(
            ["swiftc", str(icon_dir / "scripts" / "render_sidebar_pdf.swift"), "-o", str(renderer)],
            env=env,
            check=True,
        )
        master = (icon_dir / "FolderSync-sidebar.svg").read_text()
        svg = self.root / "input.svg"
        pdf = self.root / "output.pdf"
        for unsupported, svg_text in (
            ("transform", master.replace("<g ", '<g transform="translate(1 0)" ', 1)),
            ("fill", master.replace('fill="none"', 'fill="red"')),
            ("circle", master.replace("</g>", '<circle cx="9" cy="9" r="2"/></g>')),
            ("opacity", master.replace("<path ", '<path opacity="0.5" ', 1)),
        ):
            with self.subTest(unsupported=unsupported):
                svg.write_text(svg_text)
                result = subprocess.run([str(renderer), str(svg), str(pdf)], env=env, capture_output=True, text=True)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(unsupported, result.stderr)
                self.assertFalse(pdf.exists())

    def test_explicit_icon_inside_repository_is_rejected(self) -> None:
        for args, env_icon in ((("--icon", str(self.default)), ""), ((), str(self.default))):
            with self.subTest(args=args):
                result = self.package(*args, env_icon=env_icon)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("outside the repository", result.stderr)

    def test_explicit_icon_outside_repository_overrides_default(self) -> None:
        for args, env_icon in (
            (("--icon", str(self.override)), str(self.default)),
            ((), str(self.override)),
        ):
            with self.subTest(args=args):
                result = self.package(*args, env_icon=env_icon)
                self.assertEqual(result.returncode, 42, result.stderr)
                self.assertEqual(result.stdout.splitlines()[-1], self.override.read_text())


class QualificationHarnessTests(unittest.TestCase):
    def test_deterministic_truth_set_and_hash_accounting(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            t1 = common.TruthSet(root / "truth1", seed=42)
            t2 = common.TruthSet(root / "truth2", seed=42)

            b1, h1 = t1.generate_version("v1", "docs/notes.txt", size_bytes=200)
            b2, h2 = t2.generate_version("v1", "docs/notes.txt", size_bytes=200)
            self.assertEqual(b1, b2)
            self.assertEqual(h1, h2)

            live = root / "live"
            h_written = t1.write_into(live, "docs/notes.txt", "v1-live", size_bytes=200)
            locs = t1.find_hash_locations(h_written, {"live": live})
            self.assertEqual(locs, ["live:docs/notes.txt"])

    def test_manifest_parses_pinned_rclone(self) -> None:
        manifest = common.parse_qualification_manifest()
        self.assertEqual(manifest["rclone"]["version"], "1.76.0")
        self.assertEqual(len(manifest["rclone.osx-arm64"]["binary_sha256"]), 64)
        self.assertEqual(len(manifest["rclone.linux-amd64"]["binary_sha256"]), 64)

    def test_drive_harness_refuses_missing_required_flags(self) -> None:
        script = Path(__file__).resolve().parent / "run_drive_qualification.py"
        for bad_args in (
            [],
            ["--remote", "qualdrive"],
            ["--state-dir", "/tmp/qual-state"],
            ["--remote", "qualdrive", "--state-dir", "/tmp/qual-state"],
        ):
            proc = subprocess.run(
                [sys.executable, str(script), *bad_args],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(proc.returncode, 0, f"expected refusal for {bad_args}")

    def test_drive_harness_refuses_real_state_dir_and_global_rclone_config(self) -> None:
        script = Path(__file__).resolve().parent / "run_drive_qualification.py"
        real_state = Path.home() / "Library" / "Application Support" / "FolderSync"
        global_cfg = Path.home() / ".config" / "rclone" / "rclone.conf"

        p1 = subprocess.run(
            [
                sys.executable,
                str(script),
                "--remote",
                "qualdrive",
                "--state-dir",
                str(real_state),
                "--rclone-config",
                "/tmp/disposable.conf",
                "--dry-run",
            ],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(p1.returncode, 0)
        self.assertIn("real FolderSync state directory", p1.stderr)

        with tempfile.TemporaryDirectory() as tmp:
            safe_state = Path(tmp).resolve() / "qual-safe-state"
            p2 = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--remote",
                    "qualdrive",
                    "--state-dir",
                    str(safe_state),
                    "--rclone-config",
                    str(global_cfg),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p2.returncode, 0)
            self.assertIn(".config/rclone", p2.stderr)

    def test_drive_harness_dry_run_validates_cleanly_without_touching_drive(self) -> None:
        script = Path(__file__).resolve().parent / "run-drive.sh"
        with tempfile.TemporaryDirectory() as tmp:
            p = subprocess.run(
                [
                    "bash",
                    str(script),
                    "--remote",
                    "qualdrive",
                    "--account-b",
                    "seconddrive",
                    "--state-dir",
                    str(Path(tmp) / "state"),
                    "--rclone-config",
                    str(Path(tmp) / "disposable.conf"),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            plan = json.loads(p.stdout)
            self.assertEqual(plan["mode"], "dry-run")
            self.assertEqual(plan["remote"], "qualdrive")
            self.assertEqual(plan["account_b"], "seconddrive")
            self.assertEqual(plan["overall_expected_status"], "INCOMPLETE")
            self.assertIn("drive_preflight_account_and_folder_ids", plan["scenarios"])
            self.assertIn("drive_three_client_same_file_edit_conflict", plan["scenarios"])
            self.assertIn("drive_two_account_ownership_and_recovery_move", plan["scenarios"])
            skip_plan = " ".join(plan["owner_skip_unchanged_plan"])
            for expected in ("skipped_unchanged", "RCLONE_TEST", "bearer expiry", "different volume UUID", "24-hour"):
                self.assertIn(expected, skip_plan)
            live_plan = " ".join(plan["owner_live_sync_plan"])
            for expected in ("within one poll", "Rename or move", "one minute", "45-second", "changes.list", "90-second"):
                self.assertIn(expected, live_plan)
            self.assertNotIn("drive_bisync_listing_timing", plan["scenarios"])
            self.assertFalse((Path(tmp) / "state").exists())

    def test_drive_listing_timing_dry_run_plans_an_opt_in_no_change_benchmark(self) -> None:
        script = Path(__file__).resolve().parent / "run-drive.sh"
        with tempfile.TemporaryDirectory() as tmp:
            state = Path(tmp) / "state"
            result = subprocess.run(
                [str(script), "--remote", "qualdrive", "--state-dir", str(state),
                 "--rclone-config", str(Path(tmp) / "disposable.conf"),
                 "--only", "drive_bisync_listing_timing", "--dry-run"],
                capture_output=True,
                text=True,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            plan = json.loads(result.stdout)
            self.assertEqual(plan["scenarios"], [
                "drive_preflight_account_and_folder_ids", "drive_bisync_listing_timing", "drive_cleanup",
            ])
            self.assertEqual(plan["listing_timing"], {"files": 512, "directories": 144, "runs": 3})
            self.assertFalse(state.exists())

    def test_evidence_writer_emits_json_and_markdown(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            ev = common.ScenarioEvidence(
                name="demo",
                description="Demo scenario",
                started_at="2026-11-20T00:00:00Z",
                finished_at="2026-11-20T00:00:05Z",
                injected_failure="none",
                passed=True,
                conclusion="supported",
                hash_accounting=[
                    {
                        "label": "v1",
                        "rel_path": "a.txt",
                        "sha256": "a" * 64,
                        "locations": ["client-a:a.txt"],
                        "verified": True,
                    }
                ],
            )
            common.write_evidence_files(
                json_path=out / "ev.json",
                md_path=out / "ev.md",
                suite_name="test-suite",
                seed=1,
                started_at="2026-11-20T00:00:00Z",
                finished_at="2026-11-20T00:00:05Z",
                versions={"rclone_version": "1.76.0"},
                scenarios=[ev],
                overall_conclusion="ok",
            )
            parsed = json.loads((out / "ev.json").read_text(encoding="utf-8"))
            self.assertTrue(parsed["passed"])
            md = (out / "ev.md").read_text(encoding="utf-8")
            self.assertIn("FolderSync Qualification Evidence", md)
            self.assertIn("`demo`", md)

    def test_packaging_and_notarize_safety_guardrails(self) -> None:
        build_script = common.REPO_ROOT / "packaging" / "build-app.sh"
        notarize_script = common.REPO_ROOT / "packaging" / "notarize.sh"

        # build-app.sh must refuse system /Applications output paths.
        p_sys = subprocess.run(
            ["bash", str(build_script), "--out", "/Applications"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(p_sys.returncode, 0)
        self.assertIn("refusing", p_sys.stderr.lower())

        # notarize.sh must require --keychain-profile and refuse whitespace.
        p_missing = subprocess.run(
            ["bash", str(notarize_script), "--dry-run"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(p_missing.returncode, 0)
        self.assertIn("--keychain-profile", p_missing.stderr)

        p_space = subprocess.run(
            ["bash", str(notarize_script), "--keychain-profile", "bad profile", "--dry-run"],
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(p_space.returncode, 0)
        self.assertIn("whitespace", p_space.stderr)

        # build-app.sh and finder-extension/build.sh must refuse --out outside target/,
        # parent traversal out of target/, symlinked parents inside target/, and --shared-dir.
        ext_script = common.REPO_ROOT / "apps" / "finder-extension" / "build.sh"
        with tempfile.TemporaryDirectory() as tmp:
            outside = Path(tmp) / "outside-out"
            for script in (build_script, ext_script):
                for bad_out in (str(outside), str(common.REPO_ROOT / "target" / ".." / "escaped")):
                    p = subprocess.run(["bash", str(script), "--out", bad_out], capture_output=True, text=True)
                    self.assertNotEqual(p.returncode, 0, f"{script.name} must reject --out {bad_out}")
                    self.assertFalse(outside.exists(), f"{script.name} must not create {outside}")

                p_shared = subprocess.run(
                    ["bash", str(script), "--shared-dir", str(outside)],
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(p_shared.returncode, 0, f"{script.name} must reject arbitrary --shared-dir")
                self.assertFalse(outside.exists())

            # Symlinked directory inside target/ pointing outside must be rejected BEFORE any write/rm.
            target_dir = common.REPO_ROOT / "target"
            target_dir.mkdir(exist_ok=True)
            sym = target_dir / f"test-symlink-escape-{os.getpid()}"
            if sym.is_symlink() or sym.exists():
                sym.unlink()
            outside.mkdir()
            sentinel = outside / "FolderSync.app"
            sentinel.mkdir()
            (sentinel / "keep.txt").write_text("precious", encoding="utf-8")
            sym.symlink_to(outside)
            try:
                p_sym = subprocess.run(
                    ["bash", str(build_script), "--out", str(sym)],
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(p_sym.returncode, 0, "build-app.sh must refuse symlinked --out inside target/")
                self.assertTrue((sentinel / "keep.txt").is_file(), "must never touch or delete through symlinked --out")

                p_sym_ext = subprocess.run(
                    ["bash", str(ext_script), "--out", str(sym)],
                    capture_output=True,
                    text=True,
                )
                self.assertNotEqual(p_sym_ext.returncode, 0, "finder build.sh must refuse symlinked --out inside target/")

                # Trailing-newline --out must be rejected up front so command substitution
                # cannot strip the newline and turn a non-existent path into the symlink.
                for script in (build_script, ext_script):
                    p_nl = subprocess.run(
                        ["bash", str(script), "--out", str(sym) + "\n"],
                        capture_output=True,
                        text=True,
                    )
                    self.assertNotEqual(p_nl.returncode, 0, f"{script.name} must reject trailing-newline --out")
                    self.assertTrue((sentinel / "keep.txt").is_file(), "trailing-newline --out must never touch symlink target")

                # Pre-existing symlink at fixed entitlements leaf inside a valid --out must not be followed.
                valid_out = target_dir / f"test-leaf-guard-{os.getpid()}"
                valid_out.mkdir(exist_ok=True)
                victim = outside / "victim.plist"
                victim.write_text("UNTOUCHED", encoding="utf-8")
                ent_link = valid_out / "FinderExtension.effective.entitlements"
                if ent_link.is_symlink() or ent_link.exists():
                    ent_link.unlink()
                ent_link.symlink_to(victim)
                try:
                    subprocess.run(
                        ["bash", str(ext_script), "--out", str(valid_out), "--no-sign"],
                        capture_output=True,
                        text=True,
                    )
                    self.assertEqual(
                        victim.read_text(encoding="utf-8"),
                        "UNTOUCHED",
                        "finder build.sh must never overwrite a symlinked fixed entitlements file inside --out",
                    )
                finally:
                    import shutil
                    shutil.rmtree(valid_out, ignore_errors=True)
            finally:
                if sym.is_symlink():
                    sym.unlink()

    def test_redacts_credential_helper_stderr_and_blocks_pass_on_not_run(self) -> None:
        raw_json = '{"level":"error","msg":"--password-command stderr: TOP_SECRET_PASSPHRASE\\nLINE2_SECRET","source":"config/crypt.go:199"}'
        raw_plain = "\n".join([
            "2026/11/20 19:00:00 ERROR : --password-command stderr: ANOTHER_SECRET_123",
            "second secret line",
            "",
            "SECRET_AFTER_BLANK_LINE",
            "{",
            "SECRET_AFTER_OPEN_BRACE",
            '{"not_rclone":"SECRET_IN_UNSTRUCTURED_JSON"}',
            "2026/11/20 19:00:00 SECRET_AFTER_BARE_TIMESTAMP",
            "2026/11/20 19:00:01 INFO  : Safe post-error rclone log line",
            '{"level":"info","msg":"Safe structured rclone line"}',
        ])
        benign = "2026/11/20 19:00:00 INFO : Copied notes/--password-command stderr: draft.txt"

        red_json = common.redact_credential_stderr(raw_json)
        self.assertNotIn("TOP_SECRET_PASSPHRASE", red_json)
        self.assertNotIn("LINE2_SECRET", red_json)
        self.assertIn("[REDACTED]", red_json)

        red_plain = common.redact_credential_stderr(raw_plain)
        for leaked in (
            "ANOTHER_SECRET_123",
            "second secret line",
            "SECRET_AFTER_BLANK_LINE",
            "SECRET_AFTER_OPEN_BRACE",
            "SECRET_IN_UNSTRUCTURED_JSON",
            "SECRET_AFTER_BARE_TIMESTAMP",
        ):
            self.assertNotIn(leaked, red_plain, f"secret continuation leaked: {leaked}")
        self.assertIn("[REDACTED]", red_plain)
        self.assertIn("Safe post-error rclone log line", red_plain)
        self.assertIn("Safe structured rclone line", red_plain)

        self.assertEqual(common.redact_credential_stderr(benign), benign)

        # Verify the Drive capture boundary redacts multiline stderr in records and exceptions.
        from unittest import mock
        with tempfile.TemporaryDirectory() as tmp:
            client = run_drive_qualification.Client("client-a", Path(tmp), "qual")
            runner = run_drive_qualification.DriveRunner(Path("/fixture path/sync-cli"), Path("/bin/true"))
            runner.device_ids[client.name] = "device-123"
            fake_proc = subprocess.CompletedProcess(
                args=["rclone"],
                returncode=1,
                stdout="",
                stderr=raw_plain,
            )
            with mock.patch("subprocess.run", return_value=fake_proc) as mocked_run:
                with self.assertRaises(RuntimeError) as ctx:
                    runner.cloud(client, "lsjson", "qual:")
                called_cmd = mocked_run.call_args[0][0]
                self.assertIn("--use-json-log", called_cmd)
                self.assertIn('"/fixture path/sync-cli" credential-helper --account device-123/qual', called_cmd)
                rec = runner.commands[-1]
                self.assertNotIn("--password-command", rec["args"])
                self.assertNotIn("SECRET_AFTER_BLANK_LINE", rec["stderr"])
                self.assertNotIn("SECRET_AFTER_BARE_TIMESTAMP", rec["stderr"])
                self.assertNotIn("SECRET_AFTER_BLANK_LINE", str(ctx.exception))
                self.assertNotIn("SECRET_AFTER_OPEN_BRACE", str(ctx.exception))
                self.assertNotIn("SECRET_AFTER_BARE_TIMESTAMP", str(ctx.exception))

        # Overall evidence status must NEVER be PASS when any scenario is NOT RUN or NOT VERIFIED.
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp)
            s_ok = common.ScenarioEvidence(
                name="preflight",
                description="ok",
                started_at="2026-11-20T00:00:00Z",
                finished_at="2026-11-20T00:00:01Z",
                injected_failure="none",
                passed=True,
                status="PASS",
                conclusion="ok",
            )
            s_nr = common.ScenarioEvidence(
                name="drive_conflict",
                description="pending",
                started_at="2026-11-20T00:00:01Z",
                finished_at="2026-11-20T00:00:01Z",
                injected_failure="none",
                passed=False,
                status="NOT RUN",
                conclusion="blocked on drive-t4",
            )
            common.write_evidence_files(
                json_path=out / "ev.json",
                md_path=out / "ev.md",
                suite_name="drive-test",
                seed=1,
                started_at="2026-11-20T00:00:00Z",
                finished_at="2026-11-20T00:00:01Z",
                versions={},
                scenarios=[s_ok, s_nr],
                overall_conclusion="incomplete",
            )
            parsed = json.loads((out / "ev.json").read_text(encoding="utf-8"))
            self.assertFalse(parsed["passed"])
            self.assertEqual(parsed["status"], "INCOMPLETE")
            self.assertIn("`NOT RUN`", (out / "ev.md").read_text(encoding="utf-8"))

    def test_drive_harness_refuses_non_empty_or_symlinked_state_dir(self) -> None:
        script = Path(__file__).resolve().parent / "run_drive_qualification.py"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            cfg = root / "disposable.conf"
            cfg.write_text("", encoding="utf-8")

            non_empty = root / "existing-state"
            non_empty.mkdir()
            (non_empty / "preexisting.txt").write_text("x", encoding="utf-8")
            p_ne = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--remote",
                    "qualdrive",
                    "--state-dir",
                    str(non_empty),
                    "--rclone-config",
                    str(cfg),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_ne.returncode, 0)
            self.assertIn("empty", p_ne.stderr.lower())

            target_dir = root / "real-dir"
            target_dir.mkdir()
            sym_state = root / "sym-state"
            sym_state.symlink_to(target_dir)
            p_sym = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--remote",
                    "qualdrive",
                    "--state-dir",
                    str(sym_state),
                    "--rclone-config",
                    str(cfg),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_sym.returncode, 0)
            self.assertIn("symlink", p_sym.stderr.lower())

            # Symlinked ancestor two levels up (`fixture-parent/link/fresh`) must also be refused.
            outside_target = root / "outside-target"
            outside_target.mkdir()
            nested_parent = root / "fixture-parent"
            nested_parent.mkdir()
            ancestor_link = nested_parent / "link"
            ancestor_link.symlink_to(outside_target)
            redirected_fresh = ancestor_link / "fresh"
            p_anc = subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--remote",
                    "qualdrive",
                    "--state-dir",
                    str(redirected_fresh),
                    "--rclone-config",
                    str(cfg),
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(p_anc.returncode, 0)
            self.assertIn("symlink", p_anc.stderr.lower())
            self.assertFalse((outside_target / "fresh").exists())

            with self.assertRaises(ValueError):
                run_drive_qualification.open_exclusive_state_dir_fd(redirected_fresh)
            self.assertFalse((outside_target / "fresh").exists())

    def test_interruption_mid_transfer_predicate_requires_post_signal_and_log_evidence(self) -> None:
        import run_local_qualification as rlq

        evidence = {
            "signal_confirmed": True,
            "count_before_signal": 4,
            "count_after_signal": 12,
            "count_after_exit": 20,
            "batch_count": 500,
            "cli_returncode": 1,
            "run_log_shows_sigint": True,
        }
        self.assertTrue(rlq.is_mid_transfer_interruption_verified(**evidence))
        for missing in (
            {"signal_confirmed": False},
            {"count_before_signal": 0},
            {"count_after_signal": 500},
            {"count_after_exit": 500},
            {"cli_returncode": 0},
            {"run_log_shows_sigint": False},
        ):
            with self.subTest(missing=missing):
                self.assertFalse(rlq.is_mid_transfer_interruption_verified(**(evidence | missing)))

    def test_stopped_ready_requires_snapshot_run_and_artifact_to_agree(self) -> None:
        import run_local_qualification as rlq

        mapping = {
            "last_run_id": "run-stopped",
            "readiness": "Ready",
            "execution": "Idle",
            "intent": "Enabled",
            "last_run_outcome": "Stopped",
            "counters": {"open_recovery_cases": 0},
        }
        run = {"id": "run-stopped", "mode": "normal", "status": "stopped", "outcome_kind": "stopped"}
        outcome = {"run_id": "run-stopped", "status": "stopped", "outcome_kind": "stopped"}
        self.assertTrue(rlq.is_stopped_ready(mapping, run, outcome))
        self.assertFalse(rlq.is_stopped_ready(mapping | {"readiness": "RecoveryRequired"}, run, outcome))
        self.assertFalse(rlq.is_stopped_ready(mapping | {"counters": {"open_recovery_cases": 1}}, run, outcome))
        self.assertFalse(rlq.is_stopped_ready(mapping, run | {"outcome_kind": "interrupted"}, outcome))
        self.assertFalse(rlq.is_stopped_ready(mapping, run, {}))

    def test_continuation_requires_normal_recover_and_exact_truth_on_both_sides(self) -> None:
        import run_local_qualification as rlq

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            client = Mock()
            client.local_dir = root / "local"
            client.state_dir = root / "state"
            remote = root / "remote"
            workdir = client.state_dir / "bisync"
            truth = common.TruthSet(root / "truth", seed=7)
            digest = truth.write_into(client.local_dir, "note.txt", "seed")
            remote.mkdir()
            (remote / "note.txt").write_bytes((client.local_dir / "note.txt").read_bytes())
            run_dir = client.state_dir / "runs" / "run-next"
            run_dir.mkdir(parents=True)
            client.run_once.return_value = {"returncode": 0}
            client.status_json.return_value = {
                "mappings": [{
                    "last_run_id": "run-next",
                    "readiness": "Ready",
                    "counters": {"open_recovery_cases": 0},
                }],
            }
            client.sqlite_runs.return_value = [{
                "id": "run-next",
                "mapping_id": "mapping",
                "mode": "normal",
                "status": "completed",
                "outcome_kind": "success",
                "workdir_path": str(workdir),
            }]
            argv = ["bisync", "--resilient", "--recover", "--workdir", str(workdir)]
            for missing_flag, extra_file in ((False, False), (True, False), (False, True)):
                with self.subTest(missing_flag=missing_flag, extra_file=extra_file):
                    (run_dir / "argv.json").write_text(json.dumps({
                        "run_id": "run-next",
                        "mode": "normal",
                        "argv": [arg for arg in argv if not missing_flag or arg != "--recover"],
                    }))
                    if extra_file:
                        (remote / "unexpected.txt").write_bytes(b"extra")
                    _, evidence = rlq.run_recover_cycle(
                        client, "mapping", "run-stopped", workdir, remote, truth, {"note.txt": digest},
                    )
                    self.assertEqual(evidence["recover_flags"], not missing_flag)
                    self.assertEqual(evidence["exact_truth_hashes"], not extra_file)
                    self.assertEqual(evidence["passed"], not missing_flag and not extra_file)


if __name__ == "__main__":
    unittest.main()
