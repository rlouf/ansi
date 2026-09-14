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

if [ -z "${ANSI_SHELL_CONTROLLER:-}" ] && [ ! -x /opt/homebrew/bin/vfkit ]; then
    install_formula vfkit
fi
controller=${ANSI_SHELL_CONTROLLER:-$binary_directory/minimal-nfs-workspace}
executor=${MINIMAL_VM_EXECUTOR:-$binary_directory/ansi-shell-guest}
if [ -f "$source_directory/crates/shell/Cargo.toml" ]; then
    if [ -z "${ANSI_SHELL_CONTROLLER:-}" ]; then
        progress 'checking VM controller build'
        cargo build --manifest-path "$source_directory/Cargo.toml" --target-dir "$source_directory/target" -p ansi-shell >&2
        controller=$source_directory/target/debug/minimal-nfs-workspace
    fi
    if [ -z "${MINIMAL_VM_EXECUTOR:-}" ]; then
        command -v zig >/dev/null || install_formula zig
        if ! command -v cargo-zigbuild >/dev/null; then
            progress 'installing the Linux cross compiler'
            cargo install --locked cargo-zigbuild >&2
        fi
        rustup target add aarch64-unknown-linux-musl >&2
        progress 'checking Linux executor build'
        cargo zigbuild --manifest-path "$source_directory/Cargo.toml" --target-dir "$source_directory/target" -p ansi-shell --release --target aarch64-unknown-linux-musl >&2
        executor=$source_directory/target/aarch64-unknown-linux-musl/release/minimal-nfs-workspace
    fi
fi
[ -x "$controller" ] || fail "VM controller missing beside ANSI; reinstall an ANSI build that includes VM support"
[ -x "$executor" ] || fail "Linux executor missing beside ANSI; reinstall an ANSI build that includes VM support"
image=${MINIMAL_VM_IMAGE:-$cache/debian-13.tools-v1.raw}
if [ -n "${MINIMAL_VM_IMAGE:-}" ]; then
    [ -f "$image" ] || fail "VM image does not exist: $image"
elif [ ! -f "$image" ]; then
    temporary=$(mktemp -d "$cache/setup.XXXXXX")
    trap 'rm -rf "$temporary"' EXIT
    if [ -f "$cache/debian-13.prepared.raw" ]; then
        progress 'updating the cached VM image with command-line tools'
        source_image=$cache/debian-13.prepared.raw
    else
        progress 'downloading the Debian VM image (first run only)'
        base=https://cloud.debian.org/images/cloud/trixie/latest
        archive=debian-13-generic-arm64.tar.xz
        curl --fail --location --retry 3 "$base/$archive" -o "$temporary/$archive" >&2
        curl --fail --location --retry 3 "$base/SHA512SUMS" -o "$temporary/SHA512SUMS" >&2
        checksum=$(awk -v archive="$archive" '$2 == archive || $2 == "*" archive {print $1}' "$temporary/SHA512SUMS")
        [ "${#checksum}" = 128 ] || fail 'Debian did not provide the expected image checksum'
        progress 'verifying and unpacking the image'
        (cd "$temporary"; printf '%s  %s\n' "$checksum" "$archive" | shasum -a 512 -c -) >&2
        tar -xJf "$temporary/$archive" -C "$temporary" disk.raw
        mv "$temporary/disk.raw" "$temporary/debian.raw"
        source_image=$temporary/debian.raw
    fi
    progress 'preparing the VM image (first run only)'
    "$controller" prepare-image "$source_image" "$image" >&2
fi
printf '%s\n' "$controller" "$executor" "$image" > "$configuration"
