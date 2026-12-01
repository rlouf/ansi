#!/bin/bash
set -euo pipefail
export LC_ALL=C

destination=$1
mkdir -p "$destination/bin" "$destination/usr/local"
for name in agent workspace run tmp home proc dev; do
    mkdir -p "$destination/$name"
done
ln -s ../bin "$destination/usr/bin"
ln -s ../../bin "$destination/usr/local/bin"

install_command() {
    local name=$1 source=$2 dependencies library
    test -x "$source"
    install -m 0755 "$source" "$destination/bin/$name"
    if dependencies=$(ldd "$source" 2>&1); then
        if [[ "$dependencies" == *'not found'* ]]; then
            printf 'Missing dependency for %s: %s\n' "$source" "$dependencies" >&2
            exit 1
        fi
        while IFS= read -r library; do
            cp --parents --dereference --preserve=mode -- "$library" "$destination"
        done < <(printf '%s\n' "$dependencies" | awk '/=> \// {print $3} /^[[:space:]]*\// {print $1}')
    elif [[ "$dependencies" != *'statically linked'* && "$dependencies" != *'not a dynamic executable'* ]]; then
        printf 'Cannot inspect dependencies for %s: %s\n' "$source" "$dependencies" >&2
        exit 1
    fi
}

for name in bash env cat ls cp mv rm mkdir rmdir touch chmod ln readlink realpath \
    dirname basename pwd stat wc nl head tail cut sort uniq tr tee printf date sleep \
    mktemp mkfifo timeout id stty find xargs grep sed awk diff cmp od base64 \
    sha256sum sha512sum tar gzip xz unzip jq rg; do
    install_command "$name" "$(type -P "$name")"
done
install_command fd /usr/bin/fdfind
install_command ast-grep /usr/local/bin/ast-grep
if command -v git >/dev/null 2>&1; then
    install_command git "$(type -P git)"
fi
ln -s bash "$destination/bin/sh"
ln -s ast-grep "$destination/bin/sg"
install -m 0755 /run/agent-runtime/call "$destination/bin/call"
install -m 0755 /run/agent-runtime/context "$destination/bin/context"

for name in help now context self skills tools agents; do
    ln -s "agent/$name" "$destination/$name"
done

"$destination/bin/bash" --version >/dev/null
