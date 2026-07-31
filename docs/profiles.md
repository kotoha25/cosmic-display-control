# Display profiles

A profile separates three concepts:

- physical identity: EDID hash, manufacturer/model/serial and physical size;
- connection instance: connector, DRM path and dock identity;
- logical role: saved position, mode, scale, transform, enablement, primary
  role and mirror source.

Matching rejects conflicting EDIDs, conflicting serials for the same model and
internal/external kind conflicts. It then scores the remaining evidence:

| Evidence | Score |
|---|---:|
| EDID hash | 100 |
| manufacturer, model and serial | 80 |
| manufacturer and model | 40 |
| connector | 25 |
| DRM path | 20 |
| dock | 15 |
| physical size | 10 |
| internal/external kind | 5 |

Every role needs at least 60 points and the best complete assignment must lead
the next assignment by 20 points. This makes identical monitors without serial
numbers deterministic when connector/DRM/dock evidence distinguishes them,
and explicitly ambiguous otherwise.

Exact matches may be automated. Missing modes, missing outputs, extra outputs,
incomplete mirror groups and primary-output changes are presented as safe
adaptations and always require review. Invalid layouts and configurations with
no usable output are rejected.

Topology events are debounced for 1500 ms by default. A changing monitor or
dock restarts the window. Rules can react to stable startup, connection,
disconnection, dock connection/disconnection or any stable topology change.

The state file uses schema version 2 and atomically replaces its previous
contents. Versions 0 and 1 migrate on load. The ten newest distinct confirmed
configurations form the recovery history.

## Import and export privacy

Exports use JSON format version 1. Imports validate both the format and
version, allocate a new local ID, avoid name collisions, and reset automation
to “Ask first”.

Exports contain the complete matching identity. Serial numbers, EDID hashes,
connector names, DRM paths and dock identifiers can reveal hardware or machine
details. Treat exports as private unless those fields have been anonymized.
