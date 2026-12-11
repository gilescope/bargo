#!/bin/bash
# This script builds with static curl, and verifies that fetching works.

set -ex

if [[ -z "$RUNNER_TEMP" ]]
then
    echo "RUNNER_TEMP must be set"
    exit 1
fi

if [ ! -f Cargo.toml ]; then
    echo "Must be run from root of project."
    exit 1
fi


# Building openssl on Windows is a pain.
if [[ $(rustc -Vv | grep host:) != *windows* ]]; then
    FEATURES='vendored-openssl,curl-sys/static-curl,curl-sys/force-system-lib-on-osx'
    export LIBZ_SYS_STATIC=1
fi

# bargo: a flake (about 1 run in 4) loses libnghttp2-sys's headers from
# buck-out before curl-sys compiles against them. Show the directory before the
# build, and after a failure, with what buck2 says it materialized there.
nghttp2() {
    find target/bargo/buck-out/v2/art -maxdepth 4 -type d \
        -path '*libnghttp2-sys-build-script-build*' -name out 2>/dev/null | head -3 |
        while read -r out; do echo "== $out"; find "$out" -maxdepth 5 | head -40; done
}
nghttp2 || true
if ! cargo build --features "$FEATURES"; then
    set +x
    echo "::group::bargo: libnghttp2-sys outputs after the failure"
    nghttp2 || true
    find target/debug/build -maxdepth 3 -path '*nghttp2*' -exec ls -ld {} + || true
    (cd target/bargo && buck2 log what-materialized 2>/dev/null | grep -i nghttp2 | head -40) || true
    echo "::endgroup::"
    exit 1
fi
export CARGO_HOME=$RUNNER_TEMP/chome
target/debug/bargo fetch
rm -rf $CARGO_HOME
