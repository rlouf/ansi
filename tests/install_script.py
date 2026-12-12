"""Exercise install.sh argument parsing, platform checks, and shell setup."""
import hashlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "install.sh"


class InstallScriptTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.home = self.root / "home"
        self.home.mkdir()
        self.zdotdir = self.root / "zdotdir"
        self.zdotdir.mkdir()
        self.install_root = self.root / "install"
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "ansi.log"

        self.write_uname("Darwin", "arm64")

        self.tag = "v0.1.0"
        self.archive_name = "ansi-0.1.0-aarch64-apple-darwin.tar.gz"
        self.archive = self.root / self.archive_name
        self.build_release_archive(self.archive)
        self.sha256 = hashlib.sha256(self.archive.read_bytes()).hexdigest()

        curl = self.bin / "curl"
        curl.write_text(
            """#!/bin/sh
set -eu
out=
write_out=
url=
while [ "$#" -gt 0 ]; do
    case $1 in
        -o) out=$2; shift 2 ;;
        -w) write_out=$2; shift 2 ;;
        --proto|--proto-redir) shift 2 ;;
        -*) shift ;;
        *) url=$1; shift ;;
    esac
done
case $url in
    */latest)
        if [ -n "$write_out" ]; then
            printf '%s' "https://github.com/rlouf/ansi/releases/tag/${FIXTURE_TAG}"
        fi
        ;;
    */"${FIXTURE_ARCHIVE_NAME}".sha256)
        printf '%s  %s\\n' "$FIXTURE_SHA256" "$FIXTURE_ARCHIVE_NAME" > "$out"
        ;;
    */"${FIXTURE_ARCHIVE_NAME}")
        cp "$FIXTURE_ARCHIVE" "$out"
        ;;
    *)
        printf 'unexpected curl url: %s\\n' "$url" >&2
        exit 1
        ;;
esac
"""
        )
        curl.chmod(0o755)

        zsh_path = shutil.which("zsh")
        if zsh_path:
            self.zsh = zsh_path
        else:
            stub_zsh = self.bin / "zsh"
            stub_zsh.write_text(
                """#!/bin/sh
set -eu
if [ "${1:-}" = -f ] && [ "${2:-}" = -n ]; then
    exec /bin/sh -n "$3"
fi
exit 0
"""
            )
            stub_zsh.chmod(0o755)
            self.zsh = str(stub_zsh)

        self.env = {
            "PATH": f"{self.bin}:/usr/bin:/bin",
            "HOME": str(self.home),
            "ZDOTDIR": str(self.zdotdir),
            "ANSI_INSTALL_ROOT": str(self.install_root),
            "FIXTURE_TAG": self.tag,
            "FIXTURE_ARCHIVE": str(self.archive),
            "FIXTURE_ARCHIVE_NAME": self.archive_name,
            "FIXTURE_SHA256": self.sha256,
            "FIXTURE_LOG": str(self.log),
        }

    def write_uname(self, system, machine):
        uname = self.bin / "uname"
        uname.write_text(
            f"""#!/bin/sh
case "$1" in
    -s) printf '%s\\n' '{system}' ;;
    -m) printf '%s\\n' '{machine}' ;;
    *) exit 1 ;;
esac
"""
        )
        uname.chmod(0o755)

    def build_release_archive(self, destination):
        fake_ansi = b"""#!/bin/sh
set -eu
printf '%s\\n' "$*" >> "$FIXTURE_LOG"
case ${1:-} in
    --version)
        printf 'ansi 0.1.0\\n'
        ;;
    completions)
        printf '#compdef ansi\\n_ansi() { :; }\\n'
        ;;
    runtime)
        if [ "${2:-}" = restart ]; then
            exit 0
        fi
        exit 1
        ;;
    *)
        exit 1
        ;;
esac
"""
        fake_companion = b"#!/bin/sh\nexit 0\n"
        with tarfile.open(destination, "w:gz") as archive:
            for name, content in (
                ("ansi", fake_ansi),
                ("ansi-runtime", fake_companion),
                ("ansi-acp", fake_companion),
                ("ansi-shell-guest", fake_companion),
            ):
                info = tarfile.TarInfo(name)
                info.size = len(content)
                info.mode = 0o755
                archive.addfile(info, io.BytesIO(content))

    def run_installer(self, *args, **env_overrides):
        env = dict(self.env)
        for key, value in env_overrides.items():
            if value is None:
                env.pop(key, None)
            else:
                env[key] = value
        return subprocess.run(
            ["/bin/sh", str(SCRIPT), *args],
            env=env,
            capture_output=True,
            text=True,
        )

    @unittest.skipUnless(shutil.which("pwsh"), "requires PowerShell")
    def test_wsl_installer(self):
        self.write_uname("Linux", "x86_64")
        self.env.update(
            LOCALAPPDATA=str(self.root / "Local AppData"),
            WSL_DISTRO_NAME="Ubuntu Test",
            FIXTURE_ARCHIVE_NAME="ansi-0.1.0-x86_64-unknown-linux-gnu.tar.gz",
            FIXTURE_TAG="unexpected-latest",
        )
        for name in ("install.sh", "install.ps1"):
            shutil.copy(SCRIPT.parent / name, self.root)
        (self.root / "VERSION").write_text(self.tag + "\n")
        probe = self.root / "scripts/check-wsl.sh"
        probe.parent.mkdir()
        original = (SCRIPT.parent / "scripts/check-wsl.sh").read_text()
        # Exercise the actual scripts without requiring Windows or virtualization.
        for command, body in {
            "id": "echo 1000",
            "qemu-system-x86_64": 'read cmd && test "$cmd" = quit && test "$4" = kvm && test "$KVM" = yes',
            "wsl.exe": """
if [ "$1" = --distribution ]; then
    test "$2" = "$WSL_DISTRO_NAME"
    shift 2
fi
test "$1" = --exec
shift
exec "$@"
""",
        }.items():
            path = self.bin / command
            path.write_text("#!/bin/sh\nset -eu\n" + body + "\n")
            path.chmod(0o755)

        def run(*args, kvm="yes"):
            return subprocess.run(
                [shutil.which("pwsh"), "-NoProfile", "-File", self.root / "install.ps1", *args],
                env=dict(self.env, KVM=kvm), capture_output=True, text=True,
            )

        launcher = self.root / "Local AppData/ansi/bin/ansi.cmd"
        probe.write_text(original.replace("/dev/kvm", "/dev/missing-kvm"))
        self.assertIn("Missing", run().stderr)
        probe.write_text(original.replace("/dev/kvm", "/dev/null"))
        self.assertIn("could not create", run(kvm="no").stderr)
        check = run("-CheckOnly")
        self.assertEqual(check.returncode, 0, check.stderr)
        self.assertFalse(launcher.exists())
        self.assertFalse(self.log.exists())

        self.env["FIXTURE_SHA256"] = "0" * 64
        self.assertIn("checksum mismatch", run().stderr)
        self.assertFalse(launcher.exists())
        self.env["FIXTURE_SHA256"] = self.sha256
        result = run("-Distribution", "Ubuntu Test")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn('runtime restart', self.log.read_text())
        self.assertIn(f'--distribution "Ubuntu Test" --exec "{self.home}/.local/bin/ansi" %*',
                      launcher.read_text())

    def test_posix_syntax(self):
        result = subprocess.run(
            ["/bin/sh", "-n", str(SCRIPT)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_unknown_flags_fail_with_usage(self):
        for args in (("--unknown",), ("--source", "--bogus"), ("--no-shell-init", "extra")):
            with self.subTest(args=args):
                result = self.run_installer(*args, SHELL="/bin/bash")
                self.assertEqual(result.returncode, 1)
                self.assertIn(
                    "Usage: install.sh [--source] [--no-shell-init]",
                    result.stderr,
                )

    def test_intel_macos_rejected(self):
        self.write_uname("Darwin", "x86_64")
        result = self.run_installer(SHELL="/bin/bash")
        self.assertEqual(result.returncode, 1)
        self.assertIn("Apple Silicon macOS (arm64)", result.stderr)
        self.assertIn("Linux (x86_64 and aarch64 with glibc)", result.stderr)
        self.assertIn("--source", result.stderr)

    def test_release_install_linux_x86_64_and_aarch64(self):
        for machine, target in (
            ("x86_64", "x86_64-unknown-linux-gnu"),
            ("aarch64", "aarch64-unknown-linux-gnu"),
            ("arm64", "aarch64-unknown-linux-gnu"),
        ):
            with self.subTest(machine=machine, target=target):
                self.write_uname("Linux", machine)
                archive_name = f"ansi-0.1.0-{target}.tar.gz"
                archive_path = self.root / archive_name
                self.build_release_archive(archive_path)
                sha256 = hashlib.sha256(archive_path.read_bytes()).hexdigest()
                install_root = self.root / f"install-{machine}"
                log_path = self.root / f"ansi-{machine}.log"

                result = self.run_installer(
                    SHELL="/bin/bash",
                    ANSI_INSTALL_ROOT=str(install_root),
                    FIXTURE_ARCHIVE=str(archive_path),
                    FIXTURE_ARCHIVE_NAME=archive_name,
                    FIXTURE_SHA256=sha256,
                    FIXTURE_LOG=str(log_path),
                )
                self.assertEqual(result.returncode, 0, result.stderr)
                for name in ("ansi", "ansi-runtime", "ansi-acp"):
                    self.assertTrue(os.access(install_root / "bin" / name, os.X_OK))
                self.assertTrue((install_root / "bin" / "ansi-shell-guest").is_file())
                self.assertEqual(
                    log_path.read_text().splitlines(), ["--version", "runtime restart"]
                )

    def test_release_install_under_bash(self):
        stale_host_shell = self.install_root / "bin" / "ansi-shell"
        stale_host_shell.parent.mkdir(parents=True, exist_ok=True)
        stale_host_shell.write_text("#!/bin/sh\nexit 0\n")
        stale_host_shell.chmod(0o755)

        result = self.run_installer(SHELL="/bin/bash")
        self.assertEqual(result.returncode, 0, result.stderr)

        installed_ansi = self.install_root / "bin" / "ansi"
        self.assertTrue(installed_ansi.is_file())
        self.assertTrue(os.access(installed_ansi, os.X_OK))
        self.assertTrue((self.install_root / "bin" / "ansi-shell-guest").is_file())
        self.assertFalse(stale_host_shell.exists())

        self.assertFalse((self.zdotdir / ".zshrc").exists())
        self.assertFalse((self.home / ".zshrc").exists())

        self.assertIn(str(installed_ansi), result.stdout)
        self.assertIn(str(self.install_root / "bin"), result.stdout)
        self.assertIn("ansi completions bash", result.stdout)
        self.assertEqual(
            self.log.read_text().splitlines(), ["--version", "runtime restart"]
        )

    def test_release_install_under_fish(self):
        result = self.run_installer(SHELL="/usr/bin/fish")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse((self.zdotdir / ".zshrc").exists())
        self.assertIn("ansi completions fish", result.stdout)
        self.assertEqual(
            self.log.read_text().splitlines(), ["--version", "runtime restart"]
        )

    def test_release_install_no_shell_init_under_zsh(self):
        result = self.run_installer("--no-shell-init", SHELL=self.zsh)
        self.assertEqual(result.returncode, 0, result.stderr)

        installed_ansi = self.install_root / "bin" / "ansi"
        self.assertTrue(installed_ansi.is_file())
        self.assertFalse((self.zdotdir / ".zshrc").exists())
        self.assertIn(str(installed_ansi), result.stdout)
        self.assertIn("ansi completions zsh", result.stdout)
        self.assertEqual(
            self.log.read_text().splitlines(), ["--version", "runtime restart"]
        )

        # Pre-existing .zshrc is left completely untouched.
        zshrc = self.zdotdir / ".zshrc"
        original = "# existing zsh config\nexport TEST_KEEP=1\n"
        zshrc.write_text(original)
        second = self.run_installer("--no-shell-init", SHELL=self.zsh)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(zshrc.read_text(), original)

    def test_release_install_under_zsh_is_idempotent(self):
        zshrc = self.zdotdir / ".zshrc"
        existing = "# existing zsh config\nexport EXISTING_VAR=1\n"
        zshrc.write_text(existing)

        first = self.run_installer(SHELL=self.zsh)
        self.assertEqual(first.returncode, 0, first.stderr)
        first_contents = zshrc.read_text()

        self.assertIn(existing, first_contents)
        self.assertEqual(first_contents.count("# >>> ansi shell integration >>>"), 1)
        self.assertEqual(first_contents.count("# <<< ansi shell integration <<<"), 1)
        self.assertIn("completions zsh", first_contents)
        self.assertEqual(
            self.log.read_text().splitlines(), ["completions zsh", "runtime restart"]
        )

        second = self.run_installer(SHELL=self.zsh)
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(zshrc.read_text(), first_contents)
        self.assertEqual(
            self.log.read_text().splitlines(),
            [
                "completions zsh",
                "runtime restart",
                "completions zsh",
                "runtime restart",
            ],
        )

    def test_source_and_no_shell_init_order_independent(self):
        # Verify both flag orders are accepted and enter --source mode (failing on missing cargo, not Usage).
        for args in (("--source", "--no-shell-init"), ("--no-shell-init", "--source")):
            with self.subTest(args=args):
                result = self.run_installer(*args, SHELL="/bin/bash", PATH=f"{self.bin}:/usr/bin:/bin")
                self.assertEqual(result.returncode, 1)
                self.assertNotIn("Usage:", result.stderr)
                self.assertIn("Cargo is required for --source.", result.stderr)

    def test_source_install_installs_ansi(self):
        cargo_log = self.root / "cargo.log"
        rustc = self.bin / "rustc"
        rustc.write_text("#!/bin/sh\nprintf 'rustc 1.91.0 (000000000 2025-01-01)\\n'\n")
        rustc.chmod(0o755)

        cargo = self.bin / "cargo"
        cargo.write_text(
            """#!/bin/sh
set -eu
printf '%s\\n' "$*" >> "$FIXTURE_CARGO_LOG"
bin_name=
root_dir=
while [ "$#" -gt 0 ]; do
    case $1 in
        --bin) bin_name=$2; shift 2 ;;
        --root) root_dir=$2; shift 2 ;;
        *) shift ;;
    esac
done
mkdir -p "$root_dir/bin"
if [ "$bin_name" = ansi ]; then
    cat > "$root_dir/bin/ansi" <<'EOF'
#!/bin/sh
set -eu
printf '%s\n' "$*" >> "$FIXTURE_LOG"
case ${1:-} in
    --version) printf 'ansi 0.1.0\n' ;;
    runtime) [ "${2:-}" = restart ] && exit 0 || exit 1 ;;
    *) exit 1 ;;
esac
EOF
else
    printf '#!/bin/sh\\nexit 0\\n' > "$root_dir/bin/$bin_name"
fi
chmod 755 "$root_dir/bin/$bin_name"
"""
        )
        cargo.chmod(0o755)

        source_root = self.root / "cargo-root"
        result = self.run_installer(
            "--no-shell-init",
            "--source",
            SHELL=self.zsh,
            CARGO_INSTALL_ROOT=str(source_root),
            FIXTURE_CARGO_LOG=str(cargo_log),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((source_root / "bin" / "ansi").is_file())
        self.assertFalse((self.zdotdir / ".zshrc").exists())

        invocations = cargo_log.read_text().splitlines()
        self.assertEqual(len(invocations), 3)
        self.assertIn("--bin ansi-runtime ", invocations[1])
        self.assertNotIn("--no-default-features", invocations[1])
        self.assertIn("--bin ansi-acp ", invocations[2])
        self.assertIn("--bin ansi ", invocations[0])
        self.assertEqual(
            self.log.read_text().splitlines(), ["--version", "runtime restart"]
        )


if __name__ == "__main__":
    unittest.main()
