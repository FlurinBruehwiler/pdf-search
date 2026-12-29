#!/usr/bin/env bash
# Puts the finished release build into "PDF Search.app" in the given folder.
set -euo pipefail
out="${1:?name a folder for the app}"
cd "$(dirname "$0")/.."

contents="$out/PDF Search.app/Contents"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"
mkdir -p "$contents/MacOS" "$contents/Resources"
cp target/release/pdf-search "$contents/MacOS/"
sips -s format icns assets/icon.png --out "$contents/Resources/icon.icns" >/dev/null
cat > "$contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>PDF Search</string>
  <key>CFBundleIdentifier</key><string>local.pdf-search</string>
  <key>CFBundleExecutable</key><string>pdf-search</string>
  <key>CFBundleIconFile</key><string>icon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
EOF
# Signed without a certificate, which Apple silicon needs to run it at all.
codesign --force --sign - "$out/PDF Search.app"
