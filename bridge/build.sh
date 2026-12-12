#!/bin/sh
# Builds the arm64 bridge: Digitalis' arm64 -> x86_64 Berberis runtime for a Linux (glibc) host,
# out of Soong, plus our glibc host layer (glibc_host/). Reproducible: every input is pinned
# (git commits, sha256 of downloads); sources are exported into the work directory, patched with
# patches/, and a Makefile is generated from their Android.bp files by tools/bp.py.
#   sh bridge/build.sh [clean|src]     JOBS=N (default 12)
# Work directory (sources, downloads, objects): target/bridge, or $DROIDUIN_BRIDGE_DIR.
# Also unpacks the pinned guest (arm64 bionic) system the runtime loads, into guest_system/.
# package.sh makes the Component from the result. Not part of the normal build or the gate.
set -eu
ulimit -c 0   # nothing started from here may dump core (bridged processes reserve ~60 GB)
B=$(cd "$(dirname "$0")" && pwd)                       # bridge/: scripts, patches, our sources
W=${DROIDUIN_BRIDGE_DIR:-$(dirname "$B")/target/bridge}  # everything generated or downloaded
SRC=$W/src            # AOSP-shaped source root (generated, never edit by hand)
OUT=$W/out
JOBS=${JOBS:-12}
mkdir -p "$W"

