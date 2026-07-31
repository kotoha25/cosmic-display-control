#!/usr/bin/env bash
set -euo pipefail

script_dir=$(CDPATH= cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/.." && pwd)
output_arg=${1:-dist}

case "$output_arg" in
    /*) output_dir=$output_arg ;;
    *) output_dir=$repo_root/$output_arg ;;
esac

package_name=cosmic-display-control
appid=io.github.kotoha25.CosmicDisplayControl
package_ref=$(cargo pkgid --manifest-path "$repo_root/Cargo.toml" -p "$package_name")
version_fragment=${package_ref##*#}
version=${version_fragment##*@}
architecture=$(dpkg --print-architecture)
target_dir=${CARGO_TARGET_DIR:-$repo_root/target}

case "$target_dir" in
    /*) ;;
    *) target_dir=$repo_root/$target_dir ;;
esac

if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "Cargo package version is not a stable semantic version: $version" >&2
    exit 1
fi

for command in cargo dpkg dpkg-deb dpkg-parsechangelog dpkg-shlibdeps gzip install; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "Required packaging command is unavailable: $command" >&2
        exit 1
    fi
done

changelog=$repo_root/debian/changelog
changelog_version=$(dpkg-parsechangelog --file "$changelog" --show-field Version)
if [[ $changelog_version != "$version" ]]; then
    echo "Debian changelog version $changelog_version does not match Cargo version $version" >&2
    exit 1
fi

if command -v desktop-file-validate >/dev/null 2>&1; then
    desktop-file-validate "$repo_root/resources/app.desktop"
    desktop-file-validate "$repo_root/resources/applet.desktop"
fi

if command -v appstreamcli >/dev/null 2>&1; then
    appstreamcli validate --no-net "$repo_root/resources/app.metainfo.xml"
fi

cargo build \
    --manifest-path "$repo_root/Cargo.toml" \
    --release \
    --locked \
    --all-features \
    --bins

settings_binary=$target_dir/release/$package_name
applet_binary=$target_dir/release/$package_name-applet

for binary in "$settings_binary" "$applet_binary"; do
    if [[ ! -x $binary ]]; then
        echo "Expected release binary was not produced: $binary" >&2
        exit 1
    fi
done

work_dir=$(mktemp -d "${TMPDIR:-/tmp}/cosmic-display-control-deb.XXXXXX")
trap 'rm -rf -- "$work_dir"' EXIT

package_root=$work_dir/package
debian_dir=$work_dir/debian
mkdir -p "$package_root/DEBIAN" "$debian_dir"

install -Dm0755 "$settings_binary" "$package_root/usr/bin/$package_name"
install -Dm0755 "$applet_binary" "$package_root/usr/bin/$package_name-applet"
install -Dm0644 "$repo_root/resources/app.desktop" \
    "$package_root/usr/share/applications/$appid.desktop"
install -Dm0644 "$repo_root/resources/applet.desktop" \
    "$package_root/usr/share/applications/${appid}Applet.desktop"
install -Dm0644 "$repo_root/resources/app.metainfo.xml" \
    "$package_root/usr/share/metainfo/$appid.metainfo.xml"
install -Dm0644 "$changelog" \
    "$package_root/usr/share/doc/$package_name/changelog"
gzip -9n "$package_root/usr/share/doc/$package_name/changelog"
install -Dm0644 "$repo_root/LICENSE" \
    "$package_root/usr/share/doc/$package_name/copyright"

if command -v strip >/dev/null 2>&1; then
    strip --strip-unneeded \
        "$package_root/usr/bin/$package_name" \
        "$package_root/usr/bin/$package_name-applet"
fi

cat >"$debian_dir/control" <<EOF
Source: $package_name
Section: utils
Priority: optional
Maintainer: kotoha25 <kotoha25@users.noreply.github.com>

Package: $package_name
Architecture: $architecture
Description: Native display configuration for the COSMIC desktop
EOF

dependency_output=$(
    cd "$work_dir"
    dpkg-shlibdeps \
        -O \
        -e"$package_root/usr/bin/$package_name" \
        -e"$package_root/usr/bin/$package_name-applet"
)
dependencies=${dependency_output#shlibs:Depends=}
installed_size=$(du -sk "$package_root/usr" | cut -f1)

cat >"$package_root/DEBIAN/control" <<EOF
Package: $package_name
Version: $version
Section: utils
Priority: optional
Architecture: $architecture
Maintainer: kotoha25 <kotoha25@users.noreply.github.com>
Depends: $dependencies
Installed-Size: $installed_size
Homepage: https://github.com/kotoha25/cosmic-display-control
Description: Native display configuration for the COSMIC desktop
 Configure layouts, modes, mirroring, profiles, and display automation from
 COSMIC settings or the accompanying panel applet.
EOF

chmod -R go-w "$package_root"
mkdir -p "$output_dir"
package_path=$output_dir/${package_name}_${version}_${architecture}.deb
dpkg-deb --root-owner-group --build "$package_root" "$package_path"

echo "$package_path"
