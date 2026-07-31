# Architecture decisions

## Boundaries

The package builds a shared library and two binaries. `domain` contains no
libcosmic, filesystem, or Wayland types. `service` owns observed, draft,
confirmed, and transaction state. UI modules emit intent and use application
services; they never construct protocol objects.

`OutputBackend`, `ConfigurationStore`, `Clock`, and `NotificationOverlay` are
substitution boundaries. The mock backend exercises the same complete
configuration API as the Wayland adapter.

The arrangement canvas converts pointer movement to logical display
coordinates and delegates snapping and validation to pure domain functions.
Enabled non-mirrored displays must remain in one edge-connected arrangement;
corner-only contact does not connect two displays. Pointer movement that leaves
a row compacts the vacated row in real time and is accepted only when the moved
display attaches to the remaining arrangement without overlap.
Pointer drags capture the canvas scale and origin at button press and reuse
that transform for both input conversion and drawing until release. The final
layout is fitted once after release, preventing layout edits from feeding back
into the active drag transform.
For horizontal rows, each neighboring display center is an insertion threshold.
Crossing one with the pointer atomically repacks that row in the new order while
preserving every display's vertical position. The drag anchor is then rebased
to the inserted display, so subsequent pointer movement remains continuous.
Displays in other rows and mirror groups do not participate.
Vertical movement uses the same rule before collision constraints are applied:
crossing the center of the nearest row above or below atomically compacts the
source row and inserts the display into the destination row by horizontal
center.

The arrow controls are structural rather than pixel nudges. Left and right swap
the selected display with its immediate row neighbor. Up and down remove it,
compact the source row, and either insert it into the nearest row in that
direction or create an attached row aligned to the former right neighbor (the
left neighbor is the fallback). Every arrow action publishes one atomic set of
positions and must preserve edge connectivity.

The arrangement canvas renders an active mirror group as one logical monitor
using the source output's geometry. Its badge lists every physical member
number, while its normal name and connector rows use the source output's
hardware data. Selection, primary state, and visibility filters consider all
group members; pointer interaction and movement remain anchored to the source.

Display identification is an integration concern owned by the full
application. It matches the application's `wl_output` inventory to observed
outputs by exact connector name and creates short-lived, input-transparent
layer-shell surfaces on each active logical output. Explicit mirror members are
treated as one visual group because the compositor may expose only one
`wl_output`; its shared card lists every member number (for example, `1 + 3`).
The domain provides the deterministic numbers shared by those surfaces and the
arrangement canvas; Wayland objects never enter the domain or display backend
interfaces.
These transient surfaces paint their rounded cards in Iced and disable
libcosmic's automatic `Auto::System` compositor radius hint. Applying that
hint before layer-shell configure establishes valid geometry can trigger
COSMIC's fatal `radius_too_large` protocol error.
Identification rejects dead `wl_output` proxies and any incomplete or
ambiguous correspondence before creating a surface. Surfaces are destroyed on
output changes and by both their short-lived task and the application's
periodic deadline check, so display backend work cannot leave cards behind.

The application keeps an explicit dirty editing draft. Periodic backend
refreshes update observed state and transaction timing without replacing that
draft. Hot-plug reconciliation matches hardware identity, preserves edits for
surviving outputs, removes disconnected outputs, and initializes new outputs
from the backend snapshot.

Mirror editing is also draft-only. The UI collects an explicit output set and
preferred source, while the domain creates a `MirrorPlan` that changes only the
explicit mirror relationships in a complete candidate configuration. Resolution,
refresh rate, scale, transform, stored position, and XWayland primary remain
independent for every output. The UI never infers a mirror group from overlapping
coordinates and never talks to Wayland directly. Accepting the dialog changes
only the local draft; the normal transaction flow below remains the sole route
to the compositor. Choosing Extend removes every mirror relationship and
restores each output's independent layout and settings. If COSMIC omits a
mirror target's mode or position, the service recovers its last confirmed
values; unavailable modes fall back to the output's advertised preferred mode,
and overlapping targets are placed beside the existing layout. The backend
first enables a former mirror target without physical properties, matching
COSMIC Settings, and then applies any remaining independent layout delta.

## Wayland backend

The real adapter wraps the official `cosmic-randr` library in a dedicated
worker. It binds wlroots output management at runtime and augments it with the
COSMIC extension only when advertised. Every candidate references a snapshot
generation. The backend's `test` method is a non-mutating preflight: it checks
that generation and captures the effective rollback snapshot without creating
or submitting a Wayland configuration. Apply and Restore operations are
serialized, and request submission is never treated as success: both resolve
only after the compositor reports success and publishes the matching manager
snapshot.

