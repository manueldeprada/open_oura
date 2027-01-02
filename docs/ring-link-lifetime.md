# Ring link lifetime and ring notifications

How long the ring keeps a BLE link open, what an open link costs the ring, and what the ring pushes
on an open link. Evidence: the ring's own `0x5b` and `0x14` records from one Ring 3 Horizon (firmware
3.4.3) over about three weeks.

## Idle links are closed by the ring after 60 s

The ring writes one `0x5b` record set per connection: when it opened, who closed it (HCI reason),
bytes each way, connection events and the parameter update state. Duration over connection events
gives the effective connection interval. Of 559 connections:

| Disconnect reason | Count | Duration | Interval | Bytes |
|---|---|---|---|---|
| 22, closed by the ring | 129 | 127 of them 59.8 to 61 s (2003 or 2004 events) | 30.1 ms | 0 in 128 of 129 |
| 19, closed by the phone | 369 | median 5.8 s, at most 664 s | median 32.6 ms | syncs, and 82 empty links |
| 8, supervision timeout | 59 | median 15.9 s | 30.3 ms | 0 in 49 |
| 34, link layer response timeout | 2 | 61 s | 30.1 ms | 0 |

A link on which the phone writes nothing is closed by the ring 60 s after it opens. The one longer
ring-closed link (255 s, 124 bytes received, 338 sent) has no matching client activity,
so what was written on it is unknown.

**What is not measured: whether the ring also closes an authenticated link that then stays
silent.** Every authenticated link in these records was closed by the phone at the end of a sync.

No idle link has a parameter update (state 0), so it runs at the phone's default 30 ms interval.
After `16 01 02` the ring asks for 15 ms ([sync-orchestration.md](sync-orchestration.md)): the 98
links of more than 200 events with parameter update state 4 average 15 to 22 ms over their whole
duration, against 30.1 ms for the 230 with state 0.

## An idle 30 ms link costs about 110 uA

Gauge records (`0x14`, every 10 minutes) grouped by the power state that held at least 80% of the
interval and by the share of the interval with a link open:

| Power state | Link open | Intervals | Median current |
|---|---|---|---|
| 3, on finger, no HR measurement | under 5% | 603 | 72 uA |
| 3, on finger, no HR measurement | 74% to 98%, at most 7 kB moved | 5 | 164 to 193 uA |
| 5, HR user active | under 5% | 86 | 132 uA |
| 6, HR user in rest | under 5% | 566 | 221 uA |

An idle link at 30 ms adds about 110 uA while it is up, more than the ring draws on the finger
without HR measurement. A client that keeps a link open must have the ring at a long interval; a
client that lets links open and time out every minute pays this cost for nearly the whole hour
(in one hour, 108,435 connection events at 30 ms, 54 minutes).

## What the official client does

- **On every connection:** authenticate, then `SetBleMode`, `SyncTime`, `SetNotification`
  (`1c 01 bf`), product info and battery level.
- **Idle with the link open.** Two idle states, foreground and background, both keep the link. The
  background state sends `SetBleMode` 0. A history sync switches to the foreground mode first and
  back to 0 afterwards.
- **BLE modes** (`16 01 <mode>`): 0 background, 1 foreground, 3 disconnect, 7 foreground low
  latency. The connect-time value (2 on this ring) comes from the client's remote configuration,
  capped by the ring's BLE mode capability.
- **No keepalive.** The only periodic traffic in the background state is a battery read every
  900 s (30 s in the foreground). Reconnection is a pending (auto) connection while the client is
  in the background.
- **When it syncs:** on a reconnect if the last sync is at least 30 minutes old, on the ring's
  background sync notification (10 s throttle), from an hourly job, on phone unlock, when the client
  comes to the foreground, and every 5 minutes while it is in the foreground. Each is the same
  incremental drain from the saved cursor.

**Inference:** this design needs the ring to keep an authenticated, notification-enabled link in
background mode open for at least 15 minutes, and background mode to be cheaper than the 30 ms
idle link above. Neither is measured on a ring.

## Ring notifications (`0x1f`)

