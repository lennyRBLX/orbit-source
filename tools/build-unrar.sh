#!/usr/bin/env bash
# Pinned official UnRAR source (RARLAB), built as a static library for RAR
# extraction with multithreaded unpacking. No downloaded binaries.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
version=7.2.7 # UnRAR 7.23, 27 June 2026
target=${1:-host}
case "$target" in
  ps5) sdk=${PS5_PAYLOAD_SDK:-/opt/ps5-payload-sdk}; cxx="$sdk/bin/prospero-clang++"; ar="$sdk/bin/prospero-ar" ;;
  host) cxx=${HOST_CXX:-clang++-19}; ar=ar ;;
  *) echo 'Use host or ps5' >&2; exit 1 ;;
esac
deps="$root/.deps"
out="$deps/unrar-$target"
src="$out/src"
mkdir -p "$src"
work=$(mktemp -d "$out/build.XXXXXXXX")
trap 'rm -rf "$work"' EXIT

# Verify before unpacking, even on machines that built the old patched library.
fetch() {
  local name=$1 url=$2 hash=$3 artifact="$deps/$1"
  if ! test -f "$artifact"; then
    curl -fL --retry 3 "$url" -o "$work/$name"
    artifact="$work/$name"
  fi
  if command -v sha256sum >/dev/null; then
    printf '%s  %s\n' "$hash" "$artifact" | sha256sum -c -
  else
    printf '%s  %s\n' "$hash" "$artifact" | shasum -a 256 -c -
  fi
  if test "$artifact" != "$deps/$name"; then mv "$artifact" "$deps/$name"; fi
}
archive="unrarsrc-$version.tar.gz"
fetch "$archive" "https://www.rarlab.com/rar/$archive" 01d903a7dcf413cb2925696d7796e48e38d471f79bfe7ef3ad2aebf6c12dbefd
tar -xzf "$deps/$archive" -C "$src" --strip-components=1

if test "$target" = ps5; then
  # The SDK does not ship the runtime behind Clang's x86 CPU feature probes.
  rt=compiler-rt-18.1.3.src
  fetch "$rt.tar.xz" "https://github.com/llvm/llvm-project/releases/download/llvmorg-18.1.3/$rt.tar.xz" 9a7df9300413696b0c4f7ff1e2729cb82aca375f35c05d698c44f26a4edf1c27
  model="$rt/lib/builtins/cpu_model"
  tar -xf "$deps/$rt.tar.xz" -C "$work" "$model/x86.c" "$model/cpu_model.h"
  "$sdk/bin/prospero-clang" -O2 -DNDEBUG -c "$work/$model/x86.c" -o "$work/cpu_model.o"
fi
# The objects of UnRAR's own "lib" target (makefile), with its library defines.
objects="rar strlist strfn pathfn smallfn global file filefn filcreat archive arcread unicode system
  crypt crc rawread encname resource match timefn rdwrfn consio options errhnd rarvm secpassword
  rijndael getbits sha1 sha256 blake2s hash extinfo extract volume list find unpack headers
  threadpool rs16 cmddata ui largepage filestr scantree dll qopen"
flags=(-O3 -std=c++11 -w -DRARDLL -DRAR_SMP -D_FILE_OFFSET_BITS=64 -D_LARGEFILE_SOURCE
  -ffunction-sections -fdata-sections)
pids=()
for name in $objects; do
  "$cxx" "${flags[@]}" -c "$src/$name.cpp" -o "$work/$name.o" &
  pids+=($!)
  if (( ${#pids[@]} >= ${BUILD_JOBS:-4} )); then wait "${pids[0]}"; pids=("${pids[@]:1}"); fi
done
for pid in "${pids[@]}"; do wait "$pid"; done
"$ar" rcs "$work/libunrar.a" "$work"/*.o
mv "$work/libunrar.a" "$out/libunrar.a"
