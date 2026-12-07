#!/usr/bin/env bash
# Build the macOS Computer Use helper (third_party/dsh-cua-macos, vendored from DeepSeek Harness, MIT) into
# build/cua/DataPilot Computer Use.app, signed with hardened runtime. build_mac.sh copies it to Contents/Helpers.
#   DP_SIGN_ID  signing identity (default: first Developer ID / Apple Development identity, else ad-hoc)
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SRC="$ROOT/third_party/dsh-cua-macos"
SCRATCH="$ROOT/build/cua-scratch"
OUT="$ROOT/build/cua"
APP="$OUT/DataPilot Computer Use.app"
xcrun swift build --package-path "$SRC" --scratch-path "$SCRATCH" --configuration release --product datapilot-cua
SIGN_ID="${DP_SIGN_ID:-$(security find-identity -v -p codesigning 2>/dev/null | grep -Eo '"(Developer ID Application|Apple Development)[^"]*"' | head -1 | tr -d '"' || true)}"
SIGN_ID="${SIGN_ID:--}"
STAGE="$OUT/.stage"
rm -rf "$STAGE" && mkdir -p "$STAGE/DataPilot Computer Use.app/Contents/MacOS" "$STAGE/DataPilot Computer Use.app/Contents/Resources"
S="$STAGE/DataPilot Computer Use.app"
cp "$SCRATCH/release/datapilot-cua" "$S/Contents/MacOS/datapilot-cua"
cp "$SRC/Info.plist" "$S/Contents/Info.plist"
for f in ComputerUse.icns LICENSE LICENSE.cua-driver LICENSE.computer-use-icon; do cp "$SRC/$f" "$S/Contents/Resources/$f"; done
codesign --force --sign "$SIGN_ID" --options runtime --timestamp=none "$S"
codesign --verify --strict "$S"
# replace the previous build only after the new one is complete and signed
rm -rf "$APP" && mv "$S" "$APP" && rm -rf "$STAGE"
echo "Computer Use helper: $APP (signed with: $SIGN_ID)"
