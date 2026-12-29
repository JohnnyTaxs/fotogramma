# shellcheck shell=bash disable=SC2034
# The media sources Fotogramma ships, sourced by the build scripts.
#
# Every archive is checked against its SHA-256 before it is unpacked. To change
# a version: check FFmpeg's signature (https://ffmpeg.org/download.html, key
# FCF986EA15E6E293A5644F10B4322F04D67658D8) or the digest GitHub shows for the
# x265 asset, then write the new hash here. No other file names a version.
FFMPEG_VERSION="9.0.3"
FFMPEG_SHA256="ca9648b3add91f598ae8fecdddc18d8e58adc210efff22fd14a3ed39664aa7da"
FFMPEG_URL="https://ffmpeg.org/releases/ffmpeg-$FFMPEG_VERSION.tar.xz"
X265_VERSION="4.4"
X265_SHA256="b33b181351b004994cc02a92b4d24f389c2d666caf5edb8a96a43422e0989aee"
X265_URL="https://github.com/Multicorewareinc/x265/releases/download/$X265_VERSION/x265_$X265_VERSION.tar.gz"
# The changes build_x265.sh makes to that source. Raise it with every change
# there: a library built with other ones is built again.
X265_PATCHES="2"

# x265_is_built <prefix>: whether the library there has this version and patches.
x265_is_built() {
  [ -f "$1/lib/pkgconfig/x265.pc" ] &&
    [ "$(cat "$1/fotogramma-patches" 2>/dev/null)" = "$X265_VERSION-$X265_PATCHES" ]
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  else
    shasum -a 256 "$1" | cut -d ' ' -f 1
  fi
}

# fetch_source <url> <sha256> <archive>: download once, always verify.
fetch_source() {
  local url="$1" expected="$2" archive="$3" actual
  if [ ! -f "$archive" ]; then
    echo "Downloading $url ..."
    curl -fL --proto '=https' --retry 5 --retry-all-errors -o "$archive.part" "$url"
    mv "$archive.part" "$archive"
  fi
  actual="$(sha256_of "$archive")"
  if [ "$actual" != "$expected" ]; then
    rm -f "$archive"
    echo "Checksum mismatch for $url: expected $expected, got $actual" >&2
    return 1
  fi
}

# collect_sources <vendor>: the archives and licences that must travel with the
# binaries (GPL v2 section 3; see deployment/licenses.py).
collect_sources() {
  local vendor="$1"
  mkdir -p "$vendor/licenses" "$vendor/sources"
  cp "$SRC/COPYING.GPLv2" "$vendor/licenses/FFmpeg-COPYING.GPLv2.txt"
  cp "$SRC/COPYING.LGPLv2.1" "$vendor/licenses/FFmpeg-COPYING.LGPLv2.1.txt"
  cp "$SRC/LICENSE.md" "$vendor/licenses/FFmpeg-LICENSE.md"
  cp "$WORK/x265_$X265_VERSION/COPYING" "$vendor/licenses/x265-COPYING.txt"
  cp "$WORK/ffmpeg-$FFMPEG_VERSION.tar.xz" "$WORK/x265_$X265_VERSION.tar.gz" "$vendor/sources/"
}
