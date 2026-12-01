#!/bin/sh
set -eu

APP=dockvault
OLD_APP=infra-checker
REPO_DIR=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)
BIN_DIR="${DOCKVAULT_BIN_DIR:-${INFRA_CHECKER_BIN_DIR:-$HOME/.local/bin}}"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/$APP"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/$APP"
MARKER="# added by $APP install.sh"

FROM_SOURCE=0
INSTALL_RUST=0
SYSTEM=0
NO_PATH=0
VERSION=latest
SCHEDULE=""
DEST="$HOME/backups"
KEEP_DAYS=7
SERVICES=""

usage() {
    cat <<EOF
Install $APP and make the '$APP' command available in your terminal.

usage: ./install.sh [options]

  --from-source           build with cargo instead of downloading a release
  --install-rust          install Rust with rustup if cargo is missing
  --version TAG           release tag to download (default: latest);
                          public repo: curl/wget, private repo: gh
  --bin-dir DIR           where to put the binary (default: ~/.local/bin)
  --system                install into /usr/local/bin for all users (uses sudo)
  --no-path               do not touch shell config files

nightly backup (optional):
  --schedule HH:MM        run a backup every day at this time
  --services "a b"        services to back up (folder or container names)
  --dest DIR              backup folder (default: ~/backups)
  --keep-days N           per service, delete its backups older than N days
                          once it has a fresh successful one (default: 7,
                          0 = keep all); other services are not affected

examples:
  ./install.sh
  ./install.sh --schedule 03:00 --services "shop_db app_uploads" --keep-days 7
EOF
}

say() { printf '==> %s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
die() {
    printf 'error: %s\n' "$*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
    --from-source) FROM_SOURCE=1 ;;
    --install-rust) INSTALL_RUST=1 ;;
    --system) SYSTEM=1 ;;
    --no-path) NO_PATH=1 ;;
    --version) VERSION=${2:?--version needs a tag}; shift ;;
    --bin-dir) BIN_DIR=${2:?--bin-dir needs a path}; shift ;;
    --schedule) SCHEDULE=${2:?--schedule needs HH:MM}; shift ;;
    --services) SERVICES=${2:?--services needs names}; shift ;;
    --dest) DEST=${2:?--dest needs a path}; shift ;;
    --keep-days) KEEP_DAYS=${2:?--keep-days needs a number}; shift ;;
    -h | --help) usage; exit 0 ;;
    *) usage >&2; die "unknown option: $1" ;;
    esac
    shift
done

[ "$SYSTEM" -eq 1 ] && BIN_DIR=/usr/local/bin

case "$(uname -s)" in
Linux) ;;
*) die "only Linux is supported" ;;
esac

case "$(uname -m)" in
x86_64 | amd64) ARCH=x86_64 ;;
aarch64 | arm64) ARCH=aarch64 ;;
*) ARCH="" ;;
esac

TMP=""
cleanup() { [ -n "$TMP" ] && rm -rf -- "$TMP"; }
trap cleanup EXIT

put_binary() {
    if [ "$SYSTEM" -eq 1 ]; then
        sudo install -m 755 "$1" "$BIN_DIR/$APP"
    else
        mkdir -p "$BIN_DIR"
        install -m 755 "$1" "$BIN_DIR/$APP"
    fi
}

repo_slug() {
    url=$(git -C "$REPO_DIR" remote get-url origin 2>/dev/null || true)
    case "$url" in
    *github.com*) printf '%s' "$url" | sed -E 's#^(git@github\.com:|ssh://git@github\.com/|https://github\.com/)##; s#\.git$##' ;;
    *) printf '' ;;
    esac
}

fetch() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$1"
    else
        warn "neither curl nor wget is installed"
        return 1
    fi
}

download_release() {
    slug=$(repo_slug)
    [ -n "$ARCH" ] || {
        warn "no prebuilt binary for $(uname -m), building from source"
        return 1
    }
    [ -n "$slug" ] || {
        warn "this folder is not a GitHub clone (no github.com origin), building from source"
        return 1
    }
    asset="$APP-$ARCH-unknown-linux-musl.tar.gz"
    TMP=$(mktemp -d)
    no_release="no release with $asset in $slug yet (push a v* tag and wait for GitHub Actions), building from source"

    if command -v gh >/dev/null 2>&1 && gh auth status >/dev/null 2>&1; then
        if [ "$VERSION" = latest ]; then
            set -- --repo "$slug"
        else
            set -- "$VERSION" --repo "$slug"
        fi
        say "downloading $asset ($VERSION) from $slug with gh"
        gh release download "$@" --pattern "$asset" --pattern "$asset.sha256" --dir "$TMP" 2>/dev/null || {
            warn "$no_release"
            return 1
        }
    else
        if [ "$VERSION" = latest ]; then
            base="https://github.com/$slug/releases/latest/download"
        else
            base="https://github.com/$slug/releases/download/$VERSION"
        fi
        say "downloading $asset ($VERSION) from github.com/$slug"
        if fetch "$base/$asset" "$TMP/$asset" && fetch "$base/$asset.sha256" "$TMP/$asset.sha256"; then
            :
        else
            warn "$no_release (a private repo needs: gh auth login)"
            return 1
        fi
    fi
    if command -v sha256sum >/dev/null 2>&1; then
        (cd "$TMP" && sha256sum -c "$asset.sha256" >/dev/null) || die "checksum mismatch for $asset"
    elif command -v shasum >/dev/null 2>&1; then
        (cd "$TMP" && shasum -a 256 -c "$asset.sha256" >/dev/null) || die "checksum mismatch for $asset"
    else
        die "cannot check the download: install sha256sum (coreutils) or use --from-source"
    fi
    tar -xzf "$TMP/$asset" -C "$TMP"
    put_binary "$TMP/$APP"
}

