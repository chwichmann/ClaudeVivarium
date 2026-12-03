#!/usr/bin/env bash
# Show the Claude Code sessions of a server in this computer's screensaver (run on Linux or macOS,
# on the computer with the screensaver).
#
#   ./setup-remote.sh <ssh-host> <claude-user> [--binary PATH]
#   ./setup-remote.sh sunserver netdocs-agent
#
# <ssh-host>     how you reach the server today (a name from ~/.ssh/config)
# <claude-user>  the user the Claude sessions run as on the server
# --binary PATH  the Linux program to install there (default: this computer's installed one; the
#                server must then have the same processor type)
#
# Two cases:
#  * Claude runs as the user you log in as: that user's authorized_keys gets a key that can only run
#      claude-vivarium-rs sessions --stream
#  * Claude runs as another user (e.g. a service user without login) - needs sudo once, for the setup:
#      - the system service claude-vivarium-share@<claude-user> runs as that user (no login needed) and
#        keeps the session state in /run/claude-vivarium/<claude-user>/sessions.json, readable only
#        by the group claude-vivarium
#      - your login user joins that group, and its authorized_keys gets a key that can only run
#          claude-vivarium-rs sessions --follow /run/claude-vivarium
#        (all users shared on this server; run the script again for a further user)
# The key (~/.ssh/claude_vivarium_ed25519, no passphrase - the screensaver cannot ask for one) gives
# no shell, no forwarding and no terminal. Finally the script tests the connection and adds the host
# to [remote] in this computer's settings.
set -euo pipefail

HOST="${1:-}"; CUSER="${2:-}"
shift 2 2>/dev/null || true
BINARY=""; ARCH_CHECK=yes
while [ $# -gt 0 ]; do
    case "$1" in
        --binary) BINARY="$2"; ARCH_CHECK=no; shift 2 ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done
if [ -z "$HOST" ] || [ -z "$CUSER" ]; then
    sed -n '2,11p' "$0" | sed 's/^# \{0,1\}//'
    exit 2
fi
case "$CUSER" in *[!a-z0-9._-]*) echo "unusual user name '$CUSER'" >&2; exit 2 ;; esac
HERE="$(cd "$(dirname "$0")" && pwd)"
UNIT="$HERE/claude-vivarium-share@.service"
KEY="$HOME/.ssh/claude_vivarium_ed25519"
BIN=/usr/local/bin/claude-vivarium-rs

if [ -z "$BINARY" ]; then
    BINARY="$(command -v claude-vivarium-rs || true)"
    [ -z "$BINARY" ] && [ -x "$HOME/.local/bin/claude-vivarium-rs" ] && BINARY="$HOME/.local/bin/claude-vivarium-rs"
fi
[ -n "$BINARY" ] && [ -f "$BINARY" ] || { echo "no claude-vivarium-rs found - give it with --binary PATH" >&2; exit 1; }

LOGIN="$(ssh -G "$HOST" | awk '$1=="user"{print $2; exit}')"
echo "server: $HOST - you log in as $LOGIN, Claude runs as $CUSER"
if [ "$LOGIN" = "$CUSER" ]; then MODE=direct; else MODE=service; fi
if [ "$ARCH_CHECK" = yes ] && [ "$(uname -m)" != "$(ssh "$HOST" uname -m)" ]; then
    echo "the server's processor type differs from this computer's - give a matching build with --binary" >&2
    exit 1
fi
if ssh "$HOST" sudo -n true 2>/dev/null; then SUDO="sudo -n"; else SUDO=""; fi
if [ "$MODE" = service ]; then
    [ -n "$SUDO" ] || { echo "$LOGIN needs sudo on $HOST for the setup (Claude runs as another user)" >&2; exit 1; }
    [ -f "$UNIT" ] || { echo "missing $UNIT" >&2; exit 1; }
fi

# --- 1. key
if [ ! -f "$KEY" ]; then
    ssh-keygen -q -t ed25519 -N "" -C "claude-vivarium@$(hostname)" -f "$KEY"
    echo "created $KEY"
fi
PUB="$(cat "$KEY.pub")"

# --- 2. program (into /usr/local/bin, or without sudo into ~/.local/bin)
TMP="/tmp/claude-vivarium-rs.$$"
scp -q "$BINARY" "$HOST:$TMP"
if [ -n "$SUDO" ]; then
    ssh "$HOST" "$SUDO install -m 755 $TMP $BIN; rm -f $TMP"
else
    BIN="$(ssh "$HOST" 'echo $HOME')/.local/bin/claude-vivarium-rs"
    ssh "$HOST" "mkdir -p ~/.local/bin && install -m 755 $TMP $BIN; rm -f $TMP"
