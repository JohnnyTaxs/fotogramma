#!/usr/bin/env bash
# Build a slim x265 for the packaged application (every platform).
#
# Distribution packages ship x265 with all three bit depths, which makes the
# combined library 16 MB on Ubuntu and 22 MB on MSYS2. The application only
# offers 8-bit and 10-bit output, so this script builds exactly those two,
# combines them into one shared library the way x265's own multilib build
# does, and leaves out the 12-bit and HDR10+ code.
#
# Usage:
#   deployment/ffmpeg/build_x265.sh [prefix]
#
# Must run on the target system (or inside MSYS2 UCRT64 on Windows) with
# cmake, a C++ compiler, nasm, and curl. On Windows it also needs git: x265's
# Version.cmake reads x265Version.txt through Git, and without it the release
# tag stays empty and the resource-compiler configuration fails.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deployment/ffmpeg/versions.sh
. "$HERE/versions.sh"
VERSION="$X265_VERSION"
ROOT="$(cd "$HERE/../.." && pwd)"
WORK="${FOTOGRAMMA_FFMPEG_WORK:-$ROOT/deployment/vendor/rust/build}"
PREFIX="${1:-$WORK/x265-$VERSION}"
SRC="$WORK/x265_$VERSION"
BUILD="$WORK/x265-$VERSION-build"
JOBS="$(getconf _NPROCESSORS_ONLN 2>/dev/null || nproc 2>/dev/null || echo 4)"
COMMON=(
  -DCMAKE_BUILD_TYPE=Release
  -DENABLE_CLI=OFF
  -DENABLE_HDR10_PLUS=OFF
  -DENABLE_LIBNUMA=OFF
  -DENABLE_ASSEMBLY=ON
)

# The packaged toolchain must not carry a separate C++ runtime: linking it
# into the shared x265 library costs less than shipping libstdc++ (3 MB on
# Linux, 2.6 MB on Windows) next to it.
SHARED_LINK=()
case "$(uname -s)" in
  Linux | MINGW* | MSYS*)
    SHARED_LINK+=("-DCMAKE_SHARED_LINKER_FLAGS=-static-libstdc++ -static-libgcc")
    ;;
  Darwin)
    # An absolute install name, so that collect_macos.py finds the library.
    SHARED_LINK+=("-DCMAKE_INSTALL_NAME_DIR=$PREFIX/lib")
    ;;
esac

mkdir -p "$WORK"
fetch_source "$X265_URL" "$X265_SHA256" "$WORK/x265_$VERSION.tar.gz"
if [ ! -d "$SRC" ]; then
  tar -xf "$WORK/x265_$VERSION.tar.gz" -C "$WORK"
fi

# x265 reserves one number for each 16 pixels of width here, but its x86
# assembly writes 8 or 16 at a time: a video narrower than 64 pixels corrupts
# the memory and crashes the encoder (seen with 48x48 in 4.3 and 4.4). Room for
# one more round of writes is enough. Remove this once x265 does it.
LOOKAHEAD="$SRC/source/encoder/slicetype.cpp"
FIXED='m_scratch = X265_MALLOC(int, m_tld[0].widthInCU + 16);'
if ! grep -qF "$FIXED" "$LOOKAHEAD"; then
  sed 's/m_scratch = X265_MALLOC(int, m_tld\[0\]\.widthInCU);/m_scratch = X265_MALLOC(int, m_tld[0].widthInCU + 16);/' \
    "$LOOKAHEAD" > "$LOOKAHEAD.fixed"
  mv "$LOOKAHEAD.fixed" "$LOOKAHEAD"
  grep -qF "$FIXED" "$LOOKAHEAD" || {
    echo "The m_scratch fix no longer applies to x265 $VERSION: check whether it is still needed" >&2
    exit 1
  }
fi

