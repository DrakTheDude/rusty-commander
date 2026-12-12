#!/usr/bin/env bash
# Build a static Debian/Ubuntu APT repository directory from `.deb` files.
# Usage: build-apt-repo.sh <dist-dir-with-debs> <output-site-dir> <version>
# Optional GPG signing: if APT_GPG_PRIVATE_KEY is set in the environment, signs
# `dists/stable/Release` into `Release.gpg` + `InRelease` and exports `rusty-commander.gpg`.
set -euo pipefail

DIST_DIR="${1:?missing dist dir}"
OUT_DIR="${2:?missing output dir}"
VERSION="${3:?missing version}"

rm -rf "$OUT_DIR"
mkdir -p \
  "$OUT_DIR/pool/main/r/rusty-commander" \
  "$OUT_DIR/dists/stable/main/binary-amd64" \
  "$OUT_DIR/dists/stable/main/binary-arm64"

cp "$DIST_DIR"/*.deb "$OUT_DIR/pool/main/r/rusty-commander/"
if [ -f "$DIST_DIR/SHA256SUMS" ]; then
  cp "$DIST_DIR/SHA256SUMS" "$OUT_DIR/SHA256SUMS"
fi

pushd "$OUT_DIR" >/dev/null

for arch in amd64 arm64; do
  dpkg-scanpackages --arch "$arch" --multiversion pool/ \
    > "dists/stable/main/binary-${arch}/Packages"
  gzip -9c "dists/stable/main/binary-${arch}/Packages" \
    > "dists/stable/main/binary-${arch}/Packages.gz"
done

apt-ftparchive \
  -o APT::FTPArchive::Release::Origin="rusty-commander" \
  -o APT::FTPArchive::Release::Label="rusty-commander" \
  -o APT::FTPArchive::Release::Suite="stable" \
  -o APT::FTPArchive::Release::Codename="stable" \
  -o APT::FTPArchive::Release::Architectures="amd64 arm64" \
  -o APT::FTPArchive::Release::Components="main" \
  -o APT::FTPArchive::Release::Description="Official rusty-commander APT repository" \
  release dists/stable > dists/stable/Release

SIGNED=0
if [ -n "${APT_GPG_PRIVATE_KEY:-}" ]; then
  GNUPGHOME="$(mktemp -d)"
  export GNUPGHOME
  chmod 700 "$GNUPGHOME"
  printf '%s\n' "$APT_GPG_PRIVATE_KEY" | gpg --batch --import
  KEY_ID="$(gpg --list-secret-keys --with-colons | awk -F: '$1=="sec"{print $5; exit}')"
  gpg --batch --yes --armor --export "$KEY_ID" > rusty-commander.gpg.asc
  gpg --batch --yes --export "$KEY_ID" > rusty-commander.gpg
  gpg --batch --yes --digest-algo SHA256 -abs -u "$KEY_ID" -o dists/stable/Release.gpg dists/stable/Release
  gpg --batch --yes --digest-algo SHA256 --clearsign -u "$KEY_ID" -o dists/stable/InRelease dists/stable/Release
  rm -rf "$GNUPGHOME"
  SIGNED=1
fi

if [ "$SIGNED" -eq 1 ]; then
  INSTALL_SNIPPET='curl -fsSL https://drakthedude.github.io/rusty-commander/rusty-commander.gpg | sudo tee /usr/share/keyrings/rusty-commander.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/rusty-commander.gpg] https://drakthedude.github.io/rusty-commander stable main" | sudo tee /etc/apt/sources.list.d/rusty-commander.list
sudo apt update && sudo apt install rusty-commander'
else
  INSTALL_SNIPPET='echo "deb [trusted=yes] https://drakthedude.github.io/rusty-commander stable main" | sudo tee /etc/apt/sources.list.d/rusty-commander.list
sudo apt update && sudo apt install rusty-commander'
fi

cat > index.html <<EOF
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <title>rusty-commander APT Repository</title>
  <style>
    body { font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; background: #1c0f1d; color: #f5eef5; max-width: 760px; margin: 3rem auto; padding: 0 1.5rem; line-height: 1.6; }
    h1 { color: #e95420; }
    pre { background: #2d182f; border: 1px solid #e95420; padding: 1rem; border-radius: 6px; overflow-x: auto; }
    a { color: #ff8c5a; }
  </style>
</head>
<body>
  <h1>rusty-commander APT Repository</h1>
  <p>Latest published version: <strong>v${VERSION}</strong> (<code>amd64</code> &amp; <code>arm64</code> — Ubuntu 22.04+ / Debian 12+).</p>
  <pre><code>${INSTALL_SNIPPET}</code></pre>
  <p>Source, static <code>musl</code> binaries, <code>SHA256SUMS</code>, and GitHub Build Provenance Attestations:
     <a href="https://github.com/DrakTheDude/rusty-commander/releases">github.com/DrakTheDude/rusty-commander/releases</a></p>
</body>
</html>
EOF

touch .nojekyll
popd >/dev/null
