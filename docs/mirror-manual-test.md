# Mirror manual test checklist

Run these checks in a COSMIC Wayland session that advertises explicit output
mirroring. Keep a terminal available to inspect structured application logs.

## Universal minimal-apply policy

1. Repeat Apply and Revert for a mode or refresh-rate change, position, scale,
   transform, enable, disable, Mirror entry/source change, and Mirror-to-Extend.
2. For every operation, verify the log reports a non-mutating preflight without
   a compositor test.
3. Verify Apply and Restore mention only changed heads. For mode, position,
   scale, and transform edits, verify only the changed property is submitted.
   For enablement and Mirror membership, verify the structural action contains
   no physical properties.
4. Keep native Wayland and XWayland applications open throughout the matrix.
   No operation may restart the graphical session, power-cycle unrelated
   displays, or terminate either application.

## Two displays

1. Select a display, choose Mirror, and verify only that display is initially
   selected.
2. Select a second display and change the source in both directions.
3. Verify the dialog says each display keeps its current physical settings.
4. Accept the dialog and verify the canvas draft changes, but the physical
   displays do not change before Apply.
5. Apply, verify both displays show the same content, and choose Keep changes.
6. Confirm logs identify the source and target, report no physical property
   changes, and the resulting compositor snapshot reports the explicit mirror
   relationship.

## Independent modes and application survival

1. Put the laptop at 144 Hz and an external display at 60 Hz.
2. Record the PIDs of at least one native Wayland application and one XWayland
   application.
3. Apply Mirror and verify both displays retain their original refresh rates.
4. Verify neither display performs a full power cycle and both recorded PIDs
   remain alive.
5. Repeat the same workflow in COSMIC Settings and compare the visible result.
6. If COSMIC reports no active mode for an existing mirror target, add another
   display to the group and verify only the new target changes.
7. Repeat with debug logging enabled. Verify preflight completes without a
   compositor test, Apply submits a minimal `Mirror` structural transition,
   observes the requested source, and does not submit final display settings
   for a pure Mirror change.
8. Change the source of an existing Mirror group and repeat the checks above.
   Neither the Wayland nor XWayland application PID may change.

## Isolation and restoration

1. With three or more outputs, mirror only two.
2. Verify every setting and position on the unrelated output remains unchanged.
3. Choose Extend and verify the previous positions, modes, scales, transforms,
   enabled states, and XWayland primary choice are retained.
4. Apply Extend, choose Keep, and verify the former targets immediately show
   independent content; Identify must show each target's own number.
5. Restart the application and verify it still reports and physically uses
   Extend.
6. Restart the application while Mirror is active, choose Extend, and verify
   targets for which COSMIC reports no current mode still reappear as
   independent, configurable displays.
7. If COSMIC reports a target at the source position, verify Extend places it
   beside the existing layout and allows it to be dragged normally.
8. If the mirrored target is XWayland primary, verify Mirror does not move the
   primary designation to the source.
9. Repeat Mirror to Extend with debug logging enabled. Verify preflight
   completes without a compositor test, Apply submits a minimal unmirror
   transition, observes the target as independent, and applies a second layout
   transaction only when needed. No five-second timeout or automatic rollback
   should occur.
10. Apply Mirror and choose Revert during confirmation. Verify rollback uses a
    minimal unmirror transition before restoring independent properties, and
    that no application exits or restarts.

## Extended enablement

1. Start with at least two independently extended displays and applications
   open on both.
2. Disable one non-primary display and apply. Verify the remaining displays do
   not all go black, the graphical session is not restarted, and the open
   applications remain running.
3. Re-enable that display and apply. Verify the same session remains active and
   the display returns with the mode, scale, transform, and position selected
   by the compositor. Apply must become clean after confirmation; adjust any
   property that differs from the previous value in a separate operation.
4. Revert both an enable and a disable operation during confirmation. Verify
   the exact pre-change enabled state and layout return.
5. Repeat both directions with debug logging enabled. Verify preflight
   completes without a compositor test and a minimal structural transition is
   submitted. No second physical-property transaction may target the newly
   activated display; changes requested for other displays may still produce a
   final transaction.

## Identification

1. With one independent output and a two-output Mirror group, choose Identify
   displays.
2. Verify the independent display shows its own number and both mirrored
   displays show the same combined label, such as `1 + 3`.
3. Verify identification does not change, interrupt, or reapply the active
   display configuration.
4. Trigger Identify during an incomplete or failed display transaction and
   verify no surfaces are created.
5. Verify every identification surface disappears after three seconds even
   while display refresh work is pending.
6. Close a recoverable transaction error and verify Identify becomes available
   again after the service and Wayland output inventory refresh.

## Arrangement canvas

1. Create a Mirror group from two displays while a third remains independent.
2. Verify the group is represented by one monitor card rather than overlapping
   physical cards.
3. Verify its badge contains both numbers, such as `1 + 3`, and the source
   `manufacturer - model` and connector remain on separate lines.
4. Select the shared card and verify a COSMIC tab appears for every group
   member, with the source first.
5. Verify the source tab exposes the complete display settings and every target
   tab exposes only Enabled.
6. Disable a target and verify it remains in the shared card and tab list. Its
   number alone must be crossed by `/` in the group badge; enabled numbers and
   `+` separators must remain untouched.
7. Try to disable the source while targets are active. Cancel the warning and
   verify nothing changes; repeat and confirm, then verify the source and all
   targets are disabled while their Mirror membership remains visible.
8. Re-enable the source and then individual targets from their tabs. Verify no
   target is enabled automatically.
9. Select either group member and verify the shared card is highlighted; drag
   it and verify the source moves as the logical group representative.

## Safety and hot-plug

1. Apply a valid mirror proposal and do not confirm it; verify automatic
   rollback after 20 seconds.
2. Apply again and choose Revert; verify the pre-apply configuration returns,
   the canvas regroups the displays, Mirror becomes selected, and no
   five-second Restore timeout is reported.
3. Disconnect a selected output while the dialog is open; verify the proposal
   closes and requires review.
4. Disconnect an output during confirmation; verify the transaction safely
   reverts or reports a recoverable failure without leaving all outputs off.
5. Run in a session without the COSMIC explicit-mirror extension and verify the
   dialog accurately reports the unsupported capability.
6. Leave an already satisfied `pending_rollback` in the state file and restart
   the application. Verify startup clears it without submitting
   `TransactionId(0)` and without waiting for the five-second backend timeout.
7. Repeat with a pending rollback that differs only in XWayland primary. Verify
   the log reports a `primary-only` transaction, never reports
   `submitted display transaction`, observes the new primary, and clears the
   rollback without timing out.
8. Repeat with a disabled output whose saved mode, position, scale, or transform
   is absent or different in the live compositor snapshot. Verify those saved
   values remain available for the next activation, while startup treats the
   rollback as satisfied and submits no empty output configuration.
