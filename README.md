# COSMIC Display Control

Native, capability-aware display configuration for the COSMIC desktop. The
package contains a full settings application and a compact panel applet.

## Current MVP

- Enumerates output-management heads and reports name, manufacturer, model,
  mode, refresh rate, scale, orientation, position, enabled state, and the
  XWayland primary output.
- Edits enablement, primary output, resolution, refresh rate, scale,
  orientation, and logical position.
- Provides a drag-and-drop arrangement canvas with edge snapping, horizontal
  insertion by neighboring display halves, and keyboard-accessible position
  controls.
- Provides Internal/External display filters and an exclusive Mirror/Extend
  layout selector.
- Tests and applies complete configurations through `wlr-output-management`.
- Uses `cosmic-output-management` only when advertised for explicit mirroring,
  precise scale, and XWayland-primary support.
- Requires confirmation for every applied change and automatically restores
  the last configuration after 20 seconds.
- Keeps Apply and the 20-second Keep/Revert confirmation controls visible in a
  fixed action bar.
- Persists confirmed and pending rollback configurations atomically using
  stable hardware evidence rather than transient Wayland object IDs.
- Includes deterministic one-, two-, three-, and four-monitor simulations.

Unsupported protocol features remain unavailable and are never reported as
successful. Connector-based internal/external classification is explicitly
treated as inferred.

## Run

```sh
cargo run --bin cosmic-display-control
cargo run --bin cosmic-display-control -- --simulate=2
cargo run --bin cosmic-display-control-applet
```

The simulation accepts `--simulate=1`, `2`, `3`, or `4` and never needs a
Wayland compositor or physical monitor.

Use `just run-simulated`, `just run-applet`, and `just test` for the common
development workflows.

## Keyboard use

Tab and Shift+Tab traverse controls, Space/Enter activate them, and the arrow
buttons move the selected output in ten-logical-pixel increments with the same
edge snapping as pointer dragging. “Keep changes” and “Revert” remain in the
normal focus order during the visible countdown.

## State and recovery

State is stored under
`$XDG_STATE_HOME/cosmic-display-control/display-state.ron`, falling back to
`$HOME/.local/state`. A pending rollback is restored on the next start. Empty
or version-0 state migrates to version 1; corrupt data is quarantined beside
the original file.

## Known protocol limitations

- Wayland has no universal “primary display” concept. The available COSMIC
  extension controls only the output advertised as primary to XWayland.
- True mirroring requires `zcosmic_output_manager_v1`; identical positions are
  never used as a silent substitute.
- `wlr-output-management` does not enumerate accepted fractional scales. Scale
  choices are conservative and compositor-tested before application.
- If output-management is absent, configuration is unavailable rather than
  simulated. Use the mock mode for development.
- The MVP identifies displays in the arrangement view. Per-output layer-shell
  number overlays remain capability-gated until the UI and backend Wayland
  output objects can be matched without crossing connection ownership.

## Quality

```sh
cargo fmt --check
cargo test --all-features
cargo clippy --all-features -- -W clippy::pedantic
cargo check --all-features
```

Ordinary tests use the mock backend and do not access hardware.
