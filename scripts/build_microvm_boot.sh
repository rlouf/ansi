#!/bin/sh
# Builds a minimal ~15 MB Linux micro-VM boot bundle (vmlinuz + initramfs.cpio.gz)
# for fast (~300 ms) Plan 9 VM boot via `vfkit --bootloader linux,...` or QEMU `-kernel`.
#
# Run inside an Alpine Linux container:
#   docker run --rm -v "$PWD:/src" -w /src alpine:3.21 \
#     /src/scripts/build_microvm_boot.sh <arch: aarch64|x86_64> <output_dir>
#
# Output:
#   <output_dir>/vmlinuz
#   <output_dir>/initramfs.cpio.gz
set -eu

ARCH=${1:-$(uname -m)}
OUT_DIR=${2:-./dist/microvm-$ARCH}
ALPINE_VERSION=${ALPINE_VERSION:-3.21}
mkdir -p "$OUT_DIR"
OUT_DIR=$(cd "$OUT_DIR" && pwd)

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

ROOTFS="$WORK/initramfs"
mkdir -p \
    "$ROOTFS/bin" \
    "$ROOTFS/sbin" \
    "$ROOTFS/usr/bin" \
    "$ROOTFS/usr/sbin" \
    "$ROOTFS/lib" \
    "$ROOTFS/etc" \
    "$ROOTFS/proc" \
    "$ROOTFS/sys" \
    "$ROOTFS/dev" \
    "$ROOTFS/run" \
    "$ROOTFS/tmp" \
    "$ROOTFS/mnt" \
    "$ROOTFS/opt/ansi-bin" \
    "$ROOTFS/opt/ansi-oci-rootfs" \
    "$ROOTFS/workspace" \
    "$ROOTFS/agent"

if ! command -v apk >/dev/null 2>&1; then
    printf 'Run inside Alpine Linux: docker run --rm -v "$PWD:/src" -w /src alpine:%s /src/scripts/build_microvm_boot.sh %s %s\n' \
        "$ALPINE_VERSION" "$ARCH" "$OUT_DIR" >&2
    exit 1
fi

apk add --no-cache \
    linux-virt \
    bubblewrap \
    util-linux \
    util-linux-misc \
    e2fsprogs \
    kmod \
    tar \
    gzip \
    zstd \
    cpio \
    busybox-static \
    socat \
    python3 >/dev/null

# Copy the Linux virt kernel. On aarch64, vfkit --bootloader linux (and QEMU
# -kernel) require an uncompressed ARM64 kernel Image (magic "ARM\x64" at 0x38),
# whereas Alpine ships an EFI zboot / gzip-wrapped vmlinuz-virt.
if [ "$ARCH" = "aarch64" ]; then
    python3 - /boot/vmlinuz-virt "$OUT_DIR/vmlinuz" <<'PY'
import gzip, struct, subprocess, sys

src, dst = sys.argv[1], sys.argv[2]
data = open(src, "rb").read()

def is_arm64_image(buf: bytes) -> bool:
    return len(buf) >= 0x40 and buf[0x38:0x3C] == b"ARM\x64"

if is_arm64_image(data):
    out = data
elif len(data) >= 0x20 and data[4:8] == b"zimg":
    offset, size = struct.unpack_from("<II", data, 8)
    comp = data[0x18:0x20].split(b"\x00", 1)[0]
    payload = data[offset : offset + size]
    if comp == b"gzip":
        out = gzip.decompress(payload)
    elif comp == b"zstd":
        out = subprocess.check_output(["zstd", "-dc"], input=payload)
    else:
        raise SystemExit(f"unsupported EFI zboot compression: {comp!r}")
elif data[:2] == b"\x1f\x8b":
    out = gzip.decompress(data)
else:
    idx = data.find(b"\x1f\x8b\x08")
    if idx < 0:
        raise SystemExit("cannot extract uncompressed ARM64 Image from vmlinuz-virt")
    out = gzip.decompress(data[idx:])

