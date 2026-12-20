#!/usr/bin/env bash
# Stamp `pkgver` and `sha256sums_{x86_64,aarch64}` in packaging/aur/PKGBUILD from a release SHA256SUMS file.
# Usage: update-pkgbuild.sh <version> <path-to-SHA256SUMS>
set -euo pipefail

VER="${1:?missing version (e.g. 1.9.0)}"
SUMS="${2:?missing path to SHA256SUMS}"
DIR="$(cd "$(dirname "$0")" && pwd)"
PKG="${DIR}/PKGBUILD"

X86_SHA="$(awk -v f="rusty-commander-${VER}-x86_64-linux-musl.tar.gz" '$2==f {print $1}' "$SUMS")"
ARM_SHA="$(awk -v f="rusty-commander-${VER}-aarch64-linux-musl.tar.gz" '$2==f {print $1}' "$SUMS")"

if [ -z "$X86_SHA" ] || [ -z "$ARM_SHA" ]; then
  echo "error: could not find musl tarballs for ${VER} in ${SUMS}" >&2
  exit 1
fi

sed -i \
  -e "s/^pkgver=.*/pkgver=${VER}/" \
  -e "s/^# Stamped from verified v[^ ]* /# Stamped from verified v${VER} /" \
  -e "s/^sha256sums_x86_64=.*/sha256sums_x86_64=('${X86_SHA}')/" \
  -e "s/^sha256sums_aarch64=.*/sha256sums_aarch64=('${ARM_SHA}')/" \
  "$PKG"

echo "Updated ${PKG} for v${VER} (x86_64=${X86_SHA:0:12}..., aarch64=${ARM_SHA:0:12}...)"
