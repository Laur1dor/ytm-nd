#!/usr/bin/env bash
# Build the optional UI in a clean source snapshot on a workstation.
set -euo pipefail

if [[ $# != 2 || $2 != /* || -e $2 || -L $2 ]]; then
  echo 'usage: build.sh UPSTREAM_GIT_CHECKOUT NEW_ABSOLUTE_OUTPUT_FILE' >&2
  exit 2
fi
root=$(cd "$(dirname "$0")" && pwd)
rev=759695ae53a36c004b48eb7ba3ddc2b87765c092
test "$(git -C "$1" rev-parse 'v0.66.0^{commit}')" = "$rev"
build_dir=$(mktemp -d "${TMPDIR:-/tmp}/navidrome-pages.XXXXXXXX")
trap 'rm -rf -- "$build_dir"' EXIT
git -C "$1" archive "$rev" | tar -xf - -C "$build_dir"
cd "$build_dir"
git apply --check "$root/large-albums.patch"
git apply "$root/large-albums.patch"

(
  cd ui
  npm ci --no-fund --no-audit --ignore-scripts
  PATH="$PWD/node_modules/.bin:$PATH"
  sh bin/update-workbox.sh
  eslint src/album/AlbumSongs{,.pages.test}.jsx src/personal/defaultViews{,.test}.js \
    src/dataProvider/{albumRequests.test,wrapperDataProvider}.js --max-warnings 0
  vitest run --maxWorkers="${TEST_JOBS:-2}"
  VITE_FAVOURITES_HOME=true npm run build -- --sourcemap=false
)

export GOOS=linux GOARCH=amd64 CGO_ENABLED=1
export CC="zig cc -target x86_64-linux-musl -dynamic"
export CXX="zig c++ -target x86_64-linux-musl -dynamic"
tags=$(./release/build-tags.sh)
go build -mod=readonly -p "${GOMAXPROCS:-3}" -trimpath -buildvcs=false -tags="$tags" \
  -ldflags="-s -w -linkmode=external -extldflags '-s -dynamic' -X github.com/navidrome/navidrome/consts.gitSha=759695ae-pages3 -X github.com/navidrome/navidrome/consts.gitTag=v0.66.0" \
  -o navidrome-pages .
go mod verify
./release/verify-binary.sh navidrome-pages
file navidrome-pages | grep -q 'dynamically linked.*ld-musl-x86_64'
( set -C; cat navidrome-pages > "$2" )
chmod 755 "$2"
shasum -a 256 "$2"
