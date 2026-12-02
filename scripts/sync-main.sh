#!/usr/bin/env bash
set -euo pipefail

fail() {
    printf 'sync-main: %s\n' "$*" >&2
    exit 1
}

require_clean_checkout() {
    local changes
    changes=$(git status --porcelain=v1 --untracked-files=all) || fail "cannot inspect the checkout"
    [[ -z $changes ]] || fail "the checkout has local changes"
}

require_accepted_main() {
    require_clean_checkout
    [[ $(git symbolic-ref --quiet HEAD) == refs/heads/main &&
       $(git rev-parse --verify HEAD) == "$revision" &&
       $(git rev-parse --verify refs/remotes/origin/main) == "$revision" ]] ||
        fail "the checkout must match the fetched origin/main ($revision)"
}

has_revision() {
    local version
    [[ -x $1 ]] && version=$("$1" --version) && [[ $version == "hymt "*"(git $revision)" ]]
}

prepare_build_storage() {
    local mirror ssd_device parent mode
    mirror="/ssd/mirror-rootfs$(pwd -L)/target"
    [[ -L target && $(readlink target) == "$mirror" && -d target ]] ||
        fail "the managed target link must point to $mirror"
    mountpoint -q /mnt/ssd || fail "the SSD must be mounted at /mnt/ssd"
    ssd_device=$(stat -c %d -- /mnt/ssd)
    [[ $(stat -Lc %d -- target) == "$ssd_device" ]] || fail "the managed target must reside on the SSD"

    stage_parent=$(realpath -e -- "$HOME/tmp") || fail "cannot resolve $HOME/tmp"
    [[ -d $stage_parent && -O $stage_parent && $(stat -c %a -- "$stage_parent") == 700 ]] ||
        fail "$HOME/tmp must resolve to a private directory owned by this user"
    case "$stage_parent/" in
        /tmp/*|/var/tmp/*) fail "$HOME/tmp must not point to a system temporary directory" ;;
    esac
    [[ $(stat -c %d -- "$stage_parent") == "$ssd_device" ]] ||
        fail "$HOME/tmp must reside on the SSD"
    parent=$stage_parent
    while [[ -n $parent ]]; do
        mode=$(stat -c %a -- "$parent")
        (( (8#$mode & 0022) == 0 || (8#$mode & 01000) != 0 )) ||
            fail "unsafe permissions on staging ancestor $parent"
        parent=${parent%/*}
    done
    export TMPDIR="$stage_parent" TMP="$stage_parent" TEMP="$stage_parent"
}

cd "$(git rev-parse --show-toplevel)"
require_clean_checkout
bin_dir="$HOME/.local/bin"

git fetch origin refs/heads/main:refs/remotes/origin/main
git switch main
git merge --ff-only refs/remotes/origin/main
revision=$(git rev-parse --verify refs/remotes/origin/main)
require_accepted_main

installed="$bin_dir/hymt"
if ! has_revision "$installed" || ! "$installed" telegram --version >/dev/null 2>&1; then
    prepare_build_storage
    stage=$(mktemp -d -- "$stage_parent/hymt-install.XXXXXXXX")
    replacement=
    trap '[[ -z $replacement ]] || rm -f -- "$replacement"; rm -rf -- "$stage"' EXIT

    memory_high=$((768 * 1024 * 1024))
    memory_max=$((3 * 1024 * 1024 * 1024))
    systemd-run --user --scope --quiet \
        --property="MemoryHigh=$memory_high" --property="MemoryMax=$memory_max" \
        -- bash -es -- "$stage" "$memory_high" "$memory_max" <<'BUILD'
membership=$(cat /proc/self/cgroup)
cgroup="/sys/fs/cgroup${membership#0::}"
if [[ $membership != 0::/* || $membership == 0::/ ||
      $(cat -- "$cgroup/memory.high" 2>/dev/null) != "$2" ||
      $(cat -- "$cgroup/memory.max" 2>/dev/null) != "$3" ]]; then
    printf '%s\n' 'sync-main: staged build requires active cgroup v2 memory limits' >&2
    exit 1
fi
# Keep compiler subprocesses inside this scope instead of using a shared server.
export RUSTC_WRAPPER= RUSTC_WORKSPACE_WRAPPER=
exec just _install-cli "$1"
BUILD
    replacement=$(mktemp -- "$bin_dir/.hymt.XXXXXXXX")
    install -m 700 -- "$stage/bin/hymt" "$replacement"
    has_revision "$replacement" || fail "staged binary reports the wrong revision"
    "$replacement" telegram --version >/dev/null 2>&1 || fail "staged binary lacks Telegram support"
    require_accepted_main
    mv -fT -- "$replacement" "$installed"
fi

has_revision "$installed" || fail "installed executable reports the wrong revision"
"$installed" telegram --version >/dev/null 2>&1 || fail "installed binary lacks Telegram support"
"$installed" --version
