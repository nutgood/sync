#!/usr/bin/env bash
# Run under npm run build:example to use the workspace TypeScript and Vite.
# Pack and install in isolation so a missing export, type or worker fails here.
# Set SYNC_SDK_ARCHIVE to the absolute path of a package from package-sdk.py.
set -euo pipefail
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
app=$(mktemp -d)
trap 'rm -rf -- "$app"' EXIT
cp "$source_dir"/{index.html,*.ts,tsconfig.json} "$app/"
cd -- "$app"
printf '%s\n' '{"private":true,"type":"module"}' > package.json
archive=${SYNC_SDK_ARCHIVE:-./$(npm pack --offline --ignore-scripts --silent "$source_dir/../dist")}
deps=("$archive")
if [[ ${DRIVE_BENCH_OUTPUT:-} == download ]]; then
    # Only the application that exports ZIP files needs an archive library.
    # This version is already cached by the workspace's npm ci.
    deps+=(fflate@0.8.4)
    cp -R "$source_dir/exports" .
    sed 's|src="./test.ts"|src="./exports/download-test.ts"|' "$source_dir/index.html" >index.html
fi
npm install --offline --ignore-scripts --no-audit --no-fund "${deps[@]}"
tsc -p tsconfig.json
if [[ ${SYNC_SDK_STATIC:-0} == 1 ]]; then
    cp "$source_dir/static.config.mjs" vite.config.mjs
    mkdir -p public/assets
    cp -R node_modules/@fsync/browser/. public/assets/
fi
vite build --target es2022 --outDir "$source_dir/dist" --emptyOutDir
