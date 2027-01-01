#!/bin/bash
# Builds trusttunnel_endpoint-x86_64.br next to this file: the official release plus the patches
# here. Needs git, Docker and Node.js; the first run takes about ten minutes.
#   bash build.sh          build
#   bash build.sh test     run the tests of the patched sources instead
set -euo pipefail
export MSYS_NO_PATHCONV=1

RELEASE=v1.3.1
COMMIT=113cdc89559b9d2698e1477b3d0af89e95c0b7cf
VERSION=1.3.1-mod.4

here="$(cd "$(dirname "$0")" && pwd)"
native() { if command -v cygpath >/dev/null; then cygpath -m "$1"; else echo "$1"; fi; }
# One spelling for the shell, git and Docker: git on Windows takes `/tmp` for a folder of the drive.
work="$(native "$(mktemp -d)")"
trap 'rm -rf "$work"' EXIT

git -c core.autocrlf=false clone -q --depth 1 --branch "$RELEASE" \
  https://github.com/TrustTunnel/TrustTunnel.git "$work/src"
[ "$(git -C "$work/src" rev-parse HEAD)" = "$COMMIT" ] || { echo "$RELEASE is another commit now" >&2; exit 1; }
for patch in "$here"/0*.patch; do
  git -C "$work/src" apply --whitespace=nowarn "$(native "$patch")"
done

docker build -q -t trusttunnel-endpoint-mod - < "$here/Dockerfile" >/dev/null
mkdir "$work/out"
in_container() {
  docker run --rm -v "$work/src:/src:ro" -v "$work/out:/out" \
    -v trusttunnel-endpoint-mod-target:/t -v trusttunnel-endpoint-mod-cargo:/root/.cargo/registry \
    -e CARGO_TARGET_DIR=/t -e TRUSTTUNNEL_VERSION="$VERSION" -e CARGO_PROFILE_RELEASE_DEBUG=0 \
    trusttunnel-endpoint-mod bash -c "cp -r /src /w && cd /w && $1"
}

if [ "${1:-}" = test ]; then
  in_container "cargo test --locked --workspace --no-fail-fast"
  exit
fi
in_container "cargo build --release --locked -p trusttunnel_endpoint && strip -o /out/program /t/release/trusttunnel_endpoint && /out/program --version"
node "$(native "$here")/pack.cjs" "$work/out/program" "$(native "$here")/trusttunnel_endpoint-x86_64.br"
echo "SHA-256 of the program (OWN_SHA256 in src/ssh/endpoint_release.rs):"
sha256sum < "$work/out/program"
