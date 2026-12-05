#!/bin/sh
set -eu

fail() {
    printf 'ansi install: %s\n' "$*" >&2
    exit 1
}

quote_zsh() {
    printf "'"
    printf '%s' "$1" | sed "s/'/'\\\\''/g"
    printf "'"
}

print_manual_setup() {
    installed_bin=$1
    bin_dir=$2

    printf '%s\n' "Installed ${installed_bin}. Run \`ansi init\` (or \`ansi\`) to configure a model."
    case ${SHELL:-} in
        */fish | fish)
            printf '%s\n' \
                "Add ${bin_dir} to your PATH if needed:" \
                "  fish_add_path \"${bin_dir}\"" \
                "To enable fish completions, run:" \
                "  ansi completions fish > ~/.config/fish/completions/ansi.fish"
            ;;
        */bash | bash)
            printf '%s\n' \
                "Add ${bin_dir} to your PATH if needed:" \
                "  export PATH=\"${bin_dir}:\$PATH\"" \
                "To enable bash completions, add to ~/.bashrc:" \
                "  source <(ansi completions bash)"
            ;;
        */zsh | zsh)
            printf '%s\n' \
                "Add ${bin_dir} to your PATH if needed:" \
                "  export PATH=\"${bin_dir}:\$PATH\"" \
                "To enable zsh completions, add to ~/.zshrc:" \
                "  source <(ansi completions zsh)"
            ;;
        *)
            printf '%s\n' \
                "Add ${bin_dir} to your PATH if needed:" \
                "  export PATH=\"${bin_dir}:\$PATH\"" \
                "To generate shell completions, run:" \
                "  ansi completions <shell>"
            ;;
    esac
}

main() {
mode=release
no_shell_init=0
while [ "$#" -gt 0 ]; do
    case $1 in
        --source) mode=source ;;
        --no-shell-init) no_shell_init=1 ;;
        *) fail 'Usage: install.sh [--source] [--no-shell-init]' ;;
    esac
    shift
done

configure_zsh=0
target_shell=
if [ "$no_shell_init" -eq 0 ]; then
    case ${SHELL:-} in
        */zsh | zsh)
            if resolved_shell=$(command -v "$SHELL" 2>/dev/null) && [ -x "$resolved_shell" ]; then
                target_shell=$resolved_shell
                configure_zsh=1
            fi
            ;;
    esac
fi

[ -n "${HOME:-}" ] || fail 'HOME must identify your user directory.'
caller_directory=$PWD
if [ "$mode" = source ]; then
    command -v cargo >/dev/null 2>&1 || fail 'Cargo is required for --source.'
    command -v rustc >/dev/null 2>&1 || fail 'rustc is required for --source.'
    source_directory=$(CDPATH='' cd -P -- "$(dirname -- "$0")" && pwd)
    [ -f "$source_directory/Cargo.toml" ] && [ -f "$source_directory/Cargo.lock" ] ||
        fail 'Run install.sh --source from an ANSI checkout.'
    install_root=${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}
else
    install_root=${ANSI_INSTALL_ROOT:-$HOME/.local}