`SetNotification` is `1c <length> <mask>` (one mask byte, or a little-endian u16 when longer); the
reply is `1d` and byte 2 equal to 0 means success. Each event id is also its bit in the mask. The
official client sends `bf` (every event below except `0x100` and `0x4a`).

The ring sends events unsolicited on the same notify characteristic as command replies:

- `1f 01 <id>`: an id with no arguments.
- `1f <len> <id_lo> <a> <b> [<id_hi> [payload]]` for 3 <= `len` < 19: two argument bytes, then the
  high id byte when `len` > 3 and a payload when `len` > 4.
- `2f 02 4a <reason>`: device alert complete (0 duration elapsed, 1 stopped by the user).

| Id | Event | Arguments and payload |
|---|---|---|
| `0x01` | low battery | payload: u8 level, u8 state (0 legacy, 1 low, 2 critical, 4 hibernate), u8 time to empty, divided by 2 (unit not stated); no payload is the legacy form |
| `0x02` | charging completed | u8 source, 0 when absent (the official client ignores source 1) |
| `0x04` | user active | none |
| `0x08` | background sync request | none |
| `0x10` | sitting alert | none |
| `0x20` | power state changed | `a` current, `b` previous (1 and 2 not on finger, 3 to 6 on finger, 8 in charger, 9 hibernate) |
| `0x80` | gesture | 4 bytes: u16 LE gesture, u8 notification state, u8 feedback |
| `0x100` | special notification | u8 0, u16 BE status word, u8 id |
| `0x4a` | device alert complete | reason byte |

The ring sends the long form with a zero high id byte even for ids that fit the short form:
`1f 04 20 01 02 00` (power state 1 after 2) and `1f 04 04 01 02 00` (user active) arrived 2 s after
`1c 01 bf`, and `1f 04 20 1e 01 00` (power state 30 after 1) at 74 s. State 30 is not
in the official client's list. `oura_protocol::ring_notification` parses all of these. What makes the ring send
`0x08`, and how often, is not yet seen.

## Probe: an authenticated link in background mode

`oura link-probe` connects, authenticates, sends `16 01 <mode>`, `12 09`, `1c 01 bf` and a battery
read, then sends nothing while logging every inbound frame. `--readback-from <clock>` reconnects
and prints the ring's `0x5b`, `0x45` and `0x14` records from that ring clock. It sends only what the
official client sends on every connection; do not send mode 3 (disconnect) or the deep sleep mode.
The phone must not hold the ring while it runs: the ring serves one central at a time.

**Run 1, mode 0, ring off the finger on a desk.** Statuses 0 for `SetBleMode` and `SetNotification`.
The ring's record of the link: 76.9 s, closed by the ring (reason 22), parameter update state 4, 210
connection events (366 ms on average over the link, against 30.1 ms for every silent link). The ring
reported power state 30 at 73.2 s and closed the link 1 s later; afterwards it alternated between
states 1 and 30 about every 30 s until a phone connected. The silent links before and after closed
at exactly 60 s. So background mode lengthens the interval about twelvefold, and the close at 77 s
followed the move to state 30, an off-finger state, not the 60 s limit. The Mac's `is_connected`
hung after the close, which the probe now bounds with a timeout.

**Worn ring, phone client, about 30 minutes.** Same setup. Three links lasted 14.3, 5.6 and 3.6
minutes at 234, 411 and 317 ms on average, parameter update state 4. Two ended by supervision
timeout (reason 8) and one by the phone. The ring closed none. In the two gauge intervals with the
link open 95% and 100% of the time the ring drew 81 and 83 uA, against 96 and 78 uA expected without
a link from the medians of power states 3 and 5 (-15 and +5 uA). While worn the ring sent a power
state change (3 to 5 and back) every 1 to 2 minutes.

## Open questions

1. Whether a worn ring ever closes an authenticated background-mode link (none in the first
   hour), and whether state 30 always ends one.
2. The interval after the update: the averages include the first seconds at 30 ms.
3. When the ring sends `0x08`, and whether power state changes continue during sleep.