ensure_cargo() {
    command -v cargo >/dev/null 2>&1 && return 0
    if [ -x "$HOME/.cargo/bin/cargo" ]; then
        PATH="$HOME/.cargo/bin:$PATH"
        return 0
    fi
    if [ "$INSTALL_RUST" -ne 1 ] && [ -t 0 ]; then
        printf 'Rust is not installed. Install it with rustup now? [y/N] '
        read -r answer
        case "$answer" in y | Y | yes) INSTALL_RUST=1 ;; esac
    fi
    [ "$INSTALL_RUST" -eq 1 ] || die "cargo not found: rerun with --install-rust, or publish a release and install gh"
    command -v curl >/dev/null 2>&1 || die "curl is needed to install Rust"
    say "installing Rust (minimal profile) with rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --no-modify-path
    PATH="$HOME/.cargo/bin:$PATH"
}

build_from_source() {
    ensure_cargo
    say "building from source (this takes a minute)"
    cargo build --release --locked --manifest-path "$REPO_DIR/Cargo.toml"
    put_binary "$REPO_DIR/target/release/$APP"
}

check_docker() {
    sock=/var/run/docker.sock
    if [ ! -S "$sock" ]; then
        warn "Docker socket $sock not found: is Docker installed and running?"
    elif [ ! -w "$sock" ]; then
        warn "no access to $sock: run 'sudo usermod -aG docker $(id -un)' and log in again"
    fi
}

add_line_once() {
    file=$1
    line=$2
    mkdir -p "$(dirname -- "$file")"
    touch "$file"
    if grep -qF -- "$MARKER" "$file" || grep -qF -- "# added by $OLD_APP install.sh" "$file"; then
        return 1
    fi
    printf '\n%s\n%s\n' "$MARKER" "$line" >>"$file"
    return 0
}

remember_command() {
    [ "$NO_PATH" -eq 1 ] && return 0
    [ "$SYSTEM" -eq 1 ] && return 0

    user_shell=$(basename -- "${SHELL:-sh}")
    posix_line="export PATH=\"$BIN_DIR:\$PATH\""
    case "$user_shell" in
    zsh) rc="${ZDOTDIR:-$HOME}/.zshrc"; line=$posix_line ;;
    bash) rc="$HOME/.bashrc"; line=$posix_line ;;
    fish) rc="${XDG_CONFIG_HOME:-$HOME/.config}/fish/conf.d/$APP.fish"; line="fish_add_path -g $BIN_DIR" ;;
    *) rc="$HOME/.profile"; line=$posix_line ;;
    esac

    if add_line_once "$rc" "$line"; then
        say "added $BIN_DIR to PATH in $rc"
    fi
    if [ "$user_shell" != fish ] && [ "$rc" != "$HOME/.profile" ] && add_line_once "$HOME/.profile" "$posix_line"; then
        say "added $BIN_DIR to PATH in $HOME/.profile (login shells)"
    fi

    case ":$PATH:" in
    *":$BIN_DIR:"*) ;;
    *) PATH_HINT="open a new terminal or run: exec $user_shell" ;;
    esac
}

install_schedule() {
    [ -n "$SERVICES" ] || die "--schedule needs --services \"name ...\""
    case "$SCHEDULE" in
    [0-2][0-9]:[0-5][0-9]) ;;
    *) die "--schedule must look like 03:00" ;;
    esac
    hour=${SCHEDULE%:*}
    minute=${SCHEDULE#*:}
    [ "$hour" -le 23 ] || die "--schedule hour must be 00-23"
    case "$KEEP_DAYS" in
    '' | *[!0-9]*) die "--keep-days must be a number" ;;
    esac
    case "$DEST$SERVICES" in
    *"'"*) die "--dest and --services must not contain a single quote" ;;
    esac

    mkdir -p "$CONFIG_DIR" "$STATE_DIR"
    (
        umask 077
        {
            printf 'DEST=%s\n' "'$DEST'"
            printf 'SERVICES=%s\n' "'$SERVICES'"
            printf 'KEEP_DAYS=%s\n' "$KEEP_DAYS"
        } >"$CONFIG_DIR/nightly.env"
    )

    nightly_dir="$HOME/.local/bin"
    mkdir -p "$nightly_dir"
    nightly="$nightly_dir/$APP-nightly"
    remove_old_schedule
    cat >"$nightly" <<EOF