fi
case $install_root in
    /*) ;;
    *) install_root=$caller_directory/$install_root ;;
esac

startup_directory=
startup_parent=
startup_file=
block_start='# >>> ansi shell integration >>>'
block_end='# <<< ansi shell integration <<<'
if [ "$configure_zsh" -eq 1 ]; then
    startup_directory=${ZDOTDIR:-$HOME}
    case $startup_directory in
        /*) ;;
        *) startup_directory=$caller_directory/$startup_directory ;;
    esac
    [ -d "$startup_directory" ] || fail "Zsh startup directory does not exist: $startup_directory"
    startup_file=$startup_directory/.zshrc
    symlink_count=0
    while [ -L "$startup_file" ]; do
        symlink_count=$((symlink_count + 1))
        [ "$symlink_count" -le 40 ] || fail 'Too many symlinks resolving .zshrc.'
        link_target=$(readlink "$startup_file") || fail "Cannot resolve $startup_file"
        case $link_target in
            /*) startup_file=$link_target ;;
            *) startup_file=$(dirname -- "$startup_file")/$link_target ;;
        esac
    done
    startup_parent=$(CDPATH='' cd -P -- "$(dirname -- "$startup_file")" && pwd) ||
        fail 'The .zshrc target directory does not exist.'
    startup_file=$startup_parent/$(basename -- "$startup_file")
    [ ! -e "$startup_file" ] || [ -f "$startup_file" ] || fail ".zshrc is not a regular file: $startup_file"
    [ -w "$startup_parent" ] || fail "Zsh startup directory is not writable: $startup_parent"

    if [ -f "$startup_file" ]; then
        awk -v start="$block_start" -v end="$block_end" '
            $0 == start { if (inside || seen++) exit 1; inside = 1; next }
            $0 == end { if (!inside) exit 1; inside = 0 }
            END { if (inside) exit 1 }
        ' "$startup_file" || fail "The ANSI block in $startup_file is incomplete or duplicated; repair it before installing."
    fi
fi

temporary_directory=$(mktemp -d "${TMPDIR:-/tmp}/ansi-install.XXXXXX") || fail 'Cannot create installer temporary files.'
startup_temporary=
binary_temporary=
trap 'rm -rf "$temporary_directory"; if [ -n "$startup_temporary" ]; then rm -f "$startup_temporary"; fi; if [ -n "$binary_temporary" ]; then rm -f "$binary_temporary"; fi' 0
trap 'exit 1' HUP INT TERM
installed_binary=$install_root/bin/ansi
if [ "$mode" = source ]; then
    cd "$source_directory"
    rust_version=$(rustc --version) || fail 'Cannot determine the installed Rust version.'
    rust_version=${rust_version#rustc }
    rust_version=${rust_version%% *}
    rust_major=${rust_version%%.*}
    rust_minor=${rust_version#*.}
    rust_minor=${rust_minor%%.*}
    case $rust_major:$rust_minor in
        *[!0-9:]* | :* | *:) fail "Cannot parse Rust version: $rust_version" ;;
    esac
    if [ "$rust_major" -lt 1 ] || { [ "$rust_major" -eq 1 ] && [ "$rust_minor" -lt 91 ]; }; then
        fail "Rust 1.91 or newer is required; found $rust_version."
    fi

    printf 'Installing ANSI from %s into %s/bin\n' "$source_directory" "$install_root"
    cargo install --locked --path "$source_directory" --bin ansi --root "$install_root" --force ||
        fail 'Cargo installation of ansi failed; shell startup configuration was not changed.'
    cargo install --locked --path "$source_directory/crates/ansi" --no-default-features --bin ansi-runtime --root "$install_root" --force ||
        fail 'Cargo installation of ansi-runtime failed.'
    cargo install --locked --path "$source_directory/crates/acp" --bin ansi-acp --root "$install_root" --force ||
        fail 'Cargo installation of ansi-acp failed.'
    installed_binary=$install_root/bin/ansi
    [ -x "$installed_binary" ] || fail "Cargo did not install an executable at $installed_binary"

    candidate_binary=$installed_binary
else
    command -v curl >/dev/null 2>&1 || fail 'curl is required.'
    case $(uname -s):$(uname -m) in
        Darwin:arm64|Darwin:aarch64) target=aarch64-apple-darwin ;;
        Linux:x86_64) target=x86_64-unknown-linux-gnu ;;
        Linux:aarch64|Linux:arm64) target=aarch64-unknown-linux-gnu ;;
        *) fail 'Release binaries support Apple Silicon macOS (arm64) and Linux (x86_64 and aarch64 with glibc). Use --source on other supported platforms.' ;;
    esac
    release_base=https://github.com/rlouf/ansi/releases
    tag=${ANSI_VERSION:-}
    if [ -z "$tag" ]; then
        latest=$(curl -fsSL --proto '=https' --proto-redir '=https' -o /dev/null -w '%{url_effective}' "$release_base/latest") ||
            fail 'Cannot find the latest release. Check your connection or set ANSI_VERSION to a published tag.'
        case $latest in
            "$release_base/tag/"*) tag=${latest##*/} ;;
            *) fail 'No published release was found.' ;;
        esac
    fi
    case $tag in
        ''|*[!a-zA-Z0-9._-]*) fail 'ANSI_VERSION must be a release tag, for example v0.1.0.' ;;
    esac
    archive=ansi-${tag#v}-$target.tar.gz
    printf 'Installing ANSI %s (%s) into %s/bin\n' "$tag" "$target" "$install_root"
    for asset in "$archive" "$archive.sha256"; do
        curl -fsSL --proto '=https' --proto-redir '=https' "$release_base/download/$tag/$asset" -o "$temporary_directory/$asset" ||
            fail "Cannot download $asset. The release may still be building."
    done
    expected=$(awk 'NR == 1 { print $1 }' "$temporary_directory/$archive.sha256")
    case $expected in
        ''|*[!a-fA-F0-9]*) fail 'Invalid release checksum.' ;;
    esac
    [ "${#expected}" -eq 64 ] || fail 'Invalid release checksum.'
    if command -v sha256sum >/dev/null 2>&1; then
        actual=$(sha256sum "$temporary_directory/$archive")
    elif command -v shasum >/dev/null 2>&1; then
        actual=$(shasum -a 256 "$temporary_directory/$archive")
    else
        fail 'sha256sum or shasum is required to verify the download.'
    fi
    [ "${actual%% *}" = "$expected" ] || fail 'Release checksum mismatch; installation aborted.'
    tar -xzf "$temporary_directory/$archive" -C "$temporary_directory" ansi || fail 'Cannot extract the release binary.'
    for companion in ansi-runtime ansi-acp ansi-shell-guest; do
        if tar -tzf "$temporary_directory/$archive" | grep -Fx "$companion" >/dev/null; then
            tar -xzf "$temporary_directory/$archive" -C "$temporary_directory" "$companion" || fail "Cannot extract $companion."
            [ -f "$temporary_directory/$companion" ] && [ ! -L "$temporary_directory/$companion" ] || fail "Invalid $companion in release."
        fi
    done
    # Older releases shipped a single executable. A split release needs both companions.
    if [ -f "$temporary_directory/ansi-acp" ] || [ -f "$temporary_directory/ansi-runtime" ]; then
        [ -f "$temporary_directory/ansi-acp" ] && [ -f "$temporary_directory/ansi-runtime" ] || fail 'Incomplete runtime and ACP release.'
    fi
    candidate_binary=$temporary_directory/ansi
    [ -f "$candidate_binary" ] && [ ! -L "$candidate_binary" ] || fail 'Release does not contain a regular ansi binary.'
    chmod +x "$candidate_binary"
