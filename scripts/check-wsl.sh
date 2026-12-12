#!/bin/sh
# Run as the same WSL user that will run ansi.
set -eu
fail() {
    echo "ansi WSL: $*" >&2
    exit 1
}

[ "$(id -u)" != 0 ] || fail 'Set a regular default WSL user. Do not run ansi as root.'
[ -c /dev/kvm ] || fail 'Missing /dev/kvm. Check WSL2, firmware virtualization and nestedVirtualization=true in .wslconfig, then run wsl --shutdown from Windows.'
[ -r /dev/kvm ] && [ -w /dev/kvm ] ||
    fail 'No read/write access to /dev/kvm. Check its group. For group kvm, run sudo usermod -aG kvm "$USER" and restart WSL.'

case $(uname -m) in
    x86_64) qemu='qemu-system-x86_64'; machine=q35; package='qemu-system-x86' ;;
    aarch64) qemu='qemu-system-aarch64'; machine=virt; package='qemu-system-arm' ;;
    *) fail 'Unsupported Linux architecture.' ;;
esac
for tool in curl tar sha256sum timeout "$qemu"; do
    command -v "$tool" >/dev/null ||
        fail "Missing $tool. On Ubuntu run sudo apt install curl tar coreutils $package"
done

# Initialize the accelerator and vCPU without starting a guest or attaching a disk.
echo quit | timeout 15 "$qemu" -machine "$machine" -accel kvm -cpu host -S \
    -nodefaults -display none -nic none -monitor stdio >/dev/null ||
    fail 'QEMU could not create a KVM VM. Check nested virtualization and the QEMU error above.'
printf '%s\n' "$WSL_DISTRO_NAME" "$HOME"
