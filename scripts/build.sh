#!/usr/bin/env bash
#
# Build ExcelScry and collect the two deliverables:
#
#   dist/ExcelScry-portable/ExcelScry.exe   single-file portable executable
#   dist/ExcelScry-<version>-setup.exe      NSIS installer
#
# Run from anywhere; the script resolves the repository root itself.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

# The version is read from the manifest, never hardcoded here: a stale literal
# would silently mislabel the installer. scripts/bump_version.py keeps
# tauri.conf.json, Cargo.toml, Cargo.lock and the README in step.
# Updater artifacts are signed, so the bundler needs the private half of the key
# whose public half is in tauri.conf.json. The environment wins (CI passes it
# from a secret); otherwise the usual local location is used. The variable
# accepts either the key's contents or a path to the file.
if [[ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" && -f "$HOME/.tauri/ExcelScry.key" ]]; then
    export TAURI_SIGNING_PRIVATE_KEY="$HOME/.tauri/ExcelScry.key"
fi
if [[ -z "${TAURI_SIGNING_PRIVATE_KEY:-}" ]]; then
    echo "error: the updater signing key is missing, so this build would be unsigned." >&2
    echo "       Set TAURI_SIGNING_PRIVATE_KEY, or put the private key at" >&2
    echo "       ~/.tauri/ExcelScry.key. See \"Updates\" in README.md." >&2
    exit 1
fi

VERSION="$(sed -n 's/.*"version": *"\([^"]*\)".*/\1/p' src-tauri/tauri.conf.json 2>/dev/null | head -1)" || true
if [[ -z "$VERSION" ]]; then
    echo "error: no version found in src-tauri/tauri.conf.json" >&2
    echo "       (scripts/bump_version.py writes it, and reports when it is missing)" >&2
    exit 1
fi

echo "==> Building ExcelScry ${VERSION}"
cargo tauri build

BIN="src-tauri/target/release/ExcelScry.exe"
if [[ ! -f "$BIN" ]]; then
    echo "error: expected $BIN to exist after the build" >&2
    exit 1
fi

SETUP="$(find src-tauri/target/release/bundle/nsis -maxdepth 1 -name '*-setup.exe' -print -quit)"
if [[ -z "$SETUP" ]]; then
    echo "error: no NSIS installer was produced" >&2
    exit 1
fi

echo "==> Collecting artifacts into dist/"
rm -rf dist
mkdir -p dist/ExcelScry-portable
cp "$BIN" dist/ExcelScry-portable/ExcelScry.exe
cp README.md dist/ExcelScry-portable/README.md
mkdir -p dist/ExcelScry-portable/samples
cp samples/*.xlsx samples/*.xlsm samples/*.ods \
    samples/*.odt samples/*.odp samples/*.odg samples/*.md \
    dist/ExcelScry-portable/samples/ 2>/dev/null || true
cp -R samples/OKF-bundle dist/ExcelScry-portable/samples/ 2>/dev/null || true
cp "$SETUP" "dist/ExcelScry-${VERSION}-setup.exe"

echo
echo "Artifacts:"
ls -la dist/ExcelScry-portable/ExcelScry.exe "dist/ExcelScry-${VERSION}-setup.exe" |
    awk '{ printf "  %10.2f MB  %s\n", $5 / 1048576, $9 }'
echo
echo "The installer adds a 'Scry Excel File' context-menu entry and registers"
echo "ExcelScry with Windows' Default Apps page. On Windows 11 the menu entry"
echo "appears under 'Show more options'."
