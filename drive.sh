#!/usr/bin/env bash
set -euo pipefail
umask 077

die() { printf 'Drive: %s\n' "$*" >&2; exit 1; }
target=${CARGO_TARGET_DIR:-}
if [[ -n $target && $target != /* ]]; then target="$PWD/$target"; fi
cd -- "$(dirname -- "$0")"
export CARGO_TARGET_DIR="${target:-$PWD/target}"
export PATH="$HOME/.cargo/bin:$PATH"
server="$CARGO_TARGET_DIR/release/drive"
bundle="$CARGO_TARGET_DIR/drive-bundle/drive"
wasm=wasm32-unknown-unknown

check_rust() {
    if ! command -v cargo >/dev/null || ! command -v rustc >/dev/null; then
        die 'Install stable Rust with rustup and a native C/C++ build toolchain.'
    fi
    rustc -V | awk -F '[ .]' '$2 > 1 || ($2 == 1 && $3 >= 90) { ok=1 } END { exit !ok }' ||
        die 'Rust 1.90 or later required. With rustup, the release in rust-toolchain.toml installs automatically.'
}

check_node() {
    command -v npm >/dev/null || die "Install npm with Node.js 24."
    node -e '
        const [major, minor] = process.versions.node.split(".").map(Number);
        if (!(major > 22 || major === 22 && minor >= 12 || major === 20 && minor >= 19)) process.exit(1)
    ' || die 'Install Node.js 24 with npm.'
}

# Playwright runs the tab handoff tests in its own Node process.
check_tab_tests() {
    check_node
    node -e 'if (typeof globalThis.navigator?.locks?.query !== "function") process.exit(1)' ||
        die 'Tab tests need Web Locks in Node.js. Install Node.js 24.5 or later.'
}

ensure_packages() {
    # Reuse an existing npm install, including one made outside the launcher.
    if ! npm ls --depth=0 --include=dev >/dev/null 2>&1 || ! node -e '
        const locked = require("./package-lock.json").packages;
        const installed = require("./node_modules/.package-lock.json").packages;
        for (const [path, pkg] of Object.entries(installed))
            if (locked[path]?.version !== pkg.version) process.exit(1);
    ' 2>/dev/null; then
        npm ci --include=dev --no-audit --no-fund
    fi
}

ensure_browser() {
    local browser
    browser="${DRIVE_BROWSER:-chromium}"
    case "$browser" in chromium|firefox|webkit) ;; *) die 'Use chromium, firefox or webkit in DRIVE_BROWSER.' ;; esac
    if [[ -z ${DRIVE_BROWSER_PATH:-} && ( $browser != chromium || -z ${CHROMIUM_PATH:-} ) ]]; then
        ./node_modules/.bin/playwright install "$browser"
    fi
}

ensure_wasm_cc() {
    # sqlite-wasm-rs builds its bundled SQLite using the Wasm target of Clang.
    # Honour explicit cross-toolchains, then try the system and finally Nix.
    local cc=${CC_wasm32_unknown_unknown:-clang} ar=${AR_wasm32_unknown_unknown:-llvm-ar}
    if command -v "$cc" >/dev/null && command -v "$ar" >/dev/null; then return; fi
    if command -v nix >/dev/null && [[ $cc == clang && $ar == llvm-ar ]]; then
        local d="$CARGO_TARGET_DIR/drive-tools"
        mkdir -p "$d"
        if [[ ! -x $d/wasm-clang/bin/clang ]]; then
            nix build --out-link "$d/wasm-clang" nixpkgs#llvmPackages.clang-unwrapped
        fi
        if [[ ! -x $d/wasm-llvm/bin/llvm-ar ]]; then
            nix build --out-link "$d/wasm-llvm" nixpkgs#llvmPackages.llvm
        fi
        export PATH="$d/wasm-clang/bin:$d/wasm-llvm/bin:$PATH"
        return
    fi
    die 'Install Clang with the WebAssembly target and llvm-ar (on Debian, clang and llvm).'
}

ensure_wasm() {
    local tool=$1 sqlite=${2:-1} version
    check_node
    if [[ $sqlite == 1 ]]; then ensure_wasm_cc; fi
    if ! compgen -G "$(rustc --print target-libdir --target "$wasm")/libstd-*.rlib" >/dev/null; then
        command -v rustup >/dev/null || die "Install the Rust standard library for $wasm."
        rustup target add "$wasm"
    fi
    version=$(awk -F '"' '/^name = "wasm-bindgen"$/ { getline; print $2; exit }' Cargo.lock)
    [[ -n $version ]] || die 'Missing wasm-bindgen version in Cargo.lock.'
    if [[ $("$tool" --version 2>/dev/null || true) == "$tool $version" ]]; then return; fi
    # Use a bare command name for Cargo's test runner so a target directory
    # containing spaces also works. Never replace the user's global tools.
    export PATH="$CARGO_TARGET_DIR/drive-tools/bin:$PATH"
    if [[ $("$tool" --version 2>/dev/null || true) != "$tool $version" ]]; then
        cargo install --locked --root "$CARGO_TARGET_DIR/drive-tools" \
            --version "=$version" --bin wasm-bindgen --bin wasm-bindgen-test-runner wasm-bindgen-cli
    fi
}

test_wasm() {
    ensure_wasm wasm-bindgen-test-runner
    CARGO_TARGET_WASM32_UNKNOWN_UNKNOWN_RUNNER=wasm-bindgen-test-runner \
        cargo test --locked --target "$wasm" -p fsync-client -p fsync-document -p fsync-sqlite -p fsync-prolly -p fsync-tree -p fsync-playground
}

build_sdk() {
    ensure_wasm wasm-bindgen "${SYNC_WASM_SQLITE:-1}"
    ./crates/fsync-web/build.sh
    (
        cd drive
        ensure_packages
        # Only the public SDK assets need to be readable by a separate
        # web server. Keep the launcher's private umask for device state.
        umask 022
        npm run build:sdk
    )
    printf 'Browser SDK built in crates/fsync-web/dist/\n'
}

build_example() {
    build_sdk
    (cd drive && npm run build:example)
    export DRIVE_SDK_TEST=1 DRIVE_WEB_BIN="$CARGO_TARGET_DIR/release/drive-web"
}

build_web() {
    ensure_wasm wasm-bindgen
    ./crates/fsync-web/build.sh --drive
    (
        cd drive
        ensure_packages
        npm run build
    )
}

build_bundle() {
    build_web
    DRIVE_EMBED_WEB="$PWD/drive/dist" cargo rustc --locked --release \
        -p drive --bin drive -- -C strip=symbols
    # Keep a distinct executable. A later workspace build can replace the
    # ordinary release binary with a development build that loads from disk.
    mkdir -p -- "$(dirname -- "$bundle")"
    local staging
    staging=$(mktemp "$bundle.XXXXXX")
    cp -- "$server" "$staging"
    chmod 0755 "$staging"
    mv -f -- "$staging" "$bundle"
    printf 'Bundled Drive executable in %s\n' "$bundle"
}

case "${1:-}" in
    playground|test-playground)
        [[ $1 == test-playground || $# == 1 ]] || die 'Usage: drive.sh playground'
        command -v python3 >/dev/null || die 'Install Python 3 to package the dependency notices.'
        check_rust
        ensure_wasm wasm-bindgen
        umask 022
        ./crates/fsync-web/build.sh --playground
        (cd drive && ensure_packages && npm run build:playground)
        printf 'Open dist/sync-playground.html or host the files in dist/playground/\n'
        if [[ $1 == test-playground ]]; then
            shift
            cd drive
            ensure_browser
            exec npm run test:playground -- "$@"
        fi
        exit 0
        ;;
    office)
        shift
        check_node
        exec node drive/install-office.mjs "$@"
        ;;
    proof)
        [[ $# == 1 ]] || die 'Usage: drive.sh proof'
        check_rust
        exec cargo test --locked -p fsync-e2e --test e2e -- \
            drive_checkpoint_proof returning_device_released_checkpoint --nocapture --test-threads=1
        ;;
    proof-web|proof-host)
        [[ $# == 1 ]] || die "Usage: drive.sh $1"
        check_rust
        features=()
        if [[ $1 == proof-web ]]; then
            build_web
        else
            # CI reuses the native driver's cached build and embedded app.
            features=(--features foundationdb)
        fi
        # Run a private test process with a controllable clock. Cargo reports
        # the actual path even when the target directory has moved.
        host=$(cargo test --locked --release --no-run -p drive "${features[@]}" --message-format=json | node -e '
            const lines = require("node:readline").createInterface({input:process.stdin, crlfDelay:Infinity});
            lines.on("line", line => {
                const msg = JSON.parse(line);
                if (msg.message?.rendered) process.stderr.write(msg.message.rendered);
                if (msg.executable && msg.profile.test && msg.target.name === "drive")
                    console.log(msg.executable);
            });
        ')
        [[ -x "$host" ]] || die 'Missing Drive test executable.'
        if [[ $1 == proof-host ]]; then printf '%s\n' "$host"; exit 0; fi
        export DRIVE_PROOF_HOST="$host"
        cd drive
        ensure_browser
        exec npm test -- --config playwright.proof.ts
        ;;
    storage)
        shift
        check_rust
        exec cargo run --release --locked -p fsync-bench -- storage "$@"
        ;;
    test-wasm)
        [[ $# == 1 ]] || die 'Usage: drive.sh test-wasm'
        check_rust
        test_wasm
        exit 0
        ;;
    build-sdk)
        [[ $# == 1 ]] || die 'Usage: drive.sh build-sdk'
        check_rust
        build_sdk
        exit 0
        ;;
    test-writes)
        shift
        check_rust
        if ! command -v postgres >/dev/null && command -v pg_config >/dev/null; then export PATH="$(pg_config --bindir):$PATH"; fi
        for tool in postgres pg_ctl initdb; do
            command -v "$tool" >/dev/null || die "Install PostgreSQL 19 or put its bin directory on PATH."
        done
        cargo build --locked --release -p drive -p drive-web
        build_example
        ./crates/fsync-web/build.sh --drive
        cd drive
        npm run build:drive
        npm run build:admin
        ensure_browser
        unset DRIVE_TEST_BUNDLE DRIVE_BENCH_WEB DRIVE_BENCH_LAYOUT
        export DRIVE_BIN="$server" DRIVE_BENCH_WEB_BIN="$DRIVE_WEB_BIN" DRIVE_WRITE_BUDGET=1
        exec npm test -- --workers=1 tests/write-budget.spec.ts "$@"
        ;;
    test-sdk|bench-sdk)
        command=$1
        shift
        check_rust
        if [[ $command == test-sdk ]]; then
            check_tab_tests
        else
            [[ $# == 0 ]] || die 'Usage: drive.sh bench-sdk'
            ensure_wasm wasm-bindgen
            ./crates/fsync-web/build.sh --drive
        fi
        cargo build --locked --release -p drive -p drive-web
        build_example
        cd drive
        export DRIVE_BIN="$server"
        npm run build:admin
        ensure_browser
        if [[ $command == bench-sdk ]]; then
            npm run build:drive
            exec bash tests/benchmark/run.sh
        fi
        exec npm test -- --workers=1 tests/sdk.spec.ts tests/sdk-lifecycle.spec.ts tests/sdk-removal.spec.ts tests/sdk-enrollment.spec.ts tests/sdk-values.spec.ts tests/sdk-login.spec.ts tests/sdk-renewal.spec.ts tests/sdk-bench.spec.ts tests/sdk-data-bench.spec.ts "$@"
        ;;
    test-helm)
        [[ "${DRIVE_TEST_KIND_CONTEXT:-}" == kind-?* ]] || die 'Set DRIVE_TEST_KIND_CONTEXT to your disposable kind context.'
        check_node
        shift
        cd drive
        ensure_packages
        ensure_browser
        exec npm test -- --config playwright.helm.ts "$@"
        ;;
    test-compose)
        if ! command -v docker >/dev/null || ! docker compose version >/dev/null; then
            die 'Install Docker with Compose and grant your account access to the daemon.'
        fi
        check_node
        shift
        cd drive
        ensure_packages
        ensure_browser
        exec npm test -- --config playwright.compose.ts "$@"
        ;;
esac

check_rust
case "${1:-}" in
    build-web)
        [[ $# == 1 ]] || die 'Usage: drive.sh build-web'
        build_web
        exit 0
        ;;
    bundle)
        [[ $# == 1 ]] || die 'Usage: drive.sh bundle'
        build_bundle
        exit 0
        ;;
    test)
        shift
        check_tab_tests
        build_bundle
        cargo test --locked --release -p drive -p drive-web
        cargo build --locked --release -p drive-web
        export DRIVE_WEB_BIN="$CARGO_TARGET_DIR/release/drive-web"
        test_wasm
        build_example
        cargo build --locked --release -p fsync-client-native --features oidc --bins
        export DRIVE_SERVICE_BIN="$CARGO_TARGET_DIR/release/fsync-service"
        export DRIVE_NATIVE_BIN="$CARGO_TARGET_DIR/release/fsync"
        case "$(uname -s)" in
            Darwin|Linux)
                cargo build --locked --release -p drive-desktop
                export DRIVE_DESKTOP_BIN="$CARGO_TARGET_DIR/release/drive-desktop"
                ;;
        esac
        cd drive
        export DRIVE_BIN="$bundle" DRIVE_TEST_BUNDLE=1
        npm run build:admin
        npm run build:drive
        ensure_browser
        exec npm test -- "$@"
        ;;
esac

cargo build --locked --release -p drive
case "${1:-}" in
    invite|--help|-h|--version|-V) exec "$server" "$@" ;;
    build) [[ $# == 1 ]] || die 'Usage: drive.sh build'; build_web ;;
    *)
        if [[ ${1:-} == run ]]; then shift; fi
        build_web >&2
        exec "$server" "$@"
        ;;
esac
