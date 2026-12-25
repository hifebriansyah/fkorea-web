#!/usr/bin/env bash
# Deploy fkorea on mf-asus: pull the latest commit of main, build it here, restart.
# A running download goes on after the restart, so there is no need to wait for it.
#
# From the Mac, after pushing to main:
#   ssh mf@192.168.0.42 '~/fkorea/deploy.sh'
set -euo pipefail

URL=http://127.0.0.1:3007
BIN=$HOME/.local/bin/fkorea
UNIT=$HOME/.config/systemd/user/fkorea.service
export PATH="$HOME/.cargo/bin:$HOME/.local/lib/fkorea:$PATH"

say() { printf '==> %s\n' "$*"; }
die() { printf 'Error: %s\n' "$*" >&2; exit 1; }

answers() {
    for _ in {1..20}; do
        sleep 1
        curl -fsS -m 3 -o /dev/null "$URL/api/settings" 2>/dev/null && return
    done
    return 1
}

pull() {
    [[ $(uname) == Linux ]] || die "run this on mf-asus, not here"
    [[ -z $(git status --porcelain) ]] || die "~/fkorea has local changes: $(git status --short)"
    say "Pulling the latest commit of main"
    git fetch --quiet --depth 1 origin main
    git reset --quiet --hard FETCH_HEAD
    git log -1 --format='    %h %s'
}

build() {
    say "Building"
    cargo build --release --locked --quiet
    mkdir -p "${BIN%/*}" "${UNIT%/*}"
    cp target/release/fkorea "$BIN.new"
}

install_and_restart() {
    say "Restarting fkorea"
    if ! cmp -s fkorea.service "$UNIT"; then
        cp fkorea.service "$UNIT"
        systemctl --user daemon-reload
    fi
    systemctl --user enable --quiet fkorea
    [[ -f $BIN ]] && cp -p "$BIN" "$BIN.prev"
    # Rename into place: a running binary cannot be overwritten.
    mv -f "$BIN.new" "$BIN"
    systemctl --user restart fkorea
    if answers; then
        say "Deployed. fkorea is answering at $URL"
        return
    fi
    journalctl --user -u fkorea -n 20 --no-pager >&2
    [[ -f $BIN.prev ]] || die "fkorea did not start"
    mv -f "$BIN.prev" "$BIN"
    systemctl --user restart fkorea
    die "fkorea did not come back, so the previous binary was restored"
}

cd "$(dirname "$(readlink -f "$0")")"
# After pulling, start again so the newest version of this script does the rest.
if [[ -z ${FKOREA_PULLED:-} ]]; then
    pull
    command -v ffmpeg >/dev/null || die "ffmpeg is missing: put one in ~/.local/lib/fkorea/"
    FKOREA_PULLED=1 exec ./deploy.sh
fi
build
install_and_restart
