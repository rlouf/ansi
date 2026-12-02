#!/bin/bash
set -euo pipefail
export LC_ALL=C

destination=$1
agent_uid=${2:-1000}

# Install ANSI's guest helper commands into /usr/local/bin so they are exposed
# through the read-only /usr bind inside every sandboxed shell.
install -d -m 0755 /usr/local/bin
install -m 0755 /run/agent-runtime/call /usr/local/bin/call
install -m 0755 /run/agent-runtime/context /usr/local/bin/context
if [ -x /usr/bin/fdfind ] && [ ! -e /usr/local/bin/fd ]; then
    ln -sf /usr/bin/fdfind /usr/local/bin/fd
fi
if [ -x /usr/local/bin/ast-grep ] && [ ! -e /usr/local/bin/sg ]; then
    ln -sf /usr/local/bin/ast-grep /usr/local/bin/sg
fi

# Build the minimal read-only root skeleton mounted at / inside bwrap.
# Only mount-point stubs, Plan 9 namespace symlinks, and curated non-sensitive
# /etc files live here; /usr is bound read-only at runtime by bwrap, while
# /boot, /sys, /var, /root, /opt, and /run/agent-* remain absent.
rm -rf "$destination"
mkdir -p "$destination"
for name in agent workspace cache run tmp home proc dev usr etc; do
    mkdir -p "$destination/$name"
done

ln -s usr/bin "$destination/bin"
ln -s usr/sbin "$destination/sbin"
ln -s usr/lib "$destination/lib"
if [ -L /lib64 ]; then
    ln -s usr/lib64 "$destination/lib64"
elif [ -d /lib64 ]; then
    cp -a /lib64 "$destination/lib64"
fi

# Synthetic /etc/passwd, /etc/group, and /etc/hosts with no guest secrets.
cat > "$destination/etc/passwd" <<EOF
root:x:0:0:root:/root:/bin/bash
agent:x:${agent_uid}:${agent_uid}:agent:/home/agent:/bin/bash
EOF
cat > "$destination/etc/group" <<EOF
root:x:0:
agent:x:${agent_uid}:
EOF
cat > "$destination/etc/hosts" <<'EOF'
127.0.0.1 localhost agent
::1 localhost agent
EOF

# Copy safe read-only runtime config from guest /etc (never shadow, ssh, or cloud-init).
for entry in ld.so.cache ld.so.conf ld.so.conf.d alternatives ssl ca-certificates.conf \
    nsswitch.conf gitconfig os-release localtime mime.types; do
    if [ -e "/etc/$entry" ] || [ -L "/etc/$entry" ]; then
        cp -a "/etc/$entry" "$destination/etc/"
    fi
done
for pydir in /etc/python3*; do
    if [ -e "$pydir" ]; then
        cp -a "$pydir" "$destination/etc/"
    fi
done

# Plan 9 namespace symlinks at /.
for name in help now context self skills tools events agents; do
    ln -s "agent/$name" "$destination/$name"
done

/usr/bin/bash --version >/dev/null
