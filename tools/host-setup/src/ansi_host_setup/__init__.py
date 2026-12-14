"""Host-only provisioning. Independent of the transport SDK and any particular UI."""

import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tempfile
from dataclasses import dataclass
from pathlib import Path


def _check(ok, message):
    if not ok:
        raise ValueError(message)


def command(*args, error, raw=False, **kwargs):
    try:
        proc = subprocess.run(
            args,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            timeout=60,
            check=True,
            **kwargs,
        )
        return proc.stdout.strip() if raw else json.loads(proc.stdout)
    except (OSError, ValueError, subprocess.SubprocessError):
        raise ValueError(error) from None


def version(expected, run=command):
    error = f"install the paired ansi v{expected} release"
    _check(
        run("ansi", "--version", raw=True, error=error) == f"ansi {expected}".encode(),
        error,
    )


def runtime(expected, run=command):
    version(expected, run)
    _check(
        all(shutil.which(name) for name in ("ansi-runtime", "ansi-shell-guest")),
        f"Install ansi-runtime and ansi-shell-guest alongside ansi v{expected}.",
    )


def ensure_runtime(expected, *, verify, install, confirm, destination):
    """Use the caller's pinned installer and verify the actual executable after install."""
    try:
        verify()
    except ValueError:
        if not confirm(
            f"Install ansi {expected}, runtime and guest privately in {destination}?"
        ):
            return False
        binary = install()
        os.environ["PATH"] = str(binary.parent) + os.pathsep + os.environ["PATH"]
        verify()
    return True


def vfkit():
    if "ANSI_VFKIT" in os.environ:
        path = os.environ["ANSI_VFKIT"]
        _check(os.path.isfile(path) and os.access(path, os.X_OK), "Check ANSI_VFKIT.")
        return os.path.realpath(path)
    return shutil.which("vfkit") or shutil.which("/opt/homebrew/bin/vfkit")


def virtualization(run=command):
    """Inspect an existing vfkit or QEMU/KVM host without making changes."""
    if sys.platform == "darwin":
        _check(
            os.uname().machine in ("arm64", "aarch64")
            and int(platform.mac_ver()[0].split(".")[0] or 0) >= 13,
            "Use macOS 13 or later on Apple Silicon.",
        )
        _check(vfkit(), "Install vfkit with 'brew install vfkit'.")
        error = (
            "Hardware virtualization is unavailable. Run setup directly on your Mac."
        )
        _check(
            run("/usr/sbin/sysctl", "-n", "kern.hv_support", raw=True, error=error)
            == b"1",
            error,
        )
        return
    _check(
        sys.platform == "linux" and os.uname().machine in ("x86_64", "aarch64"),
        "Use a native Linux or Apple Silicon host.",
    )
    import fcntl

    package = "qemu-system-x86" if os.uname().machine == "x86_64" else "qemu-system-arm"
    _check(shutil.which("qemu-system-" + os.uname().machine), f"install {package}")
    try:
        with open("/dev/kvm", "rb+", buffering=0) as device:
            _check(fcntl.ioctl(device, 0xAE00) == 12, "unsupported KVM API version")
    except OSError:
        raise ValueError(
            "cannot use /dev/kvm. Check virtualization and the kvm group."
        ) from None


@dataclass(frozen=True)
class Action:
    label: str
    commands: tuple[tuple[str, ...], ...]

    def apply(self, confirm):
        if not confirm(self.label):
            return False
        for argv in self.commands:
            _check(
                subprocess.run(list(argv), check=False).returncode == 0,
                f"Could not run {argv[0]}. Check permissions and retry.",
            )
        return True


def vm_plan():
    """Only propose supported repairs. The caller decides when to apply and recheck."""
    if sys.platform == "darwin":
        brew = shutil.which("brew") or shutil.which("/opt/homebrew/bin/brew")
        if not vfkit() and brew:
            yield Action(
                "Install vfkit with Homebrew for ansi's microVM?",
                ((brew, "install", "vfkit"),),
            )
        return
    device = Path("/dev/kvm")
    if (
        sys.platform != "linux"
        or not device.is_char_device()
        or not shutil.which("sudo")
    ):
        return
    arch = os.uname().machine
    package = {"x86_64": "qemu-system-x86", "aarch64": "qemu-system-arm"}.get(arch)
    if not package:
        return
    if not shutil.which("qemu-system-" + arch) and shutil.which("apt-get"):
        yield Action(
            f"Install {package} with sudo apt-get for the microVM?",
            (
                ("sudo", "apt-get", "update"),
                ("sudo", "apt-get", "install", "--no-install-recommends", package),
            ),
        )
    if not os.access(device, os.R_OK | os.W_OK):
        import grp
        import pwd

        user = pwd.getpwuid(os.getuid()).pw_name
        group = grp.getgrgid(device.stat().st_gid)
        if group.gr_name == "kvm" and group.gr_gid not in os.getgrouplist(
            user, os.getgid()
        ):
            yield Action(
                f"Give {user} access to /dev/kvm with sudo usermod -aG kvm?",
                (("sudo", "usermod", "-aG", "kvm", user),),
            )


def needs_kvm_group():
    """True if access was granted but this login still has its old group list."""
    if (
        sys.platform != "linux"
        or not Path("/dev/kvm").is_char_device()
        or os.access("/dev/kvm", os.R_OK | os.W_OK)
    ):
        return False
    import grp
    import pwd

    group = grp.getgrgid(os.stat("/dev/kvm").st_gid)
    user = pwd.getpwuid(os.getuid()).pw_name
    return (
        group.gr_name == "kvm"
        and group.gr_gid in os.getgrouplist(user, os.getgid())
        and group.gr_gid not in [os.getgid(), *os.getgroups()]
    )


def new_profile(provider, name, run=command):
    """Generate an environment-backed profile in isolation with the installed CLI."""
    _check(re.fullmatch(r"[a-z][a-z0-9-]*", provider), "Invalid provider.")
    variable = provider.upper().replace("-", "_") + "_API_KEY"
    with tempfile.TemporaryDirectory() as home:
        run(
            "ansi",
            "init",
            "--name=setup",
            f"--provider={provider}",
            f"--model={name}",
            f"--api-key-env={variable}",
            "--no-verify",
            env={"HOME": home, "PATH": os.environ["PATH"]},
            cwd=home,
            raw=True,
            error="Could not initialize the model. Check the provider and model ID.",
        )
        return variable, (Path(home) / ".ansi/models.toml").read_text()


def model(probe=False, run=command):
    profiles = run(
        "ansi", "models", "--json", error="cannot read ansi model configuration"
    )
    defaults = [m for m in profiles if m["default"]]
    _check(len(defaults) == 1, "configure one default model in ~/.ansi/models.toml")
    default = defaults[0]
    _check(default["auth"]["ready"], "default model credentials unavailable to runtime")
    if probe:
        check = run(
            "ansi",
            "models",
            "doctor",
            "--json",
            default["name"],
            error="default model probe failed or timed out",
        )
        _check(
            check["ok"], "default model probe failed. Check URL, credentials and quota."
        )
    return default.get("name")
