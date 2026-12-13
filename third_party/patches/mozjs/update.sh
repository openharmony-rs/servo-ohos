#!/usr/bin/env bash
# Vendors mozjs into third_party/mozjs/: upstream servo/mozjs at the release tag of the
# `mozjs_sys` version in Cargo.lock (`mozjs-sys-v<version>`, the only tags upstream makes), with
# the patches in this directory applied.
#
#   ./update.sh                                Replace third_party/mozjs/ and stage it.
#   ./update.sh --check                        Compare third_party/mozjs/ with a fresh
#                                              vendoring; exit non-zero if they differ.
#   ./update.sh --export-patches <repo> <rev>  Replace the patches here with the commits from
#                                              the upstream tag to <rev> in the mozjs
#                                              checkout <repo>.
#
# Cargo.toml keeps the upstream `mozjs` dependency exactly as upstream Servo writes it and
# redirects `mozjs` to third_party/mozjs/ with `[patch.crates-io]`; `mozjs_sys` and the crates
# under mozjs-extracted-crates/ follow as its path dependencies. Only `mozjs` is patched, so that
# `./mach build --js-engine quickjs`, which replaces `mozjs`, leaves no unused patch. An upstream
# bump only needs upstream's Cargo.lock and a re-run of this script. The script fails if the
# tag's `mozjs` is not the version Cargo.toml requires, since Cargo would leave the patch unused.
#
# SpiderMonkey's prebuilt archive, which the build script of `mozjs_sys` would download by
# version, holds SpiderMonkey, the compiled glue (mozjs-sys/src/) and its bindings, all without
# the patches here. So one of the patches makes the build script build from source by default.
#
# UNUSED_PYTHON lists the packages under mozjs-sys/mozjs/third_party/python/ that are left out:
# SpiderMonkey bundles them for Firefox tooling, and no file of them is read when building it from
# source for Linux or OpenHarmony. If a build fails to import a Python module after a bump,
# take its package off the list; the script fails on a name that upstream no longer has.
set -euo pipefail

UPSTREAM=https://github.com/servo/mozjs.git
PYTHON_DIR=mozjs-sys/mozjs/third_party/python
UNUSED_PYTHON=(
    _venv aiohappyeyeballs aiosignal ansicon appdirs async_timeout build cbor2 certifi
    charset_normalizer click colorama compare_locales cookies diskarzhan dlmanager ecdsa esprima
    fluent.migrate fluent.syntax frozenlist gitignorant giturlparse iniparse jinxed json_e mako
    markdown_it_py mdurl mohawk moz_l10n mozilla_repo_urls mozilla_version multidict pathspec
    pip_tools ply polib propcache pyasn1 pyasn1_modules pygments pylru pyproject_hooks
    python_dateutil pyyaml redo requests requests_unixsocket responses rich rsa sentry_sdk
    setuptools slugid taskcluster taskcluster_urls tqdm urllib3 voluptuous vsdownload wheel
    yamllint yarl
)

cd "$(dirname "$0")"
repo_root=$(git rev-parse --show-toplevel)
vendored_dir=$repo_root/third_party/mozjs

usage() {
    sed -n '2,11s/^# \{0,1\}//p' "$0" >&2
    exit 2
}

sys_version=$(sed -n '/^name = "mozjs_sys"$/{n;s/^version = "\(.*\)"$/\1/p;}' "$repo_root/Cargo.lock")
if [ -z "$sys_version" ]; then
    echo "Could not find the mozjs_sys version in $repo_root/Cargo.lock" >&2
    exit 1
fi
upstream_commit=refs/tags/mozjs-sys-v$sys_version

if [ "${1-}" = --export-patches ]; then
    [ $# -eq 3 ] || usage
    repo=$2
    rev=$3
    rm -f ./*.patch
    git -C "$repo" format-patch --quiet --zero-commit --no-signature --no-numbered -o "$PWD" "$upstream_commit..$rev"
    echo "Exported $(ls ./*.patch 2>/dev/null | wc -l) patches to $PWD."
    exit 0
fi

check=false
if [ "${1-}" = --check ]; then
    check=true
    shift
fi
[ $# -eq 0 ] || usage

work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT

crate="$work/mozjs"
git init -q "$crate"
git -C "$crate" fetch -q --depth 1 "$UPSTREAM" "$upstream_commit"
git -C "$crate" checkout -q FETCH_HEAD
if ls ./*.patch > /dev/null 2>&1; then
    git -C "$crate" -c user.name=update.sh -c user.email=update.sh@invalid am -q --whitespace=nowarn "$PWD"/*.patch
fi

required=$(sed -n 's/^js = { package = "mozjs", version = "=\([^"]*\)".*/\1/p' "$repo_root/Cargo.toml")
vendored_version=$(sed -n '/^\[package\]$/,/^\[/s/^version = "\(.*\)"$/\1/p' "$crate/mozjs/Cargo.toml")
if [ -z "$required" ] || [ "$required" != "$vendored_version" ]; then
    echo "Cargo.toml requires mozjs '=$required', but mozjs-sys-v$sys_version has mozjs $vendored_version." >&2
    exit 1
fi

for package in "${UNUSED_PYTHON[@]}"; do
    if [ ! -d "$crate/$PYTHON_DIR/$package" ]; then
        echo "UNUSED_PYTHON lists $package, which is not in $PYTHON_DIR." >&2
        exit 1
    fi
done
unused_python="^$PYTHON_DIR/\\($(IFS='|'; echo "${UNUSED_PYTHON[*]}" | sed 's/\./\\./g; s/|/\\|/g')\\)/"

# Everything upstream tracks except its CI, its git configuration and the unused Python packages.
vendored="$work/vendored"
git -C "$crate" ls-files -z | grep -zv '^\.github/\|^\.gitignore$\|^\.gitattributes$' |
    grep -zv "$unused_python" | (cd "$crate" && cpio --quiet -0 -pdm "$vendored")

if $check; then
    # A build leaves the lock file of the vendored workspace behind, as the build scripts of the
    # glue crates run cbindgen, which runs `cargo metadata` there. It is ignored, as upstream does.
    [ ! -e "$vendored_dir/Cargo.lock" ] || cp "$vendored_dir/Cargo.lock" "$vendored/Cargo.lock"
    # Compare from outside the repository: its .gitattributes would otherwise normalize the line
    # endings of the fresh copy, which is not under third_party/mozjs/.
    cd "$work"
    if git diff --no-index --quiet "$vendored_dir" "$vendored"; then
        echo "third_party/mozjs/ is up to date."
        exit 0
    fi
    { git diff --no-index --stat "$vendored_dir" "$vendored" || true; } | sed "s#$vendored#(fresh)#"
    echo "third_party/mozjs/ differs from a fresh vendoring."
    exit 1
fi

rm -rf "$vendored_dir"
mv "$vendored" "$vendored_dir"
git -C "$repo_root" add --all --force third_party/mozjs
echo "Vendored and staged mozjs in third_party/mozjs/."