if not is_arm64_image(out):
    raise SystemExit("extracted kernel does not have ARM64 Image magic at 0x38")

with open(dst, "wb") as f:
    f.write(out)
PY
else
    cp /boot/vmlinuz-virt "$OUT_DIR/vmlinuz"
fi

# Populate minimal initramfs with static busybox + userspace tools and shared libs.
cp /bin/busybox.static "$ROOTFS/bin/busybox"
chmod 0755 "$ROOTFS/bin/busybox"
for cmd in sh ash env switch_root mount umount mkdir chmod chown cp mv rm ln cat ls sleep kill \
    poweroff ip udhcpc grep find basename dirname chroot sync tr sed test '['; do
    ln -sf busybox "$ROOTFS/bin/$cmd"
done

copy_with_libs() {
    src_bin=$1
    dest_dir=$2
    dest_name=${3:-$(basename "$src_bin")}
    if [ ! -e "$src_bin" ]; then
        printf 'missing required binary: %s\n' "$src_bin" >&2
        exit 1
    fi
    cp -L "$src_bin" "$ROOTFS/$dest_dir/$dest_name"
    chmod 0755 "$ROOTFS/$dest_dir/$dest_name"
    ldd "$src_bin" 2>/dev/null \
        | awk '/=> \// {print $3} /^[[:space:]]*\// {print $1}' > "$WORK/libs.txt" || true
    while IFS= read -r lib; do
        [ -n "$lib" ] || continue
        [ -e "$lib" ] || continue
        mkdir -p "$ROOTFS$(dirname "$lib")"
        cp -L "$lib" "$ROOTFS$lib"
    done < "$WORK/libs.txt"
}

copy_with_libs "$(command -v bwrap)" usr/bin bwrap
copy_with_libs "$(command -v setpriv)" usr/bin setpriv
copy_with_libs "$(command -v blkid)" sbin blkid
copy_with_libs "$(command -v socat)" usr/bin socat
copy_with_libs "$(command -v tar)" usr/bin tar
copy_with_libs "$(command -v gzip)" usr/bin gzip
copy_with_libs "$(command -v zstd)" usr/bin zstd
copy_with_libs "$(command -v mke2fs)" sbin mke2fs
ln -sf mke2fs "$ROOTFS/sbin/mkfs.ext4"
copy_with_libs "$(command -v e2fsck)" sbin e2fsck
copy_with_libs "$(command -v modprobe)" sbin modprobe

