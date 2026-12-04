# shellcheck shell=bash
set -euo pipefail
umask 077
cache=$1
binary_directory=$2
source_directory=$3
configuration=$4
export PATH="$HOME/.cargo/bin:/opt/homebrew/bin:$PATH"

progress() { printf 'ansi · %s\n' "$*" >&2; }
fail() { progress "$*"; exit 1; }
install_formula() {
    command -v brew >/dev/null || fail "Install Homebrew first: https://brew.sh"
    progress "installing $1"
    brew install "$1" >&2
}

platform=$(uname -s)
case "$platform:$(uname -m)" in
    Darwin:arm64) microvm_arch=aarch64; target=aarch64-unknown-linux-musl ;;
    Linux:x86_64) microvm_arch=x86_64; target=x86_64-unknown-linux-musl ;;
    Linux:aarch64) microvm_arch=aarch64; target=aarch64-unknown-linux-musl ;;
    *) fail 'VM mode supports Apple Silicon macOS and x86_64/aarch64 Linux' ;;
esac

if [ -z "${ANSI_SHELL_CONTROLLER:-}" ]; then
    if [ "$platform" = Darwin ]; then
        if [ -n "${ANSI_VFKIT:-}" ]; then
            if [ ! -f "$ANSI_VFKIT" ] || [ ! -x "$ANSI_VFKIT" ]; then
                fail "ANSI_VFKIT is not an executable file: $ANSI_VFKIT"
            fi
        elif ! command -v vfkit >/dev/null; then
            install_formula vfkit
        fi
    else
        command -v "qemu-system-$(uname -m)" >/dev/null || fail 'Install QEMU (qemu-system-x86 or qemu-system-arm) first'
        if [ ! -r /dev/kvm ] || [ ! -w /dev/kvm ]; then
            fail 'KVM access is required; enable virtualization and grant your user access to /dev/kvm'
        fi
    fi
fi

controller=${ANSI_SHELL_CONTROLLER:-$binary_directory/ansi-shell}
executor=${MINIMAL_VM_EXECUTOR:-$binary_directory/ansi-shell-guest}
if [ -f "$source_directory/crates/shell/Cargo.toml" ]; then
    if [ -z "${ANSI_SHELL_CONTROLLER:-}" ]; then
        progress 'checking VM controller build'
        cargo build --manifest-path "$source_directory/Cargo.toml" --target-dir "$source_directory/target" -p ansi-shell >&2
        controller=$source_directory/target/debug/ansi-shell
    fi
    if [ -z "${MINIMAL_VM_EXECUTOR:-}" ]; then
        rustup target add "$target" >&2
        progress 'checking Linux executor build'
        if [ "$platform" = Darwin ]; then
            command -v zig >/dev/null || install_formula zig
            if ! command -v cargo-zigbuild >/dev/null; then
                progress 'installing the Linux cross compiler'
                cargo install --locked cargo-zigbuild >&2
            fi
            cargo zigbuild --manifest-path "$source_directory/Cargo.toml" --target-dir "$source_directory/target" -p ansi-shell --release --target "$target" >&2
        else
            cargo rustc --manifest-path "$source_directory/Cargo.toml" --target-dir "$source_directory/target" -p ansi-shell --release --target "$target" -- -C linker=rust-lld >&2
        fi
        executor=$source_directory/target/$target/release/ansi-shell
    fi
fi
[ -x "$controller" ] || fail "VM controller missing beside ANSI; reinstall an ANSI build that includes VM support"
[ -x "$executor" ] || fail "Linux executor missing beside ANSI; reinstall an ANSI build that includes VM support"

bundle_dir=$cache/microvm-v4
kernel=${MINIMAL_VM_KERNEL:-$bundle_dir/vmlinuz}
initrd=${MINIMAL_VM_INITRD:-$bundle_dir/initramfs.cpio.gz}

if [ -n "${MINIMAL_VM_KERNEL:-}" ] || [ -n "${MINIMAL_VM_INITRD:-}" ]; then
    [ -f "$kernel" ] || fail "VM kernel does not exist: $kernel"
    [ -f "$initrd" ] || fail "VM initrd does not exist: $initrd"
elif [ ! -f "$kernel" ] || [ ! -f "$initrd" ]; then
    temporary=$(mktemp -d "$cache/setup.XXXXXX")
    trap 'rm -rf "$temporary"' EXIT
    base=${ANSI_MICROVM_URL:-https://github.com/rlouf/ansi/releases/latest/download}
    archive="ansi-microvm-${microvm_arch}.tar.gz"
    progress "downloading micro-VM kernel and initramfs (${microvm_arch}, first run only)"
    curl --fail --location --retry 3 "$base/$archive" -o "$temporary/$archive" >&2
    curl --fail --location --retry 3 "$base/$archive.sha256" -o "$temporary/$archive.sha256" >&2
    checksum=$(awk '{print $1; exit}' "$temporary/$archive.sha256")
    [ "${#checksum}" = 64 ] || fail 'micro-VM release did not provide a valid SHA-256 checksum'
    progress 'verifying and unpacking micro-VM boot bundle'
    if [ "$platform" = Darwin ]; then
        (cd "$temporary" || exit 1; printf '%s  %s\n' "$checksum" "$archive" | shasum -a 256 -c -) >&2
    else
        (cd "$temporary" || exit 1; printf '%s  %s\n' "$checksum" "$archive" | sha256sum -c -) >&2
    fi
    mkdir -p "$temporary/out" "$bundle_dir"
    tar -xzf "$temporary/$archive" -C "$temporary/out" vmlinuz initramfs.cpio.gz
    mv "$temporary/out/vmlinuz" "$kernel"
    mv "$temporary/out/initramfs.cpio.gz" "$initrd"
fi

printf '%s\n' "$controller" "$executor" "$kernel" "$initrd" > "$configuration"
