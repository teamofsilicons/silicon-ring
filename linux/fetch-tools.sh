#!/usr/bin/env bash
# Fetches the three tools that linux/package.sh needs for the AppImage, and checks each one.
#
#   linux/fetch-tools.sh ARCH FOLDER        ARCH is x86_64 or aarch64
#
# A tool that is already in FOLDER with the right checksum is not fetched again. The file server
# sometimes answers 503 for a moment, so a download is tried up to six times. For a new version,
# change its address and its checksums together.
set -euo pipefail

arch="${1:?ARCH is missing}"
folder="${2:?FOLDER is missing}"
case "$arch" in
  x86_64)
    linuxdeploy=c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d
    appimagetool=ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 ;;
  aarch64)
    linuxdeploy=620095110d693282b8ebeb244a95b5e911cf8f65f76c88b4b47d16ae6346fcff
    appimagetool=f0837e7448a0c1e4e650a93bb3e85802546e60654ef287576f46c71c126a9158 ;;
  *) echo "no tools for $arch" >&2; exit 2 ;;
esac

good() { # checksum, file
  [ -f "$2" ] && [ "$(sha256sum < "$2" | cut -d ' ' -f 1)" = "$1" ]
}

fetch() { # name, checksum, address
  local file="$folder/$1"
  if ! good "$2" "$file"; then
    curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -o "$file" "$3"
    good "$2" "$file" || { echo "$1 does not have the expected checksum" >&2; rm -f "$file"; exit 1; }
  fi
  chmod +x "$file"
  echo "$1 is ready"
}

mkdir -p "$folder"
fetch linuxdeploy "$linuxdeploy" \
  "https://github.com/linuxdeploy/linuxdeploy/releases/download/1-alpha-20251107-1/linuxdeploy-$arch.AppImage"
fetch linuxdeploy-plugin-gtk.sh b0f4cbc684a0103a9651f0955b635eaea0096b3a66c0f5a2c2aa337960375171 \
  "https://raw.githubusercontent.com/linuxdeploy/linuxdeploy-plugin-gtk/7a3fbc31a9e5075073ff8790f26effbac5f84453/linuxdeploy-plugin-gtk.sh"
fetch appimagetool "$appimagetool" \
  "https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-$arch.AppImage"