fi
ssh "$HOST" "$BIN sessions >/dev/null" || { echo "$BIN does not run on $HOST" >&2; exit 1; }
echo "installed $BIN on $HOST"

# --- 3. service (only when Claude runs as another user)
if [ "$MODE" = service ]; then
    scp -q "$UNIT" "$HOST:$TMP.service"
    ssh "$HOST" "set -e
        $SUDO install -m 644 $TMP.service /etc/systemd/system/claude-vivarium-share@.service; rm -f $TMP.service
        getent group claude-vivarium >/dev/null || $SUDO groupadd --system claude-vivarium
        $SUDO usermod -aG claude-vivarium $LOGIN
        $SUDO systemctl daemon-reload
        $SUDO systemctl enable -q claude-vivarium-share@$CUSER
        $SUDO systemctl restart claude-vivarium-share@$CUSER
        for i in 1 2 3 4 5 6 7 8 9 10; do [ -e /run/claude-vivarium/$CUSER/sessions.json ] && break; sleep 1; done
        $SUDO systemctl is-active -q claude-vivarium-share@$CUSER"
    echo "service claude-vivarium-share@$CUSER runs on $HOST"
    FORCED="$BIN sessions --follow /run/claude-vivarium"
else
    FORCED="$BIN sessions --stream"
fi

# --- 4. the limited key in the login user's authorized_keys (an older line of this key is replaced)
LINE="restrict,command=\"$FORCED\" $PUB"
KEYBODY="$(printf '%s' "$PUB" | awk '{print $2}')"
# (safe: a backup first, and the new file must hold every other line before it replaces the old one)
printf '%s\n' "$LINE" | ssh "$HOST" "set -e; umask 077; mkdir -p ~/.ssh; f=~/.ssh/authorized_keys; touch \$f
    read -r line; cp -p \$f \$f.bak-claude-vivarium
    keep=\$(grep -cvF '$KEYBODY' \$f || true)
    { grep -vF '$KEYBODY' \$f || true; printf '%s\n' \"\$line\"; } > \$f.new
    if [ \$(wc -l < \$f.new) -eq \$((keep + 1)) ]; then mv \$f.new \$f
    else rm -f \$f.new; echo 'authorized_keys left unchanged' >&2; exit 1; fi"
echo "key added for $LOGIN on $HOST (can only run: $FORCED)"

# --- 5. test and settings
LINE1="$(ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o IdentitiesOnly=yes -i "$KEY" "$HOST" 2>&1 | head -n 1 || true)"
case "$LINE1" in
    *'"sessions"'*) echo "test: ok - $(printf '%s' "$LINE1" | grep -o '"tool_events"' | wc -l | tr -d ' ') session(s)" ;;
    *) echo "test failed: $LINE1" >&2; exit 1 ;;
esac

if [ "$(uname)" = Darwin ]; then CFG="$HOME/Library/Application Support/ClaudeVivarium/config.ini"
else CFG="${XDG_CONFIG_HOME:-$HOME/.config}/claude-vivarium/config.ini"; fi
mkdir -p "$(dirname "$CFG")"; touch "$CFG"
python3 - "$CFG" "$HOST" "~/.ssh/claude_vivarium_ed25519" <<'EOF'
import re, sys
path, target, key = sys.argv[1:]
lines = open(path).read().splitlines()
start = next((i for i, l in enumerate(lines) if l.strip() == "[remote]"), None)
if start is None:
    lines += ["", "[remote]", f"hosts = {target}", f"identity = {key}"]
else:
    end = next((i for i in range(start + 1, len(lines)) if lines[i].strip().startswith("[")), len(lines))
    def find(k):
        return next((i for i in range(start + 1, end) if re.match(rf"\s*{k}\s*[=:]", lines[i])), None)
    h = find("hosts")
    if h is None:
        lines.insert(start + 1, f"hosts = {target}")
        end += 1
    else:
        have = lines[h].split("=", 1)[1].replace(",", " ").split() if "=" in lines[h] else []
        if target not in have:
            have.append(target)
        lines[h] = "hosts = " + ", ".join(have)
    i = find("identity")
    if i is None:
        lines.insert(end, f"identity = {key}")
    else:
        lines[i] = f"identity = {key}"
open(path, "w").write("\n".join(lines) + "\n")
EOF
echo "settings: $CFG ([remote] hosts includes $HOST)"
echo "done - the next screensaver start shows the sessions of $CUSER on $HOST."
echo "check now:  claude-vivarium-rs sessions --remote"
