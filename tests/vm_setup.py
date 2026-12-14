"""Exercise first-run micro-VM boot bundle setup, checksum verification, and caching."""
import hashlib
import io
import os
import shutil
from pathlib import Path
import subprocess
import tarfile
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "crates/frontend/src/vm_setup.sh"
BOOT = Path(__file__).resolve().parents[1] / "scripts/build_microvm_boot.sh"


class GuestTests(unittest.TestCase):
    def test_linux_executor_shares_one_full_duplex_port(self):
        # A virtio port rejects a second open. A regular file lets us check
        # the same redirection by observing the shared read/write offset.
        launch = next(line.strip() for line in BOOT.read_text().splitlines()
                      if line.strip().startswith("EXECUTOR=") and "--guest-stdio" in line)
        with tempfile.TemporaryDirectory() as directory:
            port = Path(directory) / "port"
            port.write_text("ping\n")
            executor = Path(directory) / "executor"
            executor.write_text('#!/bin/sh\nread -r request && echo "reply $request"\n')
            executor.chmod(0o700)
            launch = launch.replace("/dev/virtio-ports/ansi-executor", "port")
            launch = launch.replace("/run/agent-runtime/executor", "./executor")
            subprocess.run(["sh", "-ec", launch + '\nsh -c "$EXECUTOR"'], cwd=directory, check=True)
            self.assertEqual(port.read_text(), "ping\nreply ping\n")


class SetupTests(unittest.TestCase):
    platform = "Darwin"
    machine = "arm64"
    microvm_arch = "aarch64"

    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.cache = self.root / "cache"
        self.cache.mkdir()
        self.bin = self.root / "bin"
        self.bin.mkdir()
        uname = self.bin / "uname"
        uname.write_text(
            f"#!/bin/sh\ncase \"$1\" in -s) echo {self.platform} ;; -m) echo {self.machine} ;; esac\n"
        )
        uname.chmod(0o700)
        checksum = self.bin / "sha256sum"
        checker = shutil.which("sha256sum")
        command = f'exec "{checker}" "$@"' if checker else 'exec /usr/bin/shasum -a 256 "$@"'
        checksum.write_text(f"#!/bin/sh\n{command}\n")
        checksum.chmod(0o700)

        self.archive = self.root / f"ansi-microvm-{self.microvm_arch}.tar.gz"
        with tarfile.open(self.archive, "w:gz") as archive:
            for name, payload in [("vmlinuz", b"kernel"), ("initramfs.cpio.gz", b"initrd")]:
                entry = tarfile.TarInfo(name)
                entry.size = len(payload)
                archive.addfile(entry, io.BytesIO(payload))
        self.checksum = hashlib.sha256(self.archive.read_bytes()).hexdigest()

        self.controller = self.bin / "controller"
        self.controller.write_text("#!/bin/sh\nexit 0\n")
        self.controller.chmod(0o700)

        curl = self.bin / "curl"
        curl.write_text(
            '''#!/bin/sh
set -eu
printf 'download\n' >> "$FIXTURE_LOG"
sums=0
for arg do
    case "$arg" in
        *.sha256) sums=1 ;;
        *.tar.gz) sums=0 ;;
    esac
    output=$arg
done
if [ "$sums" = 1 ]; then
    printf '%s  %s\n' "$FIXTURE_CHECKSUM" "$FIXTURE_ARCHIVE_NAME" > "$output"
else
    cp "$FIXTURE_ARCHIVE" "$output"
fi
'''
        )
        curl.chmod(0o700)

        self.env = dict(
            os.environ,
            PATH=f"{self.bin}:/usr/bin:/bin",
            ANSI_SHELL_CONTROLLER=str(self.controller),
            MINIMAL_VM_EXECUTOR=str(self.controller),
            FIXTURE_LOG=str(self.root / "log"),
            FIXTURE_ARCHIVE=str(self.archive),
            FIXTURE_ARCHIVE_NAME=self.archive.name,
            FIXTURE_CHECKSUM=self.checksum,
        )
        self.env.pop("MINIMAL_VM_KERNEL", None)
        self.env.pop("MINIMAL_VM_INITRD", None)
        self.env.pop("ANSI_VFKIT", None)

    def run_setup(self, unset=(), **overrides):
        env = dict(self.env, **overrides)
        for key in unset:
            env.pop(key, None)
        return subprocess.run(
            [
                "/bin/bash",
                str(SCRIPT),
                str(self.cache),
                str(self.bin),
                str(self.root / "no-source"),
                str(self.root / "config"),
            ],
            env=env,
            capture_output=True,
            text=True,
        )

    def test_downloads_once_and_reuses_cache(self):
        old = self.cache / "microvm-v5"
        old.mkdir()
        (old / "vmlinuz").write_text("old")
        (old / "initramfs.cpio.gz").write_text("old")
        first = self.run_setup()
        self.assertEqual(first.returncode, 0, first.stderr)
        bundle = self.cache / "microvm-v6"
        self.assertEqual((bundle / "vmlinuz").read_text(), "kernel")
        self.assertEqual((bundle / "initramfs.cpio.gz").read_text(), "initrd")
        self.assertEqual((self.root / "log").read_text(), "download\ndownload\n")
        second = self.run_setup()
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual((self.root / "log").read_text(), "download\ndownload\n")
        self.assertEqual(len((self.root / "config").read_text().splitlines()), 3)
        self.assertEqual(list(self.cache.glob("setup.*")), [])

    def test_darwin_vfkit_override_and_path_discovery(self):
        if self.platform != "Darwin":
            return
        brew = self.bin / "brew"
        brew.write_text("#!/bin/sh\necho brew-should-not-run >&2\nexit 99\n")
        brew.chmod(0o700)
        custom_vfkit = self.root / "custom-vfkit"
        custom_vfkit.write_text("#!/bin/sh\nexit 0\n")
        custom_vfkit.chmod(0o700)

        missing = self.run_setup(
            unset=("ANSI_SHELL_CONTROLLER",),
            ANSI_VFKIT=str(self.root / "missing-vfkit"),
        )
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("ANSI_VFKIT", missing.stderr)
        self.assertNotIn("brew-should-not-run", missing.stderr)
        self.assertFalse((self.root / "log").exists())

        valid = self.run_setup(
            unset=("ANSI_SHELL_CONTROLLER",),
            ANSI_VFKIT=str(custom_vfkit),
        )
        self.assertEqual(valid.returncode, 0, valid.stderr)
        self.assertNotIn("brew-should-not-run", valid.stderr)
        self.assertEqual((self.cache / "microvm-v6/vmlinuz").read_text(), "kernel")

    def test_bad_checksum_never_publishes(self):
        result = self.run_setup(FIXTURE_CHECKSUM="0" * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.cache / "microvm-v6/vmlinuz").exists())
        self.assertEqual(list(self.cache.glob("setup.*")), [])

    def test_missing_explicit_kernel_or_initrd_fails_without_download(self):
        result = self.run_setup(MINIMAL_VM_KERNEL=str(self.root / "missing-vmlinuz"))
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse((self.root / "log").exists())


class LinuxSetupTests(SetupTests):
    platform = "Linux"
    machine = "x86_64"
    microvm_arch = "x86_64"


class LinuxArmSetupTests(LinuxSetupTests):
    machine = "aarch64"
    microvm_arch = "aarch64"


if __name__ == "__main__":
    unittest.main()