KVER=""
for dir in /lib/modules/*; do
    if [ -d "$dir" ]; then
        KVER=$(basename "$dir")
        break
    fi
done
if [ -z "$KVER" ]; then
    printf 'missing kernel modules under /lib/modules\n' >&2
    exit 1
fi

MOD_SRC="/lib/modules/$KVER"
MOD_DST="$ROOTFS/lib/modules/$KVER"
mkdir -p "$MOD_DST"

copy_module_rel() {
    rel=$1
    if [ -f "$MOD_SRC/$rel" ] && [ ! -f "$MOD_DST/$rel" ]; then
        mkdir -p "$MOD_DST/$(dirname "$rel")"
        cp "$MOD_SRC/$rel" "$MOD_DST/$rel"
    fi
}

# Copy each needed virtio/9p/vsock/ext4 module together with all transitive
# dependencies listed in modules.dep so modprobe succeeds cleanly offline.
# Include crc32c crypto drivers explicitly because ext4 requests crc32c
# dynamically via the kernel crypto API (not listed in modules.dep).
for mod in virtiofs virtio_blk virtio_net virtio_console virtio_pci virtio_mmio \
    af_packet 9p 9pnet 9pnet_fd 9pnet_virtio vsock vmw_vsock_virtio_transport \
    libcrc32c crc32c_generic crc32c-intel crc32-arm64-ce crc32_generic ext4; do
    find "$MOD_SRC" -name "${mod}.ko*" -print > "$WORK/mods.txt"
    while IFS= read -r modfile; do
        [ -n "$modfile" ] || continue
        rel=${modfile#"$MOD_SRC/"}
        copy_module_rel "$rel"
        if [ -f "$MOD_SRC/modules.dep" ]; then
            deps=$(awk -F: -v target="$rel" '$1 == target { print $2 }' "$MOD_SRC/modules.dep")
            for dep in $deps; do
                copy_module_rel "$dep"
            done
        fi
    done < "$WORK/mods.txt"
done

for meta in "$MOD_SRC"/modules.*; do
    [ -e "$meta" ] && cp "$meta" "$MOD_DST/"
done

cat > "$ROOTFS/etc/udhcpc.script" <<'DHCP'
#!/bin/sh
set -eu
case "${1:-}" in
    deconfig)
        ip addr flush dev "$interface" 2>/dev/null || true
        ;;
    bound|renew)
        ip addr flush dev "$interface" 2>/dev/null || true
        ip addr add "${ip}/${mask:-24}" dev "$interface"
        if [ -n "${router:-}" ]; then
            for gw in $router; do
                ip route replace default via "$gw" dev "$interface"
                break
            done
        fi
        if [ -n "${dns:-}" ]; then
            : > /etc/resolv.conf
            for ns in $dns; do
                printf 'nameserver %s\n' "$ns" >> /etc/resolv.conf
            done
        fi
        ;;
esac
DHCP
chmod 0755 "$ROOTFS/etc/udhcpc.script"

cat > "$ROOTFS/init" <<'INIT'
#!/bin/sh
set -eu
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin

# Bubblewrap calls pivot_root(2), which the Linux kernel rejects when `/` is
# the initial initramfs rootfs. Pivot once onto a RAM tmpfs before mounting.
if [ ! -f /.ansi-tmpfs-root ]; then
    mkdir -p /newroot
    mount -t tmpfs tmpfs /newroot
    for entry in bin sbin usr lib etc init; do
        [ -e "/$entry" ] && cp -a "/$entry" "/newroot/$entry"
    done
    mkdir -p /newroot/proc /newroot/sys /newroot/dev /newroot/run /newroot/tmp /newroot/mnt /newroot/opt /newroot/workspace /newroot/agent
    : > /newroot/.ansi-tmpfs-root
    exec /bin/switch_root /newroot /init
fi

mount -t proc proc /proc
mount -t sysfs sysfs /sys
mount -t devtmpfs devtmpfs /dev
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts -o mode=620,ptmxmode=666
mount -t tmpfs tmpfs /run
mount -t tmpfs tmpfs /tmp

AGENT_UID=1000
ANSI_MODE=session
read -r cmdline < /proc/cmdline || cmdline=""
for arg in $cmdline; do
    case "$arg" in
        ansi.uid=*) AGENT_UID=${arg#ansi.uid=} ;;
        ansi.mode=*) ANSI_MODE=${arg#ansi.mode=} ;;
    esac
done

for mod in virtio_pci virtio_mmio virtiofs virtio_blk virtio_net virtio_console \
    af_packet 9pnet 9pnet_fd 9pnet_virtio 9p vmw_vsock_virtio_transport \
    libcrc32c crc32c_generic crc32c-intel crc32-arm64-ce ext4; do
    modprobe "$mod" 2>/dev/null || true
done

populate_virtio_ports() {
    mkdir -p /dev/virtio-ports
    for port in /sys/class/virtio-ports/vport*; do
        [ -r "$port/name" ] || continue
        read -r port_name < "$port/name" || continue
        port_dev="/dev/$(basename "$port")"
        [ -e "$port_dev" ] && ln -sfn "$port_dev" "/dev/virtio-ports/$port_name"
    done
}

mount_share() {
    tag=$1
    dest=$2
    ro=$3
    mkdir -p "$dest"
    if [ "$ro" = "1" ]; then
        mount -t virtiofs -o ro "$tag" "$dest" 2>/dev/null \
            || mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,ro "$tag" "$dest"
    else
        mount -t virtiofs "$tag" "$dest" 2>/dev/null \
            || mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,rw "$tag" "$dest"
    fi
}

run_prepare_oci() {
    trap 'sync; poweroff -f' EXIT
    mount_share oci /run/agent-oci 1
    mount_share preparation /run/image-preparation 0
    mkdir -p /mnt/oci

    oci_dev=""
    attempts=0
    while [ -z "$oci_dev" ] && [ "$attempts" -lt 100 ]; do
        for candidate in /dev/vda /dev/vdb /dev/sda; do
            if [ -b "$candidate" ] && ! blkid "$candidate" >/dev/null 2>&1; then
                oci_dev=$candidate
                break
            fi
        done
        [ -n "$oci_dev" ] || { attempts=$((attempts + 1)); sleep 0.05; }
    done
    test -n "$oci_dev"

    mkfs.ext4 -F -q -L ansi-oci-rootfs "$oci_dev"
    mount -t ext4 "$oci_dev" /mnt/oci

    while IFS=' ' read -r layer compression; do
        [ -n "$layer" ] || continue
        layer_path="/run/agent-oci/$layer"
        case "$compression" in
            gzip) /usr/bin/tar -z -tf "$layer_path" | grep -E '(^|/)\.wh\.' > /tmp/whiteouts || true ;;
            zstd) /usr/bin/tar --zstd -tf "$layer_path" | grep -E '(^|/)\.wh\.' > /tmp/whiteouts || true ;;
            *)    /usr/bin/tar -tf "$layer_path" | grep -E '(^|/)\.wh\.' > /tmp/whiteouts || true ;;
        esac
        while IFS= read -r entry; do
            [ -n "$entry" ] || continue
            clean=${entry#./}
            base=$(basename "$clean")
            dir=$(dirname "$clean")
            if [ "$base" = ".wh..wh..opq" ]; then
                if [ -d "/mnt/oci/$dir" ]; then
                    find "/mnt/oci/$dir" -mindepth 1 -maxdepth 1 -exec rm -rf -- {} +
                fi
            else
                case "$base" in
                    .wh.*)
                        target_name=${base#.wh.}
                        rm -rf -- "/mnt/oci/$dir/$target_name"
                        ;;
                esac
            fi
        done < /tmp/whiteouts
        rm -f /tmp/whiteouts
        case "$compression" in
            gzip) /usr/bin/tar -z -xpf "$layer_path" --exclude='*/.wh.*' --exclude='.wh.*' --no-same-owner -C /mnt/oci ;;
            zstd) /usr/bin/tar --zstd -xpf "$layer_path" --exclude='*/.wh.*' --exclude='.wh.*' --no-same-owner -C /mnt/oci ;;
            *)    /usr/bin/tar -xpf "$layer_path" --exclude='*/.wh.*' --exclude='.wh.*' --no-same-owner -C /mnt/oci ;;
        esac
    done < /run/agent-oci/layers.txt

    if [ -f /run/agent-oci/packages.txt ] || [ -f /run/agent-oci/setup.sh ]; then
        ip link set lo up 2>/dev/null || true
        attempts=0
        while [ ! -d /sys/class/net/eth0 ] && [ "$attempts" -lt 100 ]; do
            attempts=$((attempts + 1))
            sleep 0.05
        done
        ip link set eth0 up
        udhcpc -i eth0 -n -q -s /etc/udhcpc.script
        mkdir -p /mnt/oci/dev /mnt/oci/proc /mnt/oci/sys /mnt/oci/etc /mnt/oci/tmp
        mount --bind /dev /mnt/oci/dev
        mount --bind /proc /mnt/oci/proc
        mount --bind /sys /mnt/oci/sys
        resolv_backup=""
        if [ -e /mnt/oci/etc/resolv.conf ] || [ -L /mnt/oci/etc/resolv.conf ]; then
            resolv_backup=/mnt/oci/etc/.ansi-resolv.bak
            mv /mnt/oci/etc/resolv.conf "$resolv_backup"
        fi
        cp -L /etc/resolv.conf /mnt/oci/etc/resolv.conf

        if [ -s /run/agent-oci/packages.txt ]; then
            pkgs=$(tr '\n' ' ' < /run/agent-oci/packages.txt)
            if [ -x /mnt/oci/usr/bin/apt-get ]; then
                # shellcheck disable=SC2086
                chroot /mnt/oci env DEBIAN_FRONTEND=noninteractive PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
                    sh -eu -c 'apt-get update && apt-get install --yes --no-install-recommends "$@" && apt-get clean && rm -rf /var/lib/apt/lists/*' -- $pkgs
            elif [ -x /mnt/oci/sbin/apk ]; then
                # shellcheck disable=SC2086
                chroot /mnt/oci env PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin \
                    apk add --no-cache $pkgs
            else
                printf 'vm.packages requires apt-get or apk inside the OCI image\n' >&2
                exit 1
            fi
        fi

        if [ -s /run/agent-oci/setup.sh ]; then
            cp /run/agent-oci/setup.sh /mnt/oci/tmp/.ansi-setup.sh
            chmod 0755 /mnt/oci/tmp/.ansi-setup.sh
            env_script=/mnt/oci/tmp/.ansi-setup-wrap.sh
            printf '#!/bin/sh\nset -eu\nexport PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\n' > "$env_script"
            while IFS= read -r env_line; do
                [ -n "$env_line" ] || continue
                key=${env_line%%=*}
                val=${env_line#*=}
                printf "export %s='%s'\n" "$key" "$(printf '%s' "$val" | sed "s/'/'\\\\''/g")" >> "$env_script"
            done < /run/agent-oci/env
            printf 'exec /bin/sh -eu /tmp/.ansi-setup.sh\n' >> "$env_script"
            chmod 0755 "$env_script"
            chroot /mnt/oci /tmp/.ansi-setup-wrap.sh
            rm -f "$env_script" /mnt/oci/tmp/.ansi-setup.sh
        fi

        rm -f /mnt/oci/etc/resolv.conf
        if [ -n "$resolv_backup" ] && { [ -e "$resolv_backup" ] || [ -L "$resolv_backup" ]; }; then
            mv "$resolv_backup" /mnt/oci/etc/resolv.conf
        fi
        umount /mnt/oci/sys 2>/dev/null || true
        umount /mnt/oci/proc 2>/dev/null || true
        umount /mnt/oci/dev 2>/dev/null || true
    fi

    rm -f /mnt/oci/etc/shadow /mnt/oci/etc/gshadow
    mkdir -p /mnt/oci/etc /mnt/oci/usr/local/bin
    for name in agent workspace cache run tmp home proc dev; do
        mkdir -p "/mnt/oci/$name"
    done
    cat > /mnt/oci/etc/passwd <<EOF
root:x:0:0:root:/root:/bin/bash
agent:x:${AGENT_UID}:${AGENT_UID}:agent:/home/agent:/bin/bash
EOF
    cat > /mnt/oci/etc/group <<EOF
root:x:0:
agent:x:${AGENT_UID}:
EOF
    cat > /mnt/oci/etc/hosts <<'EOF'
127.0.0.1 localhost agent
::1 localhost agent
EOF
    : > /mnt/oci/usr/local/bin/call
    : > /mnt/oci/usr/local/bin/context
    chmod 0755 /mnt/oci/usr/local/bin/call /mnt/oci/usr/local/bin/context
    for name in help now context self skills tools events agents sessions; do
        ln -sfn "agent/$name" "/mnt/oci/$name"
    done
    cp /run/agent-oci/env /mnt/oci/.ansi-oci-env
    chmod 0444 /mnt/oci/.ansi-oci-env

    umount /mnt/oci
    e2fsck -fy "$oci_dev" >/dev/null 2>&1 || true
    printf 'prepared\n' > /run/image-preparation/complete
}