Mode IDs are assigned after sorting the compositor modes by resolution,
refresh rate, and preference. The same ordering is used to construct protocol
requests, keeping selections stable across manager snapshots.

The backend compares each candidate with the authoritative baseline snapshot.
Every mirror-membership edit is structural. Entering Mirror or changing its
source emits only `mirror_head(target, source, None)`; leaving Mirror emits only
`enable_head(target, None)`. These are the same operations used by COSMIC
Settings through the official `cosmic-randr` CLI. Enable and disable likewise
emit only their dedicated head action. `cosmic-randr` preserves unspecified
heads and properties. Real mode, scale, transform, and position edits emit only
their changed fields. Backend logs record the resulting delta without treating
request submission as confirmation.

COSMIC can mishandle test requests and full configurations, including powering
displays down or terminating applications. The backend therefore never issues
a compositor test for any display edit. It retains the pre-change snapshot as
rollback and submits only the minimal requested action. Structural mirror,
enable, disable, and unmirror actions omit physical properties. Ordinary mode,
position, scale, and transform edits include only changed fields, and unchanged
heads are omitted. If a structural snapshot activates a formerly disabled
independent output, its compositor-selected mode, position, scale, and
transform become the effective candidate; those properties are not immediately
resent. Pure enablement and pure Mirror-entry/source changes must finish in
this phase; an unexpected delta is rejected rather than followed by another
output configuration. Intentionally combined operations may use a second Apply
containing only their remaining property deltas. Mirror-to-Extend still
restores the former target's saved independent properties in this second
phase. Confirmation begins only after the final snapshot is observed.

Generated proxies and transient object IDs never leave the backend. Domain IDs
are regenerated for each coherent snapshot; persistence matches manufacturer,
model, serial, and connector evidence.

## Transaction and recovery

All changes follow:

1. Refresh and rebase onto the latest compositor generation.
2. Pure validation.
3. Non-mutating generation and capability preflight.
4. Atomic persistence of the rollback candidate.
5. Minimal-delta Apply and confirmed protocol response.
6. Resulting observed compositor snapshot.
7. Twenty-second confirmation.
8. Confirmed-state persistence or rollback.

Generation-only races before compositor submission are retried up to three
times without surfacing backend terminology. Once preflight succeeds, its
pre-apply rollback is persisted once and remains unchanged across every retry. Manual
revert, timeout, and interrupted retry recovery all use that same baseline. A
connected-output topology change is never retried automatically: surviving
edits are rebased for review.
On startup, a pending rollback that already matches the authoritative snapshot
is adopted and cleared without submitting a Wayland configuration. The backend
completes preflight locally and completes any semantically equivalent Apply or
Restore directly from its baseline snapshot, avoiding empty protocol
transactions that cannot produce a new manager snapshot. If only XWayland
primary differs, Apply or Restore sends the dedicated COSMIC primary request
directly. That operation completes only after a manager snapshot reports the
requested primary; no empty output configuration is used.
The Wayland worker retains the eight most recent coherent snapshots. An older
generation is normally accepted only when its complete output and capability
state is identical to the current snapshot, and the operation is then
associated with the current generation. Missing history or any topology,
identity, advertised mode, capability, or effective output-state difference
remains a stale-state error.

Rollback completion adopts the compositor's resulting snapshot before returning
to idle. The raw snapshot remains observed state, while the rollback candidate
remains the confirmed editable draft so physical properties hidden by a Mirror
target are available to the next Extend. Matching Mirror membership confirms
the target even when COSMIC omits or rewrites those hidden properties. A
disabled output is handled the same way for mode, position, scale, and
transform: its saved values remain editable state for the next activation and
are not required to match the compositor while the head is off. Enabled state
and mirror membership remain authoritative. A rollback failure remains
recoverable and preserves the persisted pending rollback.

Closing a transaction error resets the authoritative service failure and
refreshes backend state before returning to idle. Identify is enabled only
after both that state and the live `wl_output` group inventory are coherent.

Hotplug reconciles idle drafts and invalidates active confirmation. Recovery
retains newly connected outputs and restores matching prior outputs; if that
would leave no active output, the first available output is enabled in a
preferred mode.

The full application keeps transaction actions in a fixed footer outside the
scrollable settings content. Apply progress, the confirmation countdown,
Keep changes, Revert, and recoverable error banners therefore remain visible.

## Persistence

The RON envelope is versioned independently from UI preferences. Version 0
means no prior display state. Writes use a sibling temporary file followed by
an atomic rename. Parse failures quarantine the corrupt file rather than
preventing startup.
