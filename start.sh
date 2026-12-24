#!/usr/bin/env bash
# Start Librarian (Docker Compose) with full path/port parametrization and optional Tailscale Serve.
#
# Precedence (highest to lowest):
#   1. CLI flags (--calibre-dir, --data-dir, --port, --bind-ip, ...)
#   2. Caller environment variables (CALIBRE_DIR=... LIBRARIAN_PORT=... ./start.sh)
#   3. .env file: the one given with --env-file, else ./.env, else ~/.config/librarian/.env
#   4. Built-in defaults
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "$(readlink -f "$0")")" && pwd)"
cd "$PROJECT_DIR"

if [[ -z "${ENV_FILE:-}" ]]; then
    ENV_FILE="$PROJECT_DIR/.env"
    # Settings can also be kept outside the checkout.
    [[ -f "$ENV_FILE" ]] || ENV_FILE="${XDG_CONFIG_HOME:-${HOME:-}/.config}/librarian/.env"
fi
BUILD_FLAG="--build"

usage() {
    cat <<'EOF'
Usage: ./start.sh [OPTIONS]

Options:
  --env-file <FILE>         Path to .env file (default: ./.env, or else ~/.config/librarian/.env)
  --calibre-dir <DIR>       Host Calibre library directory (mounted :ro)
  --data-dir <DIR>          Host writable data directory
  --pdf-cache-dir <DIR>     Host converted PDF cache directory
  --cover-cache-dir <DIR>   Host cover cache directory
  --bind-ip <IP>            Host IP to bind (default: 127.0.0.1)
  --port <PORT>             Host HTTP port (default: 8085)
  --container-port <PORT>   Internal container HTTP port (default: 8080)
  --base-path <PREFIX>      Optional URL prefix (e.g. /books)
  --tailscale               Enable Tailscale Serve HTTPS route
  --no-tailscale            Disable Tailscale Serve HTTPS route
  --tailscale-port <PORT>   Tailscale HTTPS port (default: <LIBRARIAN_PORT>)
  --no-build                Start existing image without rebuilding
  -h, --help                Show this help
EOF
}

CLI_CALIBRE_DIR=""
CLI_DATA_DIR=""
CLI_PDF_CACHE_DIR=""
CLI_COVER_CACHE_DIR=""
CLI_BIND_IP=""
CLI_PORT=""
CLI_CONTAINER_PORT=""
CLI_BASE_PATH=""
CLI_USE_TAILSCALE=""
CLI_TAILSCALE_PORT=""

while [[ $# -gt 0 ]]; do
    case "$1" in
        --env-file)        ENV_FILE="$2"; shift 2 ;;
        --calibre-dir)     CLI_CALIBRE_DIR="$2"; shift 2 ;;
        --data-dir)        CLI_DATA_DIR="$2"; shift 2 ;;
        --pdf-cache-dir)   CLI_PDF_CACHE_DIR="$2"; shift 2 ;;
        --cover-cache-dir) CLI_COVER_CACHE_DIR="$2"; shift 2 ;;
        --bind-ip)         CLI_BIND_IP="$2"; shift 2 ;;
        --port)            CLI_PORT="$2"; shift 2 ;;
        --container-port)  CLI_CONTAINER_PORT="$2"; shift 2 ;;
        --base-path)       CLI_BASE_PATH="$2"; shift 2 ;;
        --tailscale)       CLI_USE_TAILSCALE="1"; shift ;;
        --no-tailscale)    CLI_USE_TAILSCALE="0"; shift ;;
        --tailscale-port)  CLI_TAILSCALE_PORT="$2"; shift 2 ;;
        --no-build)        BUILD_FLAG=""; shift ;;
        -h|--help)         usage; exit 0 ;;
        *)                 echo "Unknown option: $1" >&2; usage >&2; exit 1 ;;
    esac
done

# Load .env without overwriting variables already exported in the caller's environment.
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
        # Strip optional surrounding single or double quotes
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

