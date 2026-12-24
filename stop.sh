#!/usr/bin/env bash
# Stop Librarian container and optionally remove its Tailscale Serve route.
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
cd "$PROJECT_DIR"

if [[ -z "${ENV_FILE:-}" ]]; then
    ENV_FILE="$PROJECT_DIR/.env"
    # Settings can also be kept outside the checkout.
    [[ -f "$ENV_FILE" ]] || ENV_FILE="${XDG_CONFIG_HOME:-${HOME:-}/.config}/librarian/.env"
fi
CLI_PORT=""
CLI_TAILSCALE_PORT=""
CLI_USE_TAILSCALE=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --env-file)       ENV_FILE="$2"; shift 2 ;;
        --port)           CLI_PORT="$2"; shift 2 ;;
        --tailscale-port) CLI_TAILSCALE_PORT="$2"; shift 2 ;;
        --no-tailscale)   CLI_USE_TAILSCALE="0"; shift ;;
        *)                echo "Usage: $0 [--env-file FILE] [--port PORT] [--tailscale-port PORT] [--no-tailscale]" >&2; exit 1 ;;
    esac
done

load_env_defaults() {
    local file="$1"
    [[ -f "$file" ]] || return 0
    local line key val
    while IFS= read -r line || [[ -n "$line" ]]; do
        line="${line#"${line%%[![:space:]]*}"}"
        [[ -z "$line" || "$line" == \#* || "$line" != *=* ]] && continue
        key="${line%%=*}"
        val="${line#*=}"
        key="${key%"${key##*[![:space:]]}"}"
        if [[ "$val" =~ ^\"(.*)\"$ ]]; then
            val="${BASH_REMATCH[1]}"
        elif [[ "$val" =~ ^\'(.*)\'$ ]]; then
            val="${BASH_REMATCH[1]}"
        fi
        if [[ -z "${!key+x}" ]]; then
            export "$key=$val"
        fi
    done < "$file"
}

load_env_defaults "$ENV_FILE"

[[ -n "$CLI_PORT" ]]           && export LIBRARIAN_PORT="$CLI_PORT"
[[ -n "$CLI_TAILSCALE_PORT" ]] && export TAILSCALE_PORT="$CLI_TAILSCALE_PORT"
[[ -n "$CLI_USE_TAILSCALE" ]]  && export USE_TAILSCALE="$CLI_USE_TAILSCALE"

LIBRARIAN_PORT="${LIBRARIAN_PORT:-8085}"
TAILSCALE_PORT="${TAILSCALE_PORT:-$LIBRARIAN_PORT}"
USE_TAILSCALE="${USE_TAILSCALE:-auto}"

echo "==> Stopping Librarian container"
docker compose down

if [[ "$USE_TAILSCALE" != "0" && "$USE_TAILSCALE" != "false" && "$USE_TAILSCALE" != "no" ]] \
   && command -v tailscale >/dev/null 2>&1; then
    echo "==> Removing Tailscale Serve HTTPS :${TAILSCALE_PORT} route (if present)"
    sudo tailscale serve --https="${TAILSCALE_PORT}" off 2>/dev/null || true
fi
