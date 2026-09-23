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
    Darwin:arm64) architecture=arm64; target=aarch64-unknown-linux-musl ;;
    Linux:x86_64) architecture=amd64; target=x86_64-unknown-linux-musl ;;
    Linux:aarch64) architecture=arm64; target=aarch64-unknown-linux-musl ;;
    *) fail 'VM mode supports Apple Silicon macOS and x86_64/aarch64 Linux' ;;
esac
if [ -z "${ANSI_SHELL_CONTROLLER:-}" ]; then
    if [ "$platform" = Darwin ]; then
        [ -x /opt/homebrew/bin/vfkit ] || install_formula vfkit
    else
        command -v "qemu-system-$(uname -m)" >/dev/null || fail 'Install QEMU (qemu-system-x86 or qemu-system-arm) first'
        command -v cloud-localds >/dev/null || fail 'Install cloud-image-utils (cloud-localds) first'
        [ -r /dev/kvm ] && [ -w /dev/kvm ] || fail 'KVM access is required; enable virtualization and grant your user access to /dev/kvm'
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
image_name=debian-13.tools-v1.raw
[ "$platform" = Darwin ] || image_name=debian-13.qemu-tools-v1.raw
image=${MINIMAL_VM_IMAGE:-$cache/$image_name}
if [ -n "${MINIMAL_VM_IMAGE:-}" ]; then
    [ -f "$image" ] || fail "VM image does not exist: $image"
elif [ ! -f "$image" ]; then
    temporary=$(mktemp -d "$cache/setup.XXXXXX")
    trap 'rm -rf "$temporary"' EXIT
    if [ "$platform" = Darwin ] && [ -f "$cache/debian-13.prepared.raw" ]; then
        progress 'updating the cached VM image with command-line tools'
        source_image=$cache/debian-13.prepared.raw
    else
        progress 'downloading the Debian VM image (first run only)'
        base=https://cloud.debian.org/images/cloud/trixie/latest
        archive=debian-13-generic-$architecture.tar.xz
        curl --fail --location --retry 3 "$base/$archive" -o "$temporary/$archive" >&2
        curl --fail --location --retry 3 "$base/SHA512SUMS" -o "$temporary/SHA512SUMS" >&2
        checksum=$(awk -v archive="$archive" '$2 == archive || $2 == "*" archive {print $1}' "$temporary/SHA512SUMS")
        [ "${#checksum}" = 128 ] || fail 'Debian did not provide the expected image checksum'
        progress 'verifying and unpacking the image'
        if [ "$platform" = Darwin ]; then
            (cd "$temporary"; printf '%s  %s\n' "$checksum" "$archive" | shasum -a 512 -c -) >&2
        else
            (cd "$temporary"; printf '%s  %s\n' "$checksum" "$archive" | sha512sum -c -) >&2
        fi
        tar -xJf "$temporary/$archive" -C "$temporary" disk.raw
        mv "$temporary/disk.raw" "$temporary/debian.raw"
        source_image=$temporary/debian.raw
    fi
    progress 'preparing the VM image (first run only)'
    "$controller" prepare-image "$source_image" "$image" >&2
fi
printf '%s\n' "$controller" "$executor" "$image" > "$configuration"