if [ "$ANSI_MODE" = "prepare-oci" ]; then
    run_prepare_oci
    exit 0
fi

trap 'sync; poweroff -f' EXIT

mkdir -p /workspace /run/agent-workspaces /run/agent-runtime /run/agent-9p-mount /run/agent-9p /agent /opt/ansi-bin /opt/ansi-oci-rootfs
chown "${AGENT_UID}:${AGENT_UID}" /run/agent-9p
chmod 0700 /run/agent-9p

if mount -t virtiofs workspace /run/agent-workspaces 2>/dev/null; then
    mount -t virtiofs -o ro runtime /run/agent-runtime
    ADAPTER="/run/agent-runtime/executor --guest-9p-adapter /run/agent-9p/9p.sock"
    EXECUTOR="/run/agent-runtime/executor --guest"
else
    mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,rw workspace /run/agent-workspaces
    mount -t 9p -o trans=virtio,version=9p2000.L,cache=none,ro runtime /run/agent-runtime
    attempts=0
    while [ "$attempts" -lt 100 ]; do
        populate_virtio_ports
        if [ -e /dev/virtio-ports/ansi-executor ] && [ -e /dev/virtio-ports/ansi-9p ]; then
            break
        fi
        attempts=$((attempts + 1))
        sleep 0.05
    done
    chown "${AGENT_UID}:${AGENT_UID}" /dev/virtio-ports/ansi-executor /dev/virtio-ports/ansi-9p
    ADAPTER="/usr/bin/socat UNIX-LISTEN:/run/agent-9p/9p.sock FILE:/dev/virtio-ports/ansi-9p"
    EXECUTOR="/run/agent-runtime/executor --guest-stdio < /dev/virtio-ports/ansi-executor > /dev/virtio-ports/ansi-executor"
