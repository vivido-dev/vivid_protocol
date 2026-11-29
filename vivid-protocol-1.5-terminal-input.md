# Vivid 1.5 terminal input

## 1. Profile and authority

The optional terminal-input-v1 profile requires terminal-surface-v1 and
vivid-core-control-v1. The selected target MUST be a terminal. A producer can
request input before creating a content surface, track, or scene node.

A presenter MUST offer this profile only for a terminal route with a live,
qualified PTY owner. Plain OpenSSH session PTYs and Windows ConPTY use legacy
PTY input. An SSH route can grant input if a remote helper or mux owns the
application's separate PTY master and enforces the complete local cutover.
A browser or another unqualified path uses its ordinary compatibility input.

All records in this profile use the authenticated interactive connection of
[core §7](vivid-protocol-1.5-core.md#7-authenticated-lanes). The profile MUST
have been accepted in WELCOME. A receiver MUST reject these assigned types on
any other connection, without the profile, with an incorrect direction, or
with nonzero flags. The record body is at most 1,152 bytes and subject to any
lower negotiated lane limit. Check these limits before allocating the body
or parsing CBOR. Terminal records use the common envelope with exactly keys
0 (zero request ID) and 3 (payload). No transaction, idempotency, or other
envelope metadata applies. Payloads contain exactly the fields specified
below. Unknown or mistyped fields are invalid.

The local owner of live state is the authenticated session instance,
interactive transport generation, and the particular live transport. A
local transport identity distinguishes a replacement even when core permits
an exact generation retry before accepting any input. Every payload
begins with this scope:

| Key | Type | Meaning |
| ---: | --- | --- |
| 0 | uint | Nonzero WELCOME root context ID, equal to the header object ID |
| 1 | uint | Nonzero current terminal target generation |
| 2 | uint | Nonzero producer input epoch, strictly increasing per lane |
| 3 | uint | Presenter grant generation, strictly increasing per lane. Zero means pending |

The authenticated session and lane are implicit in the record and MUST be
supplied by the live connection. Compare the entire identity before state
changes. Identical numeric values on separate lanes or sessions convey no
authority. A terminating gateway, when it supports these records, MUST
establish unrelated authenticated lanes, bindings, counters, and focus
authority at each hop. A resume or lane replacement MUST retire all original
grant state and requires a new binding on the new lane. A dormant old
generation MUST NOT become active again.

## 2. Host-observed cutover

A producer requests a binding with TERMINAL_INPUT_BIND on its current target.
A presenter MUST authenticate the actual claimant using the local platform's
peer identity and bind it to that target's controlling terminal and current
foreground job. Inherited credentials, foreground membership alone, and
client-reported focus are insufficient. A host MUST verify current focus,
claimant eligibility, input policy, target generation, and the one authorized
keyboard attachment. There may be only one pending or active grant for a PTY
target, including across Vivid sessions. A job may have multiple legacy
readers. Only the claimed endpoint receives typed input.

The arbiter MUST own the master and retain a matching slave descriptor that it
does not read. It MUST serialize keyboard admission with the drain check and
activation. It stops all legacy keyboard writes to this PTY, including queued
writes in forwarding paths, and admits up to 16 queued gestures and 4,096
UTF-8 bytes for this original target. Other keyboard writers are refused
during the grant transition and grant. Terminal replies may continue on the
PTY. Overlay and system shortcuts are handled locally before terminal input
admission.

On the qualified Linux and macOS raw PTY paths, the arbiter MUST confirm
non-canonical mode with raw read semantics (VMIN 1, VTIME 0), no input
transformation or discard that would invalidate the boundary, and no
in-flight legacy keyboard writes. It MUST observe an empty, live retained
slave with zero-timeout poll(POLLIN) followed by a zero unread-byte count.
A reported error, hangup, mode change, unqualified line discipline, or
inability to exclude competing keyboard injection aborts the attempt. Canonical
partial lines can disappear from both observations. A zero FIONREAD result
alone is insufficient on Linux because line-discipline work can still be
pending before poll. The observation establishes that the old keyboard
bytes left the PTY input queue. Identifying which eligible legacy reader read
them requires separate evidence.

The arbiter revalidates the same claim, focus, and target before sending
TERMINAL_INPUT_ACTIVE. It queues ACTIVE before any typed event and releases
eligible queued gestures in order. The typed lane is now the only path for
keyboard input to this consumer. The protocol sends no cutover marker in the
PTY. A timer only aborts a transition. The host MUST abort if the queue
overflows or the drain takes two seconds. In either case only definitely
unsent input for the still-eligible original target can fall back, once and in
order. A gesture that cannot fit as a whole during a transition is refused as
a whole. Input pending for a superseded focus is discarded, not retargeted.

## 3. Records

P means producer, H means host presenter. Lifecycle and acknowledgment
records carry no data beyond the scope and fields shown.

| Type | Name | Direction | Additional payload |
| ---: | --- | :---: | --- |
| 0x703a | TERMINAL_INPUT_BIND | P → H | None. Grant generation is zero |
| 0x703b | TERMINAL_INPUT_ACTIVE | H → P | None. Grant generation is nonzero |
| 0x703c | TERMINAL_INPUT_RENEW | H → P | None |
| 0x703d | TERMINAL_INPUT_END | Both | 4 reason (uint) |
| 0x703e | TERMINAL_INPUT_KEY | H → P | 4 sequence, 5 use (uint), 6 logical key (text), 7 location, 8 modifiers, 9 phase (uints) |
| 0x703f | TERMINAL_INPUT_TEXT | H → P | 4 sequence, 5 source (uint), 6 text (text) |
| 0x7040 | TERMINAL_INPUT_PASTE_BEGIN | H → P | 4 sequence, 5 declared raw UTF-8 byte length (uint) |
| 0x7041 | TERMINAL_INPUT_PASTE_CHUNK | H → P | 4 sequence, 5 text (text) |
| 0x7042 | TERMINAL_INPUT_PASTE_END | H → P | 4 sequence |
| 0x7043 | TERMINAL_INPUT_ACK | P → H | 4 highest consecutively accepted sequence (uint) |

All non-pending records require a nonzero grant generation. END can name
generation zero to cancel or decline a pending attempt. A producer's
generation-zero cancellation applies to its matching binding epoch if ACTIVE
crossed the cancellation in flight. The producer discards late input for an
ended binding. END reasons are 0 disabled, 1 focus or ownership changed,
2 failed cutover, 3 lane or watchdog lost, and 4 invalid input or limit.
Unknown reasons are invalid.

Each input record, including every paste record, has a separate nonzero
event sequence contiguous from one on each grant. Counter exhaustion ends
the grant. Reject a different scope before mutating state. For the current
grant, a sequence gap, duplicate input, malformed value, or exhausted grant
limit ends admission and discards staged paste. The presenter enforces at
most 240 offered event records per second with a burst of at most 32,
further constrained by its current input resource contract. At most 32
attempted event records may await acknowledgment. At full capacity the
presenter cannot start an additional gesture without capacity for the whole
gesture. Avoid unbounded queues and preserve capacity for renew and revoke.

### 3.1 Keys and text

The physical use is a USB HID keyboard-page usage in 0x04–0xe7, or zero
when unidentified. A logical key is empty when unidentified, one Unicode
scalar, or one of Escape, Enter, Tab, Backspace, Delete, Insert, Home, End,
PageUp, PageDown, ArrowLeft, ArrowRight, ArrowUp, ArrowDown, Shift, Control,
Alt, Meta, AltGraph, CapsLock, NumLock, ScrollLock, PrintScreen, Pause,
ContextMenu, Dead, or F1 through F35 with no leading zero. Location is 0
standard or unknown, 1 left, 2 right, or 3 numeric keypad. Modifier bits
0 through 6 are Shift, Control, Alt, Meta, CapsLock, NumLock, and AltGraph
in that order. The full snapshot is independent of the key transition.
Phase is 0 press, 1 native repeat, or 2 release.

Keep a set of at most 16 held known physical usages. A second press of a
held usage or a repeat or release of an unheld known usage is invalid.
An unidentified physical key can be carried but cannot enter the held set.
An eligible queued or newly typed press may establish held state. Later
repeat and release events must refer to that press. Transitions of keys held
before cutover may affect the modifier snapshot. They must never be
synthesized as new presses.

Text source is 0 keyboard layout or 1 input method. A commit is separately
sequenced and carries 1–1,024 UTF-8 bytes. Compose and preedit stay at the
host. Commit text is delivered once through the text record and is not
regenerated from the logical key.

### 3.2 Paste

One gesture contains one BEGIN, 1–16 nonempty CHUNK records of at most
1,024 UTF-8 bytes each, then one END. Each chunk must be valid UTF-8 by
itself. The declared size is 1–4,096 raw UTF-8 bytes and MUST match the
assembled size before normalization. No other sequenced input may be
interleaved. The receiver validates the bound before reserving the paste
and verifies sizes and ordering before appending each chunk. It stages
the body without delivering partial data. At END, normalize CRLF and
standalone CR to LF across the complete gesture and deliver it as one
application item. Reset, cancellation, target loss and lane loss discard
an incomplete paste. A terminating compatibility encoder emits a single
bracket delimiter pair if requested by the original target.

### 3.3 Receipts, watchdog and revocation

An acknowledgment is cumulative through the last delivered item admitted
by the original consumer. Receipts cannot acknowledge a future sequence,
skip a failed application admission, or end at an incomplete paste.
An application refusal ends the grant. The presenter marks an attempted
delivery before any of its bytes can enter the transport. A lost or
partial write is uncertain; no attempted event lacking a receipt may
be replayed on either the typed or PTY path. A receipt establishes
application admission, not effects after admission or durable execution.

The consumer begins a one-second monotonic watchdog on ACTIVE and restarts
it only on a current RENEW before expiry. The presenter sends renewal no
later than every 500 ms while the same claim remains valid. It MUST recheck
eligibility and ownership before admitting or dispatching each event or
renewal, and stop typed dispatch on focus, target, policy, owner, control,
lease or lane change. On END, watchdog expiry, or loss of scope, discard
staged input and release all held state once, including modifier state.
The arbiter stops typed dispatch and retires the generation before resuming
ordinary keyboard writes. For orderly host-initiated revocation it orders
END after any outstanding typed sends. The consumer confirms by sending END
on the same grant after clearing its input state. The host waits for that
confirmation before resuming legacy input for the same target. An END sent
by the producer after clearing its state also counts as confirmation.
Pending declines with generation zero require no confirmation. If the lane
is lost or the watchdog expires while ending, use failure recovery. The
host retires the old lane and may accept future legacy input. Delivery and
cross-path ordering of uncertain typed sends cannot be inferred in this
case. A later grant requires a fresh epoch and generation. Pending or held
state never transfers to another target.

Diagnostics and tracing MUST omit input content, values, clipboard text,
and capability material.