fi

if [ "$configure_zsh" -eq 1 ]; then
    "$candidate_binary" completions zsh > "$temporary_directory/completions.zsh" ||
        fail 'The installed binary could not generate zsh completions; startup configuration was not changed.'
    [ -s "$temporary_directory/completions.zsh" ] || fail 'The installed binary returned an empty zsh completion script.'
    "$target_shell" -f -n "$temporary_directory/completions.zsh" || fail 'The installed zsh completion script has invalid syntax.'
else
    "$candidate_binary" --version >/dev/null ||
        fail 'The candidate binary failed validation (--version).'
fi

if [ "$mode" = release ]; then
    mkdir -p "$install_root/bin" || fail 'Cannot create the installation directory.'
    binary_temporary=$(mktemp "$install_root/bin/.ansi-install.XXXXXX") || fail 'Cannot prepare the binary installation.'
    cp "$candidate_binary" "$binary_temporary"
    chmod 755 "$binary_temporary"
    mv -f "$binary_temporary" "$installed_binary" || fail 'Cannot install the binary.'
    binary_temporary=
    for companion in ansi-runtime ansi-acp ansi-shell-guest; do
        [ -f "$temporary_directory/$companion" ] || continue
        binary_temporary=$(mktemp "$install_root/bin/.ansi-install.XXXXXX") || fail 'Cannot prepare companion installation.'
        cp "$temporary_directory/$companion" "$binary_temporary"
        chmod 755 "$binary_temporary"
        mv -f "$binary_temporary" "$install_root/bin/$companion" || fail "Cannot install $companion."
        binary_temporary=
    done
    rm -f "$install_root/bin/ansi-shell"
fi

if [ "$configure_zsh" -eq 1 ]; then
    quoted_bin=$(quote_zsh "$install_root/bin")
    quoted_binary=$(quote_zsh "$installed_binary")
    printf '%s\n' \
        "$block_start" \
        'case ":$PATH:" in' \
        "  *:${quoted_bin}:*) ;;" \
        "  *) export PATH=${quoted_bin}:\"\$PATH\" ;;" \
        'esac' \
        "source <(command ${quoted_binary} completions zsh)" \
        "$block_end" > "$temporary_directory/block.zsh"

    startup_temporary=$(mktemp "$startup_parent/.ansi-zshrc.XXXXXX") || fail 'Cannot prepare the zsh startup update.'
    startup_input=/dev/null
    if [ -f "$startup_file" ]; then
        cp -p "$startup_file" "$startup_temporary" || fail 'Cannot preserve the existing zsh startup file.'
        startup_input=$startup_file
    fi
    awk -v start="$block_start" -v end="$block_end" '
        FNR == NR { block[++count] = $0; next }
        { existing_lines++ }
        $0 == start {
            for (i = 1; i <= count; i++) print block[i]
            replaced = 1; inside = 1; next
        }
        $0 == end { inside = 0; next }
        !inside { print }
        END {
            if (!replaced) {
                if (existing_lines) print ""
                for (i = 1; i <= count; i++) print block[i]
            }
        }
    ' "$temporary_directory/block.zsh" "$startup_input" > "$startup_temporary" ||
        fail 'Cannot prepare the zsh startup update.'
    mv -f "$startup_temporary" "$startup_file" || fail 'Cannot install the zsh startup update.'
    startup_temporary=
    "$installed_binary" runtime restart ||
        fail 'ANSI was installed, but the runtime could not be restarted. Run ansi runtime restart to retry.'
    printf 'Installed %s and configured %s. Open a new zsh and run `ansi init` (or `ansi`) to configure a model.\n' "$installed_binary" "$startup_directory/.zshrc"
else
    "$installed_binary" runtime restart ||
        fail 'ANSI was installed, but the runtime could not be restarted. Run ansi runtime restart to retry.'
    print_manual_setup "$installed_binary" "$install_root/bin"
fi
}

main "$@"
