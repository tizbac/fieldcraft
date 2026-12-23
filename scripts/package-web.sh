#!/usr/bin/env bash
# Package the browser app as dist/release/fieldcraft-web-<version>.zip with SHA256SUMS.txt.
# Usage: scripts/package-web.sh [--skip-build]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="$(awk '
  /^\[/ { in_pkg = ($0 == "[workspace.package]"); next }
  in_pkg && $1 == "version" { gsub(/[" ]/, "", $3); print $3; exit }
' Cargo.toml)"
[[ -n "$VERSION" ]] || { echo "error: could not read workspace version" >&2; exit 1; }

if [[ "${1:-}" != "--skip-build" ]]; then
  (cd apps/fieldcraft-web && PATH="${PATH}:$HOME/.local/bin" CARGO_PROFILE_RELEASE_DEBUG=false trunk build --release)
fi
SITE="$ROOT/dist/web"
[[ -f "$SITE/index.html" ]] || { echo "error: $SITE/index.html is missing; run trunk build --release" >&2; exit 1; }
if grep -Eq '(src|href)="/[^/]' "$SITE/index.html"; then
  echo "error: $SITE/index.html has root-absolute URLs; it would break under /craft/fieldcraft/" >&2
  exit 1
fi

DIST="$ROOT/dist/release"
NAME="fieldcraft-web-$VERSION"
WORK="$ROOT/target/web-package"
rm -rf "$WORK"
mkdir -p "$WORK/$NAME" "$DIST"
cp -R "$SITE/." "$WORK/$NAME/"
for f in NOTICE LICENSE-MIT LICENSE-APACHE THIRD-PARTY-LICENSES.txt; do
  [[ -f "$ROOT/$f" ]] && cp "$ROOT/$f" "$WORK/$NAME/"
done
rm -f "$DIST/$NAME.zip" "$DIST/SHA256SUMS.txt"
(cd "$WORK" && zip -qr9 "$DIST/$NAME.zip" "$NAME")
(cd "$DIST" && sha256sum "$NAME.zip" > SHA256SUMS.txt)
echo "wrote $DIST/$NAME.zip"
ls -lh "$DIST/$NAME.zip"
