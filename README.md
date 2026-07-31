# COSMIC Display Control

[![CI](https://github.com/kotoha25/cosmic-display-control/actions/workflows/ci.yml/badge.svg)](https://github.com/kotoha25/cosmic-display-control/actions/workflows/ci.yml)
[![License](https://img.shields.io/github/license/kotoha25/cosmic-display-control)](LICENSE)
[![GitHub stars](https://img.shields.io/github/stars/kotoha25/cosmic-display-control)](https://github.com/kotoha25/cosmic-display-control/stargazers)

A native display configuration utility and panel applet for the COSMIC™ desktop.

## Installation

### Debian, Ubuntu, and Pop!_OS

Download the latest `.deb` from the
[Releases](https://github.com/kotoha25/cosmic-display-control/releases) page,
then install it with APT:

```sh
sudo apt install ./cosmic-display-control_*_amd64.deb
```

To uninstall the package:

```sh
sudo apt remove cosmic-display-control
```

### Build from source

Install the build dependencies first:

```sh
sudo apt install cargo cmake just libexpat1-dev libfontconfig1-dev \
  libfreetype-dev libxkbcommon-dev pkg-config
```

Clone, build, and install COSMIC Display Control:

```sh
git clone https://github.com/kotoha25/cosmic-display-control.git
cd cosmic-display-control
cargo build --release
sudo just install
```

The settings application will then be available in the application library. To
add the applet, open the COSMIC panel settings, manage the panel applets, and add
**COSMIC Display Control**. If it does not appear immediately, reopen the panel
settings or sign out and back in so COSMIC can refresh the installed desktop
entries.

To uninstall a source installation:

```sh
sudo just uninstall
```

## Current features

- Configure each display's enabled state, resolution, refresh rate, scale,
  orientation, position, and primary status for X11 applications.
- Arrange displays visually with drag-and-drop, edge snapping, and accessible
  movement controls.
- Keep disabled displays visible and selectable in their saved positions, with
  grayscale styling and a clear strike-through indicator.
- Switch between extended layouts and mirrored displays, then configure the
  source and each display in the mirror group.
- Filter internal and external displays independently and identify connected
  displays from the arrangement panel.
- Apply only the requested display changes, leaving unrelated displays alone,
  with a 20-second confirmation and automatic recovery if changes are not kept.
- Save named profiles, import and export them, restore recent configurations,
  and adapt profiles safely when hardware or modes change.
- React to display and dock changes with configurable automation, desktop
  notifications, and Undo support.
- Select compatible profiles quickly from the COSMIC panel applet or open the
  full display settings.
- Show only the display settings supported by the current COSMIC session.

## Development

### Run from source

```sh
cargo run --bin cosmic-display-control
cargo run --bin cosmic-display-control -- --simulate=2
cargo run --bin cosmic-display-control-applet
```

The deterministic simulation accepts `--simulate=1`, `2`, `3`, or `4` and does
not require a Wayland compositor or physical monitors. The equivalent `just`
recipes are `just run-simulated` and `just run-applet`.

### Quality checks

```sh
cargo fmt --all -- --check
cargo test --all-features
cargo clippy --all-features -- -W clippy::pedantic
cargo build --all-features
```

Automated tests use the mock display backend and do not change the host's
display configuration.

### Build a release

Create a local Debian package with:

```sh
just package-deb
```

From a clean `main` branch, prepare and push a release tag with:

```sh
just tag 0.1.0
git push origin main v0.1.0
```

Pushing the tag creates a draft GitHub Release for manual review. See the
[release process](docs/releases.md) for dependencies, generated assets,
validation, failure recovery, and publication rules.

### Documentation

- [Architecture](docs/architecture.md)
- [Release process](docs/releases.md)
- [Profiles and automation](docs/profiles.md)
- [Mirror-mode manual test guide](docs/mirror-manual-test.md)
- [Supported protocols and known limitations](context/PROTOCOLS.md)

## License

COSMIC Display Control is released under the [Mozilla Public License 2.0](LICENSE).
