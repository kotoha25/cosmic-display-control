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
generation. Protocol operations are serialized, and request submission is
never treated as success: `test`, `apply`, and `restore` resolve only after the
compositor reports success. An applied transaction additionally waits for the
resulting manager snapshot before the confirmation period begins. A successful
test returns the effective snapshot captured immediately before submission;
that snapshot is the rollback baseline even if the test emits transient manager
state.

Mode IDs are assigned after sorting the compositor modes by resolution,
refresh rate, and preference. The same ordering is used to construct protocol
requests, keeping selections stable across manager snapshots.

The backend compares each candidate with the authoritative baseline snapshot.
An isolated mirror edit emits only `mirror_head(target, source, None)`;
`cosmic-randr` preserves unspecified heads and properties. Real mode, scale,
transform, position, and enablement edits emit only their changed fields;
unmirror uses the dedicated two-phase transition below. Backend logs record
the resulting delta without treating request submission as confirmation.

COSMIC can publish a tested Mirror-to-Extend candidate as provisional manager
state without materializing an independent physical output, after which the
corresponding complete apply may remain unanswered. The backend therefore
does not issue a compositor test for this one transition. It retains the
pre-change snapshot as rollback, directly enables former targets with no
physical properties, and waits until the manager reports them independent.
If that snapshot does not yet match the requested layout, a second apply sends
the remaining ordinary property deltas. Confirmation begins only after the
final snapshot is observed.

Generated proxies and transient object IDs never leave the backend. Domain IDs
are regenerated for each coherent snapshot; persistence matches manufacturer,
model, serial, and connector evidence.

## Transaction and recovery

All changes follow:

1. Refresh and rebase onto the latest compositor generation.
2. Pure validation.
3. Compositor test and confirmed protocol response.
4. Atomic persistence of the rollback candidate.
5. Complete configuration apply and confirmed protocol response.
6. Resulting observed compositor snapshot.
7. Twenty-second confirmation.
8. Confirmed-state persistence or rollback.

Generation-only races before compositor submission are retried up to three
times without surfacing backend terminology. Once a test succeeds, its pre-test
rollback is persisted once and remains unchanged across every retry. Manual
revert, timeout, and interrupted retry recovery all use that same baseline. A
connected-output topology change is never retried automatically: surviving
edits are rebased for review.
The Wayland worker retains the eight most recent coherent snapshots. An older
generation is normally accepted only when its complete output and capability
state is identical to the current snapshot, and the operation is then
associated with the current generation. The sole exception is an `apply`
whose current state exactly matches a tested non-unmirror candidate: unchanged
protocol inventory allows it to use the original pre-test baseline.
Missing history, a different candidate, or any topology, identity, advertised
mode, or capability difference remains a stale-state error.

Rollback completion adopts the compositor's resulting snapshot before returning
to idle. The raw snapshot remains observed state, while the rollback candidate
remains the confirmed editable draft so physical properties hidden by a Mirror
target are available to the next Extend. Matching Mirror membership confirms
the target even when COSMIC omits or rewrites those hidden properties. A
rollback failure remains recoverable and preserves the persisted pending
rollback.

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