[[ -n "$CLI_CALIBRE_DIR" ]]     && export CALIBRE_DIR="$CLI_CALIBRE_DIR"
[[ -n "$CLI_DATA_DIR" ]]        && export DATA_DIR="$CLI_DATA_DIR"
[[ -n "$CLI_PDF_CACHE_DIR" ]]   && export PDF_CACHE_DIR="$CLI_PDF_CACHE_DIR"
[[ -n "$CLI_COVER_CACHE_DIR" ]] && export COVER_CACHE_DIR="$CLI_COVER_CACHE_DIR"
[[ -n "$CLI_BIND_IP" ]]         && export LIBRARIAN_BIND_IP="$CLI_BIND_IP"
[[ -n "$CLI_PORT" ]]            && export LIBRARIAN_PORT="$CLI_PORT"
[[ -n "$CLI_CONTAINER_PORT" ]]  && export LIBRARIAN_CONTAINER_PORT="$CLI_CONTAINER_PORT"
[[ -n "$CLI_BASE_PATH" ]]       && export BASE_PATH="$CLI_BASE_PATH"
[[ -n "$CLI_USE_TAILSCALE" ]]   && export USE_TAILSCALE="$CLI_USE_TAILSCALE"
[[ -n "$CLI_TAILSCALE_PORT" ]]  && export TAILSCALE_PORT="$CLI_TAILSCALE_PORT"

export LIBRARIAN_BIND_IP="${LIBRARIAN_BIND_IP:-127.0.0.1}"
export LIBRARIAN_PORT="${LIBRARIAN_PORT:-8085}"
export LIBRARIAN_CONTAINER_PORT="${LIBRARIAN_CONTAINER_PORT:-8080}"
export LIBRARIAN_CONTAINER_NAME="${LIBRARIAN_CONTAINER_NAME:-librarian}"
export CALIBRE_DIR="${CALIBRE_DIR:-$PROJECT_DIR/calibre}"
export DATA_DIR="${DATA_DIR:-$PROJECT_DIR/data}"
export PDF_CACHE_DIR="${PDF_CACHE_DIR:-$DATA_DIR/pdf-cache}"
export COVER_CACHE_DIR="${COVER_CACHE_DIR:-$DATA_DIR/cover-cache}"
export PUID="${PUID:-$(id -u)}"
export PGID="${PGID:-$(id -g)}"
export USE_TAILSCALE="${USE_TAILSCALE:-auto}"
export TAILSCALE_PORT="${TAILSCALE_PORT:-$LIBRARIAN_PORT}"

if [[ ! -d "$CALIBRE_DIR" ]]; then
    echo "ERROR: CALIBRE_DIR does not exist: $CALIBRE_DIR" >&2
    echo "Set CALIBRE_DIR in $ENV_FILE or pass --calibre-dir <DIR>." >&2
    exit 1
fi
if [[ ! -r "$CALIBRE_DIR/metadata.db" ]]; then
    echo "WARN: $CALIBRE_DIR/metadata.db is not readable; Librarian will start in degraded state." >&2
fi

mkdir -p "$DATA_DIR" "$PDF_CACHE_DIR" "$COVER_CACHE_DIR"

PROBE_HOST="$LIBRARIAN_BIND_IP"
if [[ "$PROBE_HOST" == "0.0.0.0" ]]; then
    PROBE_HOST="127.0.0.1"
fi
LOCAL_URL="http://${PROBE_HOST}:${LIBRARIAN_PORT}"

echo "==> Starting ${LIBRARIAN_CONTAINER_NAME} on ${LIBRARIAN_BIND_IP}:${LIBRARIAN_PORT}"
echo "    Calibre library: ${CALIBRE_DIR} (:ro)"
echo "    Data directory:  ${DATA_DIR}"
if [[ -n "$BUILD_FLAG" ]]; then
    docker compose up -d --build
else
    docker compose up -d
fi

echo "==> Waiting for Librarian healthcheck (${LOCAL_URL}/healthz)"
for _ in $(seq 1 30); do
    if curl -fsS -o /dev/null "${LOCAL_URL}/healthz"; then
        break
    fi
    sleep 1
done
curl -fsS -o /dev/null "${LOCAL_URL}/healthz" || {
    echo "ERROR: Librarian did not become healthy; check: docker logs ${LIBRARIAN_CONTAINER_NAME}" >&2
    exit 1
}

want_tailscale=false
case "${USE_TAILSCALE}" in
    1|true|yes) want_tailscale=true ;;
    0|false|no) want_tailscale=false ;;
    auto)
        if command -v tailscale >/dev/null 2>&1 && tailscale status >/dev/null 2>&1; then
            want_tailscale=true
        fi
        ;;
    *)
        echo "ERROR: invalid USE_TAILSCALE='${USE_TAILSCALE}' (expected 1, 0, or auto)" >&2
        exit 1
        ;;
esac

if [[ "$want_tailscale" == "true" ]]; then
    echo "==> Exposing via Tailscale Serve (HTTPS :${TAILSCALE_PORT} -> ${LOCAL_URL})"
    sudo tailscale serve --bg --https="${TAILSCALE_PORT}" "${LOCAL_URL}"
    echo
    tailscale serve status
else
    echo "==> Ready at ${LOCAL_URL}${BASE_PATH:-/}"
fi
