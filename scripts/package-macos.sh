#!/usr/bin/env bash
set -euo pipefail
trap 'status=$?; printf "macOS packaging failed at line %s: %s\n" "$LINENO" "$BASH_COMMAND" >&2; exit "$status"' ERR

project_dir="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
binary_path="${1:-$project_dir/target/release/rustmail}"
output_dir="${2:-$project_dir/target/macos}"
architecture="${3:-$(uname -m)}"
case "$architecture" in
  arm64|aarch64)
    asset_architecture="arm64"
    pdfium_target="mac-arm64"
    ;;
  x64|x86_64|amd64)
    asset_architecture="x64"
    pdfium_target="mac-x64"
    ;;
  *)
    printf 'Unsupported macOS architecture: %s\n' "$architecture" >&2
    exit 1
    ;;
esac
app_dir="$output_dir/Rustmail.app"
archive_path="$output_dir/rustmail-macos-$asset_architecture"

if [[ ! -x "$binary_path" ]]; then
  printf 'Missing release binary: %s\n' "$binary_path" >&2
  exit 1
fi

rm -rf "$app_dir"
mkdir -p \
  "$app_dir/Contents/MacOS" \
  "$app_dir/Contents/Frameworks" \
  "$app_dir/Contents/Library/LaunchAgents" \
  "$app_dir/Contents/Resources/Licenses/Rustmail" \
  "$app_dir/Contents/Resources/Licenses/Inter" \
  "$app_dir/Contents/Resources/Licenses/JetBrains Mono" \
  "$app_dir/Contents/Resources/Licenses/Noto Emoji" \
  "$app_dir/Contents/Resources/Licenses/PDFium"
cp "$binary_path" "$app_dir/Contents/MacOS/rustmail"
# Registered with Login Items through SMAppService for "Start automatically".
cp "$project_dir/platform/macos/org.rustmail.mail.login.plist" \
  "$app_dir/Contents/Library/LaunchAgents/org.rustmail.mail.login.plist"
plutil -lint "$app_dir/Contents/Library/LaunchAgents/org.rustmail.mail.login.plist"

python3 "$project_dir/scripts/stage-pdfium.py" \
  "$pdfium_target" "$app_dir/Contents/Frameworks" \
  --licenses-destination "$app_dir/Contents/Resources/Licenses/PDFium"
chmod 0755 "$app_dir/Contents/Frameworks/libpdfium.dylib"

icon_source="$project_dir/resources/app-icon/rustmail-masked.png"
iconset_dir="$output_dir/Rustmail.iconset"
rm -rf "$iconset_dir"
mkdir -p "$iconset_dir"
sips -z 16 16 "$icon_source" --out "$iconset_dir/icon_16x16.png" >/dev/null
sips -z 32 32 "$icon_source" --out "$iconset_dir/icon_16x16@2x.png" >/dev/null
sips -z 32 32 "$icon_source" --out "$iconset_dir/icon_32x32.png" >/dev/null
sips -z 64 64 "$icon_source" --out "$iconset_dir/icon_32x32@2x.png" >/dev/null
sips -z 128 128 "$icon_source" --out "$iconset_dir/icon_128x128.png" >/dev/null
sips -z 256 256 "$icon_source" --out "$iconset_dir/icon_128x128@2x.png" >/dev/null
sips -z 256 256 "$icon_source" --out "$iconset_dir/icon_256x256.png" >/dev/null
sips -z 512 512 "$icon_source" --out "$iconset_dir/icon_256x256@2x.png" >/dev/null
sips -z 512 512 "$icon_source" --out "$iconset_dir/icon_512x512.png" >/dev/null
cp "$icon_source" "$iconset_dir/icon_512x512@2x.png"
iconutil -c icns "$iconset_dir" -o "$app_dir/Contents/Resources/Rustmail.icns"
rm -rf "$iconset_dir"

cp "$project_dir/LICENSE" "$app_dir/Contents/Resources/Licenses/Rustmail/LICENSE"
cp -R "$project_dir/LICENSES" "$app_dir/Contents/Resources/Licenses/Rustmail/LICENSES"
cp "$project_dir/NOTICE.md" \
  "$app_dir/Contents/Resources/Licenses/Rustmail/NOTICE.md"
cp "$project_dir/THIRD_PARTY_NOTICES.md" \
  "$app_dir/Contents/Resources/Licenses/Rustmail/THIRD_PARTY_NOTICES.md"
cp "$project_dir"/resources/fonts/inter/{OFL.txt,README.md} \
  "$app_dir/Contents/Resources/Licenses/Inter/"
cp "$project_dir"/resources/fonts/jetbrains-mono/{OFL.txt,README.md} \
  "$app_dir/Contents/Resources/Licenses/JetBrains Mono/"
cp "$project_dir/resources/fonts/noto-emoji/OFL.txt" \
  "$app_dir/Contents/Resources/Licenses/Noto Emoji/OFL.txt"
cp "$project_dir/resources/fonts/noto-emoji/README.md" \
  "$app_dir/Contents/Resources/Licenses/Noto Emoji/README.md"

version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$project_dir/Cargo.toml" | head -1)"
native_version="${version%%-*}"
sed \
  -e "s/@VERSION@/$native_version/g" \
  "$project_dir/platform/macos/Info.plist.in" > "$app_dir/Contents/Info.plist"

# Sign nested code before the containing app. Distribution signing and
# notarization replace these ad-hoc identities when Apple credentials exist.
codesign --force --sign - "$app_dir/Contents/Frameworks/libpdfium.dylib"
# Hardened runtime: no debugger attaching, no injected DYLD_* libraries.
# Library validation stays off while the signatures are ad hoc, because PDFium
# has no Team ID to match; drop that entitlement once both are signed with one.
codesign --force --options runtime \
  --entitlements "$project_dir/platform/macos/entitlements.plist" \
  --sign - "$app_dir"
if [[ "${RUSTMAIL_PACKAGE_CROSS:-}" == 1 ]]; then
  # The program was built for another architecture than this machine's and
  # cannot be started here.
  printf 'Skipping the PDF preview run: the program is built for %s.\n' "$asset_architecture"
else
  python3 "$project_dir/scripts/test-pdf-preview.py" "$app_dir/Contents/MacOS/rustmail"
fi

mkdir -p "$output_dir"
ditto -c -k --sequesterRsrc --keepParent "$app_dir" "$archive_path.zip"
printf 'Built %s\n' "$archive_path.zip"

# Use a separate source folder so the disk image contains only the app and the
# usual Applications shortcut, not the ZIP or a previous disk image.
staging="$output_dir/dmg-staging"
rm -rf "$staging"
mkdir -p "$staging"
ditto "$app_dir" "$staging/Rustmail.app"
ln -s /Applications "$staging/Applications"
for attempt in 1 2 3; do
  if details="$(hdiutil create -volname "Rustmail" -srcfolder "$staging" -ov -format UDZO "$archive_path.dmg" 2>&1)"; then
    printf '%s\n' "$details"
    break
  else
    status=$?
    printf '%s\n' "$details" >&2
    if [[ "$details" != *"Resource busy"* || "$attempt" == 3 ]]; then
      exit "$status"
    fi
    printf 'Disk image service is busy; retrying attempt %s of 3.\n' "$((attempt + 1))" >&2
    sleep 5
  fi
done
hdiutil verify "$archive_path.dmg"
test -s "$archive_path.zip"
test -s "$archive_path.dmg"
codesign --verify --deep --strict "$app_dir"
rm -rf "$staging"
printf 'Built %s\n' "$archive_path.dmg"