fi

cp /run/agent-runtime/call /opt/ansi-bin/call
cp /run/agent-runtime/context /opt/ansi-bin/context
chmod 0755 /opt/ansi-bin/call /opt/ansi-bin/context

oci_dev=""
attempts=0
while [ -z "$oci_dev" ] && [ "$attempts" -lt 100 ]; do
    oci_dev=$(blkid -L ansi-oci-rootfs 2>/dev/null || true)
    [ -n "$oci_dev" ] || { attempts=$((attempts + 1)); sleep 0.05; }
done
test -n "$oci_dev"
mount -t ext4 -o ro,noload "$oci_dev" /opt/ansi-oci-rootfs

setpriv --reuid="$AGENT_UID" --regid="$AGENT_UID" --clear-groups --no-new-privs \
    --bounding-set=-all --inh-caps=-all --ambient-caps=-all \
    env -i PATH=/usr/local/bin:/usr/bin:/bin sh -c "$ADAPTER" &
adapter_pid=$!

attempts=0
while [ ! -S /run/agent-9p/9p.sock ]; do
    kill -0 "$adapter_pid"
    attempts=$((attempts + 1))
    [ "$attempts" -lt 200 ]
    sleep 0.02
done

mount -t 9p -o version=9p2000.L,trans=unix,rw,cache=none,nodev,nosuid,noexec /run/agent-9p/9p.sock /run/agent-9p-mount

cd /
setpriv --reuid="$AGENT_UID" --regid="$AGENT_UID" --clear-groups --no-new-privs \
    --bounding-set=-all --inh-caps=-all --ambient-caps=-all \
    env -i HOME=/home/agent HISTFILE=/dev/null PATH=/usr/local/bin:/usr/bin:/bin SHELL=/bin/bash TMPDIR=/tmp \
    sh -c "$EXECUTOR" || true
INIT
chmod 0755 "$ROOTFS/init"

(cd "$ROOTFS" && find . -print0 | cpio --null -ov --format=newc 2>/dev/null | gzip -9 > "$OUT_DIR/initramfs.cpio.gz")
printf 'Built micro-VM boot bundle in %s\n' "$OUT_DIR"
ls -lh "$OUT_DIR/vmlinuz" "$OUT_DIR/initramfs.cpio.gz"