# ---- pins
DIGITALIS_BT=5d66dd11e23f7822c13ef7f8f50b64d01bdcaf5d   # DigitalisX64/platform_frameworks_libs_binary_translation android17
NBS=3d6ed1bcc2f0be54f92cf40458253647e8891176            # AOSP native_bridge_support android17-release
LIBBASE=6d19b5c690fa4220c10e42c2326150bbd4d4b7bb        # AOSP system/libbase main
LOGGING=bcac7c30d88a3773a7c0bc9f5617a23a886331fd        # AOSP system/logging main
AOSP_TAG=android-17.0.0_r1                               # single headers fetched from googlesource
FMT=12.0.0; GTEST=1.17.0
# Guest side: Digitalis' CI prebuilts for the same DIGITALIS_BT commit (Apache-2.0). Only the
# guest libraries Digitalis builds itself are used; see the guest system step below.
PREBUILTS=android17-2026-11-23-5d66dd11
PREBUILTS_SHA256=682125b347789f65559669d3cfccb6ce84b59900c9923b89d3c092a19b8e7725
# Digitalis' sources come from Digitalis first, then from the fork Droiduin keeps: the same
# commit, and a byte-identical copy of the prebuilts release file as a release asset.
# DROIDUIN_BRIDGE_TEST_UPSTREAM replaces Digitalis' address (tests: an unreachable upstream).
UPSTREAM=${DROIDUIN_BRIDGE_TEST_UPSTREAM:-https://github.com/DigitalisX64}
FORK=https://github.com/allenguarnes/platform_frameworks_libs_binary_translation

[ "${1:-}" = clean ] && rm -rf "$SRC" "$OUT"

. "$B/tools/fetch.sh"
aosp_file() { # project path dest-in-src sha256
  d=$W/dl/aosp/$1/$2
  [ -f "$d" ] || { mkdir -p "$(dirname "$d")"
    # googlesource answers 503/429 under load: retry, and keep nothing of a failed download.
    curl -fsSL --retry 8 --retry-delay 5 --retry-all-errors -o "$d.b64" \
      "https://android.googlesource.com/$1/+/refs/tags/$AOSP_TAG/$2?format=TEXT" &&
      base64 -d "$d.b64" > "$d.tmp" && mv "$d.tmp" "$d" || { rm -f "$d.b64" "$d.tmp"; echo "bridge: download failed: $1/$2" >&2; exit 1; }
    rm -f "$d.b64"; }
  if [ "$4" = - ]; then sha256sum "$d"; else echo "$4  $d" | sha256sum -c --quiet; fi
  mkdir -p "$(dirname "$SRC/$3")"; cp "$d" "$SRC/$3"
}

# The exported tree is made again whenever what goes into it changed (patches, our sources,
# the tools, this script): a tree kept from before a new patch built a bridge without it.
STAMP=$(cd "$B" && find build.sh patches glibc_host tools -type f | LC_ALL=C sort | xargs sha256sum | sha256sum | cut -d' ' -f1)
if [ "$(cat "$SRC/.done" 2>/dev/null)" != "$STAMP" ]; then
  rm -rf "$SRC"; mkdir -p "$SRC"
  export_git() { # name commit dest-in-src path(or "") url...
    g=$W/dl/git/$1.git c=$2 d=$3 p=$4; shift 4
    git_commit "$g" "$c" "$@"
    mkdir -p "$SRC/$d"; git -C "$g" archive "$c" $p | tar -x -C "$SRC/$d"
  }
  export_git platform_frameworks_libs_binary_translation $DIGITALIS_BT frameworks/libs/binary_translation "" \
    "$UPSTREAM/platform_frameworks_libs_binary_translation" "$FORK"
  export_git native_bridge_support $NBS frameworks/libs/native_bridge_support "" https://android.googlesource.com/platform/frameworks/libs/native_bridge_support
  export_git libbase $LIBBASE system/libbase "" https://android.googlesource.com/platform/system/libbase
  export_git logging $LOGGING system/logging liblog https://android.googlesource.com/platform/system/logging
  # third-party sources (permissive): fmtlib (MIT) for libbase, googletest (BSD-3) for the host tests
  fetch "$W/dl/fmt-$FMT.tar.gz" aa3e8fbb6a0066c03454434add1f1fc23299e85758ceec0d7d2d974431481e40 https://github.com/fmtlib/fmt/archive/refs/tags/$FMT.tar.gz
  mkdir -p "$SRC/external/fmtlib"; tar -xzf "$W/dl/fmt-$FMT.tar.gz" -C "$SRC/external/fmtlib" --strip-components=1
  fetch "$W/dl/googletest-$GTEST.tar.gz" 65fab701d9829d38cb77c14acdc431d2108bfdbf8979e40eb8ae567edf10b27c https://github.com/google/googletest/archive/refs/tags/v$GTEST.tar.gz
  mkdir -p "$SRC/external/googletest"; tar -xzf "$W/dl/googletest-$GTEST.tar.gz" -C "$SRC/external/googletest" --strip-components=1
  . "$B/tools/aosp_headers.sh"
  . "$B/tools/ndk_headers.sh"
  . "$B/tools/vulkan.sh"
  cp "$B/tools/extra.bp" "$SRC/Android.bp"
  # Our own sources for a glibc host (not patches: whole new files). The thread record and the
  # report of a guest's own abort or exit become part of guest_os_primitives, the host signal chain part of base; the libc proxy and the JNI
  # bridge are their own modules (glibc_host/{proxy_libc,proxy_ndk,jni_bridge}/Android.bp).
  BT=$SRC/frameworks/libs/binary_translation
  cp "$B/glibc_host/base/host_signal_chain.cc" "$BT/base/"
  cp "$B/glibc_host/guest_os_primitives/bionic_host_thread.cc" "$BT/guest_os_primitives/"
  cp "$B/glibc_host/guest_os_primitives/bionic_host_thread.h" "$BT/guest_os_primitives/include/berberis/guest_os_primitives/"
  cp "$B/glibc_host/guest_os_primitives/guest_ending.cc" "$BT/guest_os_primitives/"
  cp "$B/glibc_host/guest_os_primitives/guest_ending.h" "$BT/guest_os_primitives/include/berberis/guest_os_primitives/"
  mkdir -p "$BT/glibc_host"; cp -r "$B/glibc_host/proxy_libc" "$B/glibc_host/proxy_ndk" "$B/glibc_host/jni_bridge" "$BT/glibc_host/"
  python3 -I "$B/tools/ndk_forward.py" "$SRC" "$BT/glibc_host/proxy_ndk"
  for p in "$B"/patches/*.patch; do [ -f "$p" ] || continue
    # -f: a failed hunk must fail the build, never fall through to asking which file to patch - stdin
    # is the patch itself, so an interactive answer would eat the next Reason line and corrupt the tree.
    echo "patch $(basename "$p"): $(sed -n 's/^Reason: //p' "$p" | head -1)"; patch -s -f -p1 -d "$SRC" < "$p"; done
  echo "$STAMP" > "$SRC/.done"
fi

[ "${1:-}" = src ] && exit 0

# ---- guest system: /system as the guest linker and guest bionic expect it (mounted by the test
# runner, tests/ndktest/run.sh, and by Droiduin's sandbox for a bridged app). From the pinned prebuilts we take the guest linker, the linker
# config and the guest libraries, and leave out:
#   - the x86_64 host binaries (built for an Android host; ours are built below);
#   - the 7 guest libraries Digitalis' CI copies out of an AOSP cuttlefish image instead of
#     building (libandroidicu, libicu, libicui18n, libicuuc, libcrypto, libssl, libsqlite).
GSYS=$W/guest_system
if [ ! -f "$GSYS/.done" ]; then
  P=digitalis-prebuilts-$PREBUILTS.tar.gz
  fetch "$W/dl/prebuilts/$P" $PREBUILTS_SHA256 "$UPSTREAM/digitalis-prebuilts/releases/download/$PREBUILTS/$P" \
    "$FORK/releases/download/digitalis-prebuilts-$PREBUILTS/$P"
  mkdir -p "$GSYS"
  tar -xzf "$W/dl/prebuilts/$P" -C "$GSYS" --strip-components=1 \
    --exclude='libandroidicu.so' --exclude='libicu.so' --exclude='libicui18n.so' --exclude='libicuuc.so' \
    --exclude='libcrypto.so' --exclude='libssl.so' --exclude='libsqlite.so' \
    digitalis-prebuilts/LICENSE digitalis-prebuilts/MANIFEST.txt digitalis-prebuilts/SOURCES.json \
    digitalis-prebuilts/system/bin/arm64 digitalis-prebuilts/system/etc/ld.config.arm64.txt \
    digitalis-prebuilts/system/lib64/arm64
  touch "$GSYS/.done"
fi

# ---- toolchain: system clang + libc++ unpacked from Arch packages (nothing installed system-wide)
LIBCXX=$W/libcxx/usr
if [ ! -d "$LIBCXX/include/c++/v1" ]; then
  fetch "$W/libcxx/libc++-23.1.3-4-x86_64.pkg.tar.zst" 6140cad76b857d018f9daf09e2e3515a4a719e32f26efc8e968744c67e0557c0 https://archive.archlinux.org/packages/l/libc++/libc++-23.1.3-4-x86_64.pkg.tar.zst
  fetch "$W/libcxx/libc++abi-23.1.3-4-x86_64.pkg.tar.zst" 0a2ad7aa4e5c04339574e2e74b2558d060776912f8ac1879e878c44be30ed901 https://archive.archlinux.org/packages/l/libc++abi/libc++abi-23.1.3-4-x86_64.pkg.tar.zst
  for f in "$W"/libcxx/*.pkg.tar.zst; do tar --zstd -xf "$f" -C "$W/libcxx" usr; done
fi
# Soong's global host flags that change semantics (cc/config/global.go): Berberis relies on them,
# e.g. read_flags_optimizer.cc reads uninitialised locals that auto-var-init zeroes.
SOONG="-DANDROID -DNDEBUG -UDEBUG -fno-exceptions -fno-strict-aliasing -ffp-contract=off -ftrivial-auto-var-init=zero -fno-omit-frame-pointer"
CXXFLAGS_COMMON="-O2 -g1 -fPIC $SOONG -Wno-everything -nostdinc++ -isystem $LIBCXX/include/c++/v1"
mkdir -p "$OUT"
TC="$CXXFLAGS_COMMON $SOONG $(clang --version | head -1)"
[ "$(cat "$OUT/toolchain.flags" 2>/dev/null)" = "$TC" ] || printf %s "$TC" > "$OUT/toolchain.flags"
python3 -I "$B/tools/bp.py" "$SRC" "$OUT" $(cat "$B/tools/targets.txt") > "$OUT/build.mk"
# noexecstack: assembly objects without a .note.GNU-stack section make GNU ld (Ubuntu's
# default) mark the library's stack executable, and glibc 2.41 and later refuse to dlopen it.
make -s -j"$JOBS" -f "$OUT/build.mk" -k \
  CC=clang CXX=clang++ AR=llvm-ar \
  CFLAGS="-O2 -g1 -fPIC $SOONG -Wno-everything" ASFLAGS="-fPIC" \
  CXXFLAGS="$CXXFLAGS_COMMON" \
  LDFLAGS="-Wl,-z,noexecstack -nostdlib++ -L$LIBCXX/lib -Wl,-Bstatic -lc++ -lc++abi -Wl,-Bdynamic -lpthread -ldl -lrt -lm"
# test data the host tests read relative to their binary (Soong installs it the same way)
for f in cpu_emulation/decoder/arm64_test/arm64_decoder_encodings.txt cpu_emulation/decoder/arm64_test/arm64_decoder_undefined_baseline.txt cpu_emulation/heavy_optimizer/arm64/arm64_tier_coverage.txt; do
  mkdir -p "$OUT/bin/$(dirname $f)"; cp "$SRC/frameworks/libs/binary_translation/$f" "$OUT/bin/$f"; done
echo "build ok: $OUT/bin"
