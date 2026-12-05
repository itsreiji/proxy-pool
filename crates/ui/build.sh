#!/usr/bin/env sh
# Build the Dioxus web bundle and sync it into dist/ for include_dir!.
#
# `dx build` writes the bundle to target/dx/<app>/<profile>/web/public and
# `dx bundle` copies it to dist/public, so the contents are moved up one level.
set -eu
cd "$(dirname "$0")"

dx bundle --release
cp -R dist/public/. dist/
rm -rf dist/public
