#!/usr/bin/env bash
set -euo pipefail

script_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)
package_name=cosmic-display-control
version=${1:-}
tag=v$version
release_files=(Cargo.toml Cargo.lock debian/changelog resources/app.metainfo.xml)
committed=false
files_modified=false
changelog_tmp=

restore_on_error() {
    status=$?
    if [[ -n $changelog_tmp ]]; then
        rm -f -- "$changelog_tmp"
    fi
    if [[ $status -ne 0 && $committed == false && $files_modified == true ]]; then
        git -C "$repo_root" restore --staged -- "${release_files[@]}" 2>/dev/null || true
        git -C "$repo_root" restore -- "${release_files[@]}" 2>/dev/null || true
    fi
    exit "$status"
}
trap restore_on_error EXIT

if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Usage: just tag MAJOR.MINOR.PATCH (without a v prefix)" >&2
    exit 1
fi

if [[ $(git -C "$repo_root" branch --show-current) != main ]]; then
    echo "Release tags must be prepared from the main branch" >&2
    exit 1
fi

if [[ -n $(git -C "$repo_root" status --porcelain) ]]; then
    echo "Release preparation requires a clean working tree" >&2
    exit 1
fi

if git -C "$repo_root" rev-parse --verify --quiet "refs/tags/$tag" >/dev/null; then
    echo "Tag already exists: $tag" >&2
    exit 1
fi

current_version_fragment=$(cargo pkgid --manifest-path "$repo_root/Cargo.toml" -p "$package_name")
current_version_fragment=${current_version_fragment##*#}
current_version=${current_version_fragment##*@}
files_modified=true

if [[ $current_version != "$version" ]]; then
    sed -i -E \
        "0,/^version = \"[^\"]+\"/s//version = \"$version\"/" \
        "$repo_root/Cargo.toml"
fi

metainfo=$repo_root/resources/app.metainfo.xml
if grep -Fq "<release version=\"$version\"" "$metainfo"; then
    echo "AppStream already contains release $version" >&2
    exit 1
fi

release_date=${RELEASE_DATE:-$(date -u +%F)}
if grep -Fq "  <releases>" "$metainfo"; then
    sed -i \
        "/  <releases>/a\    <release version=\"$version\" date=\"$release_date\" />" \
        "$metainfo"
else
    sed -i \
        "/^<\/component>/i\  <releases>\n    <release version=\"$version\" date=\"$release_date\" />\n  </releases>" \
        "$metainfo"
fi

changelog=$repo_root/debian/changelog
release_timestamp=${RELEASE_TIMESTAMP:-$(date -R)}
changelog_tmp=$(mktemp "${TMPDIR:-/tmp}/cosmic-display-control-changelog.XXXXXX")
{
    printf '%s\n\n' "$package_name ($version) unstable; urgency=medium"
    printf '  * Publish COSMIC Display Control %s.\n\n' "$version"
    printf ' -- kotoha25 <kotoha25@users.noreply.github.com>  %s\n\n' "$release_timestamp"
    cat "$changelog"
} >"$changelog_tmp"
install -m0644 "$changelog_tmp" "$changelog"
rm -f -- "$changelog_tmp"
changelog_tmp=

cd "$repo_root"
cargo check
cargo fmt --all -- --check
cargo test --all-features
cargo clippy --all-features -- -W clippy::pedantic
"$repo_root/scripts/build-deb.sh" dist

git add -- "${release_files[@]}"
if git diff --cached --quiet; then
    echo "Release preparation did not change versioned files" >&2
    exit 1
fi

git commit -m "chore(release): prepare $tag"
committed=true
git tag -a "$tag" -m "COSMIC Display Control $tag"
trap - EXIT

echo "Created $tag. Publish it with: git push origin main $tag"
