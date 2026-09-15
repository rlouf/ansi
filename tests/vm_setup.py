"""Exercise first-run VM preparation with local image and controller fixtures."""
import hashlib
import io
import os
import shutil
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "src/cli/vm_setup.sh"


class SetupTests(unittest.TestCase):
    platform = "Darwin"
    machine = "arm64"
    prepared = "debian-13.tools-v1.raw"

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.cache = self.root / "cache"
        self.cache.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        uname = self.bin / "uname"
        uname.write_text(f"#!/bin/sh\ncase \"$1\" in -s) echo {self.platform} ;; -m) echo {self.machine} ;; esac\n")
        uname.chmod(0o700)
        checksum = self.bin / "sha512sum"
        checker = shutil.which("sha512sum")
        command = f'exec "{checker}" "$@"' if checker else 'exec /usr/bin/shasum -a 512 "$@"'
        checksum.write_text(f"#!/bin/sh\n{command}\n")
        checksum.chmod(0o700)
        self.archive = self.root / "fixture.tar.xz"
        with tarfile.open(self.archive, "w:xz") as archive:
            entry = tarfile.TarInfo("disk.raw")
            entry.size = 4
            archive.addfile(entry, io.BytesIO(b"disk"))
        self.checksum = hashlib.sha512(self.archive.read_bytes()).hexdigest()
        self.controller = self.bin / "controller"
        self.controller.write_text('''#!/bin/sh
set -eu
printf 'prepare\n' >> "$FIXTURE_LOG"
[ "${FAIL_PREPARE:-0}" = 0 ] || exit 1
[ "$1" = prepare-image ]
[ "$(cat "$2")" = disk ]
printf prepared > "$3"
''')
        self.controller.chmod(0o700)
        curl = self.bin / "curl"
        curl.write_text('''#!/bin/sh
set -eu
printf 'download\n' >> "$FIXTURE_LOG"
for arg do
    case "$arg" in
        https://*/SHA512SUMS) sums=1 ;;
        https://*/debian-13-generic-*.tar.xz) sums=0 ;;
    esac
    output=$arg
done
if [ "$sums" = 1 ]; then
    printf '%s  debian-13-generic-arm64.tar.xz\n%s  debian-13-generic-amd64.tar.xz\n' "$FIXTURE_CHECKSUM" "$FIXTURE_CHECKSUM" > "$output"
else
    cp "$FIXTURE_ARCHIVE" "$output"
fi
''')
        curl.chmod(0o700)
        self.env = dict(os.environ, PATH=f"{self.bin}:/usr/bin:/bin",
                        ANSI_SHELL_CONTROLLER=str(self.controller),
                        MINIMAL_VM_EXECUTOR=str(self.controller),
                        FIXTURE_LOG=str(self.root / "log"),
                        FIXTURE_ARCHIVE=str(self.archive),
                        FIXTURE_CHECKSUM=self.checksum)
        self.env.pop("MINIMAL_VM_IMAGE", None)

    def run_setup(self, **overrides):
        return subprocess.run(["/bin/bash", str(SCRIPT), str(self.cache),
                               str(self.bin), str(self.root / "no-source"),
                               str(self.root / "config")],
                              env=dict(self.env, **overrides), capture_output=True, text=True)

    def test_prepares_once_and_reuses_cache(self):
        first = self.run_setup()
        self.assertEqual(first.returncode, 0, first.stderr)
        self.assertEqual((self.cache / self.prepared).read_text(), "prepared")
        self.assertEqual((self.root / "log").read_text(), "download\ndownload\nprepare\n")
        second = self.run_setup()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual((self.root / "log").read_text(), "download\ndownload\nprepare\n")
        self.assertEqual(len((self.root / "config").read_text().splitlines()), 3)
        self.assertEqual(list(self.cache.glob("setup.*")), [])

    def test_legacy_image_reuse_is_platform_specific(self):
        original = self.cache / "debian-13.prepared.raw"
        original.write_text("disk")
        result = self.run_setup()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((self.root / "log").read_text(), "prepare\n" if self.platform == "Darwin" else "download\ndownload\nprepare\n")
        self.assertEqual(original.read_text(), "disk")
        self.assertEqual((self.cache / self.prepared).read_text(), "prepared")

    def test_bad_checksum_never_prepares(self):
        result = self.run_setup(FIXTURE_CHECKSUM="0" * 128)
        self.assertNotEqual(result.returncode, 0)
        self.assertNotIn("prepare", (self.root / "log").read_text())
        self.assertFalse((self.cache / self.prepared).exists())
        self.assertEqual(list(self.cache.glob("setup.*")), [])

    def test_failed_preparation_can_be_retried(self):
        first = self.run_setup(FAIL_PREPARE="1")
        self.assertNotEqual(first.returncode, 0)
        self.assertFalse((self.cache / self.prepared).exists())
        second = self.run_setup()
        self.assertEqual(second.returncode, 0, second.stderr)

    def test_missing_explicit_image_fails_without_download(self):
        result = self.run_setup(MINIMAL_VM_IMAGE=str(self.root / "missing.raw"))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "log").exists())


class LinuxSetupTests(SetupTests):
    platform = "Linux"
    machine = "x86_64"
    prepared = "debian-13.qemu-tools-v1.raw"


class LinuxArmSetupTests(LinuxSetupTests):
    machine = "aarch64"


if __name__ == "__main__":
    unittest.main()
