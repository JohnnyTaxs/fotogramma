#!/usr/bin/env bash
# Build the minimal FFmpeg used by the Windows application.
#
# Must run inside an MSYS2 UCRT64 shell with:
#   make, cmake, mingw-w64-ucrt-x86_64-toolchain, mingw-w64-ucrt-x86_64-nasm,
#   mingw-w64-ucrt-x86_64-pkgconf, mingw-w64-ucrt-x86_64-zlib
#
# x265 is built from source (see build_x265.sh) because the MSYS2 package
# carries all three bit depths and is 22 MB; the application only encodes
# 8-bit and 10-bit HEVC.
#
# Every DLL is collected next to the executables so the application works from
# any folder without MinGW installed.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=deployment/ffmpeg/versions.sh
. "$HERE/versions.sh"
VERSION="$FFMPEG_VERSION"
ROOT="$(cd "$HERE/../.." && pwd)"
WORK="${FOTOGRAMMA_FFMPEG_WORK:-$ROOT/deployment/vendor/rust/build}"
PREFIX="${1:-$WORK/ffmpeg-$VERSION}"
SRC="$WORK/ffmpeg-$VERSION"
VENDOR="$ROOT/deployment/vendor/rust/Windows-amd64"
JOBS="$(nproc 2>/dev/null || echo 4)"

mkdir -p "$WORK"
fetch_source "$FFMPEG_URL" "$FFMPEG_SHA256" "$WORK/ffmpeg-$VERSION.tar.xz"
if [ ! -d "$SRC" ]; then
  tar -xf "$WORK/ffmpeg-$VERSION.tar.xz" -C "$WORK"
fi

X265_PREFIX="$WORK/x265-$X265_VERSION"
if [ ! -f "$X265_PREFIX/lib/pkgconfig/x265.pc" ]; then
  "$HERE/build_x265.sh" "$X265_PREFIX"
fi
export PKG_CONFIG_PATH="$X265_PREFIX/lib/pkgconfig${PKG_CONFIG_PATH:+:$PKG_CONFIG_PATH}"

cd "$SRC"

./configure \
  --prefix="$PREFIX" \
  --disable-everything \
  --disable-autodetect \
  --disable-network \
  --disable-doc \
  --disable-ffplay \
  --disable-avdevice \
  --enable-shared \
  --disable-static \
  --enable-gpl \
  --enable-libx265 \
  --enable-zlib \
  --enable-ffmpeg \
  --enable-ffprobe \
  --enable-decoder=hevc,h264,vp8,vp9,av1,mpeg4,mpeg2video,mpeg1video \
  --enable-decoder=vc1,wmv2,wmv3,prores,dnxhd,dvvideo,mjpeg,theora,h263,h263p \
  --enable-decoder=flv,rawvideo,msmpeg4v3,ffv1,huffyuv \
  --enable-decoder=aac,ac3,eac3,dca,truehd,mlp,opus,vorbis,flac,alac,mp3,mp2 \
  --enable-decoder=pcm_s16le,pcm_s24le,pcm_s32le,pcm_f32le,pcm_s16be,pcm_s24be \
  --enable-decoder=pcm_s32be,pcm_u8,pcm_alaw,pcm_mulaw \
  --enable-decoder=subrip,ass,ssa,webvtt,movtext \
  --enable-decoder=png,gif,bmp \
  --enable-encoder=libx265,aac,mpeg4,subrip,wrapped_avframe,pcm_s16le \
  --enable-demuxer=mov,matroska,rawvideo \
  --enable-muxer=mov,mp4,matroska,null,streamhash,data \
  --enable-protocol=file,pipe \
  --enable-filter=aformat,anull,aresample,asetpts,atrim,buffer,buffersink \
  --enable-filter=abuffer,abuffersink,copy,format,fps,null,scale,setpts,trim \
  --enable-parser=aac,ac3,av1,dca,flac,h264,hevc,mpegaudio,mpeg4video,mpegvideo \
  --enable-parser=opus,vorbis,vp3,vp8,vp9,png \
  --enable-bsf=null

make -j"$JOBS"
make install

rm -rf "$VENDOR"
mkdir -p "$VENDOR/bin"
cp "$PREFIX/bin/ffmpeg.exe" "$PREFIX/bin/ffprobe.exe" "$VENDOR/bin/"
cp "$PREFIX"/bin/*.dll "$VENDOR/bin/" 2>/dev/null || true
cp "$X265_PREFIX"/bin/*x265*.dll "$VENDOR/bin/"
export PATH="$VENDOR/bin:$X265_PREFIX/bin:$PREFIX/bin:$PATH"

collect_dlls() {
  local binary="$1"
  local path name
  while IFS= read -r path; do
    [ -n "$path" ] || continue
    name="$(basename "$path")"
    [ -f "$VENDOR/bin/$name" ] && continue
    case "$path" in
      /mingw64/*|/ucrt64/*|/clang64/*) ;;
      *) continue ;;
    esac
    cp "$path" "$VENDOR/bin/$name"
    collect_dlls "$VENDOR/bin/$name"
  done < <(ldd "$binary" 2>/dev/null | awk '/=>/ {print $3}' | grep -v '^not$' || true)
}

collect_dlls "$VENDOR/bin/ffmpeg.exe"
collect_dlls "$VENDOR/bin/ffprobe.exe"
for dll in "$VENDOR"/bin/*.dll; do
  collect_dlls "$dll"
done

# MinGW installs keep symbols in the PE files; strip them so the portable
# application stays inside the size budget. Exports and relocations remain.
strip --strip-unneeded "$VENDOR/bin/"*.exe "$VENDOR/bin/"*.dll

"$VENDOR/bin/ffmpeg.exe" -hide_banner -version | head -n 1
"$VENDOR/bin/ffprobe.exe" -hide_banner -version | head -n 1
collect_sources "$VENDOR"
# The MinGW runtime and zlib DLLs come from MSYS2 packages, with these licences.
for name in gcc-libs libwinpthread winpthreads zlib; do
  if [ -d "/ucrt64/share/licenses/$name" ]; then
    find "/ucrt64/share/licenses/$name" -type f | while IFS= read -r file; do
      cp "$file" "$VENDOR/licenses/$name-$(basename "$file")"
    done
  fi
done
echo "Vendored toolchain: $VENDOR"
ls -lh "$VENDOR/bin"
