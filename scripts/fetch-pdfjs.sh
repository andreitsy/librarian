#!/usr/bin/env bash
# Download prebuilt official Mozilla PDF.js viewer into static/pdfjs/ for native local development.
# (In Docker builds, Dockerfile Stage 2 fetches this automatically.)
set -euo pipefail

PROJECT_DIR="$(cd "$(dirname "$(readlink -f "$0")")/.." && pwd)"
PDFJS_VERSION="${PDFJS_VERSION:-4.10.38}"
DEST="${PDFJS_DIR:-$PROJECT_DIR/static/pdfjs}"

echo "==> Fetching Mozilla PDF.js v${PDFJS_VERSION} into ${DEST}"
tmp_zip="$(mktemp /tmp/pdfjs-XXXXXX.zip)"
trap 'rm -f "$tmp_zip"' EXIT

curl -fsSL "https://github.com/mozilla/pdf.js/releases/download/v${PDFJS_VERSION}/pdfjs-${PDFJS_VERSION}-dist.zip" -o "$tmp_zip"
rm -rf "$DEST"
mkdir -p "$DEST"
unzip -q "$tmp_zip" -d "$DEST"
echo "==> Done: ${DEST}/web/viewer.html"
