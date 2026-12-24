#!/usr/bin/env bash
# Run under npm run build:example to use the workspace TypeScript and Vite.
# Pack and install in isolation so a missing export, type or worker fails here.
set -euo pipefail
source_dir=$(cd -- "$(dirname -- "$0")" && pwd)
app=$(mktemp -d)
trap 'rm -rf -- "$app"' EXIT
cp "$source_dir"/{index.html,*.ts,tsconfig.json} "$app/"
cd -- "$app"
printf '%s\n' '{"private":true,"type":"module"}' > package.json
archive=$(npm pack --offline --ignore-scripts --silent "$source_dir/../dist")
npm install --offline --ignore-scripts --no-audit --no-fund "./$archive"
tsc -p tsconfig.json
if [[ ${SYNC_SDK_STATIC:-0} == 1 ]]; then
    cp "$source_dir/static.config.mjs" vite.config.mjs
    mkdir -p public/assets
    cp -R "$source_dir/../dist/." public/assets/
fi
vite build --target es2022 --outDir "$source_dir/dist" --emptyOutDir
