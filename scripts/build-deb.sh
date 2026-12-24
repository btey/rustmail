#!/usr/bin/env bash
set -euo pipefail

project_dir="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
build_dir="$project_dir/target/deb"
package_root="$build_dir/debian/rustmail"
version="$(sed -n '/^\[package\]$/,/^\[/s/^version = "\([^"]*\)"/\1/p' "$project_dir/Cargo.toml" | head -n 1)"
# Debian sorts ~beta before the final version. A hyphen means a Debian revision.
version="${version/-/\~}"
# The package is built for the machine it runs on: x86_64 gives amd64 (the
# release), aarch64 gives arm64.
case "$(uname -m)" in
  x86_64) deb_arch=amd64; pdfium_target=linux-x64 ;;
  aarch64|arm64) deb_arch=arm64; pdfium_target=linux-arm64 ;;
  *) printf 'Unsupported architecture %s.\n' "$(uname -m)" >&2; exit 1 ;;
esac
output_path="$build_dir/rustmail_${version}_${deb_arch}.deb"

if [[ -z "$version" ]]; then
  printf 'Could not read the package version from Cargo.toml.\n' >&2
  exit 1
fi

app_features="${RUSTMAIL_APP_FEATURES:-}"
build_args=(--locked --bin rustmail --manifest-path "$project_dir/Cargo.toml" --release --no-default-features --features remote-content,gpu-renderer)
if [[ -n "$app_features" ]]; then
  build_args+=(--features "$app_features")
fi
if [[ "${RUSTMAIL_SKIP_BUILD:-0}" == "1" ]]; then
  if [[ ! -x "$project_dir/target/release/rustmail" ]]; then
    printf 'RUSTMAIL_SKIP_BUILD=1 requires an existing release executable.\n' >&2
    exit 1
  fi
else
  cargo build "${build_args[@]}"
fi

rm -rf "$package_root"
mkdir -p \
  "$package_root/DEBIAN" \
  "$package_root/usr/bin" \
  "$package_root/usr/share/applications" \
  "$package_root/usr/share/doc/rustmail/inter" \
  "$package_root/usr/share/doc/rustmail/jetbrains-mono" \
  "$package_root/usr/share/icons/hicolor/512x512/apps" \
  "$package_root/usr/share/icons/hicolor/scalable/apps" \
  "$package_root/usr/share/metainfo"

install -m755 "$project_dir/target/release/rustmail" \
  "$package_root/usr/bin/rustmail"
python3 "$project_dir/scripts/stage-pdfium.py" "$pdfium_target" "$package_root/usr/lib/rustmail"
python3 "$project_dir/scripts/test-pdf-preview.py" "$package_root/usr/bin/rustmail"
python3 "$project_dir/scripts/stage-linux-metadata.py" "$package_root"
install -m644 "$project_dir/resources/app-icon/rustmail-masked-512.png" \
  "$package_root/usr/share/icons/hicolor/512x512/apps/org.rustmail.mail.png"
install -m644 "$project_dir/resources/app-icon/rustmail-masked.svg" \
  "$package_root/usr/share/icons/hicolor/scalable/apps/org.rustmail.mail.svg"
install -m644 "$project_dir/LICENSE" \
  "$package_root/usr/share/doc/rustmail/LICENSE"
cp -R "$project_dir/LICENSES" "$package_root/usr/share/doc/rustmail/LICENSES"
install -m644 "$project_dir/NOTICE.md" \
  "$package_root/usr/share/doc/rustmail/NOTICE.md"
install -m644 "$project_dir/THIRD_PARTY_NOTICES.md" \
  "$package_root/usr/share/doc/rustmail/THIRD_PARTY_NOTICES.md"
for family in inter jetbrains-mono; do
  install -m644 "$project_dir/resources/fonts/$family/OFL.txt" \
    "$package_root/usr/share/doc/rustmail/$family/OFL.txt"
  install -m644 "$project_dir/resources/fonts/$family/README.md" \
    "$package_root/usr/share/doc/rustmail/$family/README.md"
done

# Derive directly linked ABI dependencies from the staged ELF using Debian's
# package tooling. Slint/winit discovers its display and font libraries with
# dlopen, so those runtime packages remain explicit alongside the generated
# shlibs substitution.
sed -e "s/^Architecture: amd64$/Architecture: $deb_arch/" "$project_dir/resources/debian/source-control.in" > "$build_dir/debian/control"
shlib_substitution="$(
  cd "$build_dir"
  dpkg-shlibdeps -O -edebian/rustmail/usr/bin/rustmail -edebian/rustmail/usr/lib/rustmail/libpdfium.so
)"
runtime_dependencies="${shlib_substitution#shlibs:Depends=}"
runtime_dependencies+=", libfontconfig1, libwayland-client0, libx11-6, libx11-xcb1, libxkbcommon0, libxkbcommon-x11-0, hicolor-icon-theme, xdg-utils"
sed \
  -e "s/@VERSION@/$version/g" \
  -e "s/@DEPENDS@/$runtime_dependencies/g" \
  -e "s/^Architecture: amd64$/Architecture: $deb_arch/" \
  "$project_dir/resources/debian/control.in" \
  > "$package_root/DEBIAN/control"

dpkg-deb --root-owner-group --build "$package_root" "$output_path"
printf 'Built %s\n' "$output_path"
