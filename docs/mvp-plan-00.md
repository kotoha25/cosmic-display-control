# Prompt 00 implementation plan

1. Establish pure display models, validation, presets, snapping, and tests.
2. Add versioned atomic persistence and a deterministic transaction coordinator.
3. Implement a mock backend and a capability-aware Wayland backend.
4. Build the full settings application and compact applet from shared state.
5. Document limitations and run formatting, tests, Clippy, and checks.

The implementation never treats request submission as compositor confirmation
and preserves a recoverable active output configuration.