#!/bin/sh
set -eu
. "$CONFIG_DIR/nightly.env"
mkdir -p "$STATE_DIR"
exec >>"$STATE_DIR/nightly.log" 2>&1
echo "=== \$(date '+%F %T') start"
status=0
"$BIN_DIR/$APP" backup --dest "\$DEST" --keep-days "\$KEEP_DAYS" \$SERVICES || status=\$?
"$BIN_DIR/$APP" verify --latest --notify "\$DEST" || status=1
if [ "\$(date +%u)" = 7 ]; then
    "$BIN_DIR/$APP" test-restore --latest "\$DEST" || status=1
fi
echo "=== \$(date '+%F %T') done, exit \$status"
exit \$status
EOF
    chmod 755 "$nightly"

    if systemctl --user show-environment >/dev/null 2>&1; then
        unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
        mkdir -p "$unit_dir"
        cat >"$unit_dir/$APP-nightly.service" <<EOF
[Unit]
Description=$APP nightly backup

[Service]
Type=oneshot
ExecStart=$nightly
EOF
        cat >"$unit_dir/$APP-nightly.timer" <<EOF
[Unit]
Description=$APP nightly backup at $SCHEDULE

[Timer]
OnCalendar=*-*-* $SCHEDULE:00
Persistent=true

[Install]
WantedBy=timers.target
EOF
        systemctl --user daemon-reload
        systemctl --user enable --now "$APP-nightly.timer" >/dev/null
        if command -v crontab >/dev/null 2>&1 && crontab -l 2>/dev/null | grep -q -- "$APP-nightly"; then
            crontab -l 2>/dev/null | grep -v -- "$APP-nightly" | crontab -
            say "removed the old cron line, the systemd timer replaces it"
        fi
        say "systemd timer enabled: systemctl --user list-timers $APP-nightly.timer"
        if [ "$(loginctl show-user "$(id -un)" -p Linger --value 2>/dev/null || echo no)" != yes ]; then
            warn "to run while you are logged out: sudo loginctl enable-linger $(id -un)"
        fi
    elif command -v crontab >/dev/null 2>&1; then
        line="$minute $hour * * * $nightly"
        { crontab -l 2>/dev/null | grep -v -- "$APP-nightly" || true; echo "$line"; } | crontab -
        say "cron entry added: $line"
    else
        die "neither systemd --user nor crontab is available; run $nightly from your scheduler"
    fi
    say "nightly backup of: $SERVICES -> $DEST (keep $KEEP_DAYS days), log: $STATE_DIR/nightly.log"
}

link_old_name() {
    user_old="$HOME/.local/bin/$OLD_APP"
    if [ "$SYSTEM" -eq 1 ] && [ -e "$user_old" ] && [ ! -L "$user_old" ]; then
        ln -sf "$BIN_DIR/$APP" "$user_old"
        say "$user_old now points to $BIN_DIR/$APP"
    fi
    old="$BIN_DIR/$OLD_APP"
    if [ -e "$old" ] && [ ! -L "$old" ]; then
        if [ "$SYSTEM" -eq 1 ]; then
            sudo ln -sf "$APP" "$old"
        else
            ln -sf "$APP" "$old"
        fi
        say "$OLD_APP was renamed to $APP; $old now points to it, so old scripts keep working"
    fi
}

remove_old_schedule() {
    unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
    if [ -f "$unit_dir/$OLD_APP-nightly.timer" ]; then
        systemctl --user disable --now "$OLD_APP-nightly.timer" >/dev/null 2>&1 || true
        rm -f "$unit_dir/$OLD_APP-nightly.timer" "$unit_dir/$OLD_APP-nightly.service"
        systemctl --user daemon-reload >/dev/null 2>&1 || true
        say "replaced the old $OLD_APP-nightly timer"
    fi
    if command -v crontab >/dev/null 2>&1 && crontab -l 2>/dev/null | grep -q -- "$OLD_APP-nightly"; then
        crontab -l 2>/dev/null | grep -v -- "$OLD_APP-nightly" | crontab -
        say "removed the old $OLD_APP-nightly cron line"
    fi
    rm -f "$HOME/.local/bin/$OLD_APP-nightly"
}

PATH_HINT=""
check_docker
if [ "$FROM_SOURCE" -eq 1 ] || ! download_release; then
    build_from_source
fi
say "installed $BIN_DIR/$APP"
link_old_name
remember_command

if [ -n "$SCHEDULE" ]; then
    install_schedule
fi

if [ -n "$PATH_HINT" ]; then
    say "done. To use the '$APP' command, $PATH_HINT"
else
    say "done. Run: $APP"
fi
