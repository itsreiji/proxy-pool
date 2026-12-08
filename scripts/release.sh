#!/usr/bin/env sh
# Build static release archives for the proxy-pool binary.
#
# Each archive carries the binary, the licenses, the README and the systemd
# unit; SHA256SUMS is regenerated from every archive in the output directory.
#
# Usage: scripts/release.sh [--target <triple>]... [--no-ui] [--ui-prebuilt]
#                            [--allow-version-mismatch] [--out <dir>]
set -eu

cd "$(dirname "$0")/.."

TARGETS="x86_64-unknown-linux-musl aarch64-unknown-linux-musl"
OUT=dist
WITH_UI=1
PREBUILT_UI=0
ALLOW_MISMATCH=0

while [ $# -gt 0 ]; do
    case "$1" in
        --target)
            [ $# -ge 2 ] || { echo "release: --target needs a triple" >&2; exit 2; }
            if [ "$TARGETS" = "x86_64-unknown-linux-musl aarch64-unknown-linux-musl" ]; then
                TARGETS=$2
            else
                TARGETS="$TARGETS $2"
            fi
            shift 2
            ;;
        --no-ui)
            WITH_UI=0
            shift
            ;;
        --ui-prebuilt)
            PREBUILT_UI=1
            shift
            ;;
        --allow-version-mismatch)
            ALLOW_MISMATCH=1
            shift
            ;;
        --out)
            [ $# -ge 2 ] || { echo "release: --out needs a directory" >&2; exit 2; }
            OUT=$2
            shift 2
            ;;
        -h|--help)
            sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "release: unknown argument: $1" >&2
            exit 2
            ;;
    esac
done

VERSION=$(sed -n 's/^version = "\([^"]*\)"/\1/p' crates/cli/Cargo.toml | head -n 1)
[ -n "$VERSION" ] || { echo "release: cannot read the version from crates/cli/Cargo.toml" >&2; exit 1; }

# GITHUB_REF_NAME is only a tag on tag-triggered runs; on a branch push it is
# the branch name.
TAG=""
case "${GITHUB_REF_NAME:-}" in
    v*) TAG=$GITHUB_REF_NAME ;;
esac
if [ -z "$TAG" ]; then
    TAG=$(git describe --tags --exact-match HEAD 2>/dev/null || true)
fi
if [ -n "$TAG" ] && [ "$TAG" != "v$VERSION" ] && [ "$ALLOW_MISMATCH" = 0 ]; then
    echo "release: tag $TAG does not match version $VERSION (crates/cli/Cargo.toml)" >&2
    exit 1
fi

if command -v cargo-gc >/dev/null 2>&1; then
    build() { cargo gc build "$@"; }
else
    build() { cargo build "$@"; }
fi

FEATURES=""
if [ "$WITH_UI" = 1 ] && [ "$PREBUILT_UI" = 1 ]; then
    [ -f crates/ui/dist/index.html ] || {
        echo "release: --ui-prebuilt needs crates/ui/dist/index.html" >&2
        exit 1
    }
    FEATURES="--features embedded-ui"
elif [ "$WITH_UI" = 1 ] && command -v dx >/dev/null 2>&1 \
    && rustup target list --installed 2>/dev/null | grep -qx wasm32-unknown-unknown; then
    echo "release: building the UI bundle"
    sh crates/ui/build.sh
    FEATURES="--features embedded-ui"
elif [ "$WITH_UI" = 1 ]; then
    echo "release: dx or the wasm32-unknown-unknown target is missing; packaging without the embedded UI" >&2
fi

mkdir -p "$OUT"
FAILED=""
BUILT=""

for TARGET in $TARGETS; do
    if ! rustup target list --installed 2>/dev/null | grep -qx "$TARGET"; then
        echo "release: $TARGET: rustup target not installed (rustup target add $TARGET)" >&2
        FAILED="$FAILED $TARGET"
        continue
    fi

    echo "release: building $TARGET"
    # shellcheck disable=SC2086 # FEATURES is empty or two words on purpose.
    if ! build --release --target "$TARGET" -p proxy-pool-cli $FEATURES; then
        echo "release: $TARGET: build failed" >&2
        FAILED="$FAILED $TARGET"
        continue
    fi

    STAGE=$(mktemp -d)
    cp "target/$TARGET/release/proxy-pool" "$STAGE/"
    cp README.md LICENSE-MIT LICENSE-APACHE "$STAGE/"
    cp packaging/systemd/proxy-pool.service "$STAGE/"
    ARC="$OUT/proxy-pool-v$VERSION-$TARGET.tar.gz"
    tar -czf "$ARC" -C "$STAGE" proxy-pool README.md LICENSE-MIT LICENSE-APACHE proxy-pool.service
    rm -rf "$STAGE"
    echo "release: wrote $ARC"
    BUILT="$BUILT $ARC"
done

if [ -n "$BUILT" ]; then
    ( cd "$OUT" && sha256sum *.tar.gz > SHA256SUMS )
    echo "release: wrote $OUT/SHA256SUMS"
fi

if [ -n "$FAILED" ]; then
    echo "release: failed targets:$FAILED" >&2
    exit 1
fi
