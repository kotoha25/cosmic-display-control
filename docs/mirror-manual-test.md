# Mirror manual test checklist

Run these checks in a COSMIC Wayland session that advertises explicit output
mirroring. Keep a terminal available to inspect structured application logs.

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
9. Repeat Mirror to Extend with debug logging enabled. Verify the log skips the
   compositor test, submits a minimal unmirror transition, observes the target
   as independent, and applies a second layout transaction only when needed.
   No five-second timeout or automatic rollback should occur.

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
4. Select either group member and verify the shared card is highlighted; drag
   it and verify the source moves as the logical group representative.

## Safety and hot-plug

1. Apply a valid mirror proposal and do not confirm it; verify automatic
   rollback after 20 seconds.
2. Apply again and choose Revert; verify the pre-test configuration returns,
   the canvas regroups the displays, Mirror becomes selected, and no
   five-second Restore timeout is reported.
3. Disconnect a selected output while the dialog is open; verify the proposal
   closes and requires review.
4. Disconnect an output during confirmation; verify the transaction safely
   reverts or reports a recoverable failure without leaving all outputs off.
5. Run in a session without the COSMIC explicit-mirror extension and verify the
   dialog accurately reports the unsupported capability.