# The same assembly also reads past the end of the rows of costs, which are as
# long as the video has blocks: there the plain C function does the work. It
# loses nothing on so few of them. 8 blocks are 128 pixels, on the safe side.
# The function is private to its file, so a second one makes it known outside.
COSTS="$SRC/source/common/pixel.cpp"
ARGUMENTS='int* dst, const uint16_t* propagateIn, const int32_t* intraCosts, const uint16_t* interCosts, const int32_t* invQscales, const double* fpsFactor, int len'
PLAIN="void plainPropagateCost($ARGUMENTS)"
CHOICE='(m_8x8Width < 8 ? plainPropagateCost : primitives.propagateCost)(m_scratch, propagateCost,'
if ! grep -qF "$PLAIN" "$COSTS"; then
  awk -v plain="$PLAIN" '
    { print }
    /^namespace X265_NS \{$/ {
      print plain
      print "{ estimateCUPropagateCost(dst, propagateIn, intraCosts, interCosts, invQscales, fpsFactor, len); }"
    }
  ' "$COSTS" > "$COSTS.fixed"
  mv "$COSTS.fixed" "$COSTS"
fi
if ! grep -qF "$PLAIN" "$LOOKAHEAD"; then
  awk -v plain="$PLAIN" -v choice="$CHOICE" '
    /^using namespace X265_NS;$/ { print "namespace X265_NS { " plain "; }" }
    {
      call = "primitives.propagateCost(m_scratch, propagateCost,"
      at = index($0, call)
      if (at) $0 = substr($0, 1, at - 1) choice substr($0, at + length(call))
      print
    }
  ' "$LOOKAHEAD" > "$LOOKAHEAD.fixed"
  mv "$LOOKAHEAD.fixed" "$LOOKAHEAD"
fi
# One function, one declaration, both calls, and no call left as it was.
if [ "$(grep -cF "$PLAIN" "$COSTS")" != 1 ] ||
  [ "$(grep -cF "$PLAIN;" "$LOOKAHEAD")" != 1 ] ||
  [ "$(grep -cF "$CHOICE" "$LOOKAHEAD")" != 2 ] ||
  grep -qF ' primitives.propagateCost(' "$LOOKAHEAD"; then
  echo "The propagateCost fix no longer applies to x265 $VERSION: check whether it is still needed" >&2
  exit 1
fi

rm -rf "$BUILD"
# Until the end of this script the library there counts as not built.
rm -f "$PREFIX/fotogramma-patches"
mkdir -p "$BUILD/8bit"

# 10-bit objects: no public API, no shared library, no CLI.
cmake -S "$SRC/source" -B "$BUILD/10bit" \
  "${COMMON[@]}" \
  -DHIGH_BIT_DEPTH=ON \
  -DEXPORT_C_API=OFF \
  -DENABLE_SHARED=OFF
cmake --build "$BUILD/10bit" --parallel "$JOBS"

# The 8-bit build exposes the API and links the 10-bit objects into it, so
# FFmpeg sees one library that handles both bit depths.
cp "$BUILD/10bit/libx265.a" "$BUILD/8bit/libx265_main10.a"
cd "$BUILD/8bit"
cmake -S "$SRC/source" -B "$BUILD/8bit" \
  "${COMMON[@]}" \
  ${SHARED_LINK[@]+"${SHARED_LINK[@]}"} \
  -DENABLE_SHARED=ON \
  -DLINKED_10BIT=ON \
  -DEXTRA_LINK_FLAGS=-L. \
  -DEXTRA_LIB=x265_main10.a \
  -DCMAKE_INSTALL_PREFIX="$PREFIX"
cmake --build "$BUILD/8bit" --parallel "$JOBS"
cmake --install "$BUILD/8bit"
echo "$X265_VERSION-$X265_PATCHES" > "$PREFIX/fotogramma-patches"

echo "Slim x265 installed in $PREFIX"
find "$PREFIX" -maxdepth 2 -name "*x265*" -exec ls -lh {} +
