# Monitor API

`vardefm modem --api 127.0.0.1:8770` serves a read-only view of the modem: its counters, what it
sends and hears, and a waterfall of the received audio. It listens on 127.0.0.1 or [::1] only,
and answers only requests whose `Host` (and `Origin`, if any) is a loopback name, so a web page
cannot reach it through the browser.

- `GET /v1/status`: the latest `Status`, the last 64 gaps and warnings (`recent`) and the last
  64 burst and busy events (`vfm_recent`), as JSON ([status.schema.json](status.schema.json)).
- `/v1/stream` (WebSocket): `Hello`, then the latest `Status`, then events and a `Status` every
  second as JSON text, and waterfall rows and constellations as binary frames. Each text message
  is one envelope ([envelope.schema.json](envelope.schema.json)). The stream is read-only: a
  message from the client closes it with code 1008. At most 8 clients.

Both paths ignore a query string: `/v1/stream?anything` is `/v1/stream`. Options a later version
adds will come that way, so a client may send them to a server that does not know them.

## Messages

The core messages ([envelope.schema.json](envelope.schema.json)):

- `Hello`: server, mode (`vardefm-narrow` or `vardefm-wide`), the clock rate `rate_hz` and the
  formats of the binary frames.
- `Status`: counters, once a second. See below for those vardeFM does not measure.
- `Gap`: received audio was lost (the computer fell behind) just before sample `t`.
- `Warning`: something to fix. vardeFM sends `rx_level` (receive level too high or too low,
  at most every 30 s), `tx_watchdog` (a transmission ran far too long and was cut off) and `ptt`
  (keying or unkeying failed).

The burst and busy messages, named `Vfm...` ([vardefm-events.schema.json](vardefm-events.schema.json)):

- `VfmBurstRx`: a burst decoded. `t` is the first sample after the sender's leader (the start of
  the sync symbols), `t_end` just past its last symbol. A burst that spans a `Gap` rarely decodes;
  if one does, it is timed from after the gap, and its `t` falls in the lost audio.
- `VfmBurstTx`: a burst keyed up, at `t`.
- `VfmBusy`: the channel turned busy or free, as the host's `BUSY ON` / `BUSY OFF`.

A client skips a message or a binary frame it does not know, so a later version can add them.

Every time is a sample count on the receive clock, which starts at 0 with the modem and runs at
`Hello.rate_hz` samples a second (48000 today; read it, do not assume it). It also counts the
audio heard while transmitting, which the receiver ignores, and the audio lost before a `Gap`,
so times of bursts on either side of a transmission or a gap compare directly.

### A new Hello

A `Hello` may come at any time on a stream, not only first: for example when the modem changes
mode. It replaces everything the previous one said. Times after it may start again from 0, and
the binary frames follow its formats. A client should clear what it drew from the previous
`Hello`'s times and formats. Event numbers go on across it.

### Event numbers

Every event (`Gap`, `Warning` and the `Vfm...` messages) carries `seq`, its number among the
events the server has published since it started, from 1. `Hello` and `Status` are not numbered.
A client that falls behind loses events rather than holding up the modem. It sees a loss as a
gap in the numbers. Each `Status` carries `last_seq`, the number of the last event published
before it. A client has received every event up to `last_seq` that it ever will, so it also sees
events lost at the end of a burst. The first `Status` on a stream counts from the events
published before the client joined, which are not lost to it.

The two lists of `GET /v1/status` carry the same numbers. A client can fill a gap from them if
the events are still among the last 64 of their kind, and merge the lists by `seq` to get the
order the events were published in.

## Waterfall

Ten rows a second. Each row is the spectrum of 4096 samples (Hann window), one byte per bin of
11.72 Hz from 0 Hz: 257 bins (up to 3 kHz) in narrow mode, 641 (up to 7.5 kHz) in wide. A byte
`b` is `-127.5 + 0.5 * b` dBFS. A binary frame is an 8-byte header (stream 1, format 1, the
row's sequence number mod 65536, the low 32 bits of its first sample, little-endian) followed by
the bins. After a `Gap` the next row starts at the first sample after it.

## Constellations

Each received burst with a payload is followed by a binary frame on stream 2 holding its
equalized payload symbols, so a client can draw the burst's constellation. `Hello` describes
the frames in `vfm_constellation` (stream, format, scale, most points per frame).

The frame starts with the same 8-byte header as a waterfall row; its `t_low` is the burst's `t`,
as in its `VfmBurstRx`. Then come 16 bytes: speed level, codewords, scale (the value of 1.0,
48), bits per symbol (1 BPSK, 2 QPSK, 4 16QAM, 6 64QAM), point count (`u16` little-endian),
data carriers per OFDM symbol, 0, and the `seq` of the burst's `VfmBurstRx` (`u64`
little-endian). Match a frame to its burst by that `seq`: two bursts can share a `t_low`. The
frame follows its burst's event, but on a separate queue, so it may arrive before the event or
after events that came later. This layout is format 2. Then 3 bytes per point: in-phase and quadrature as `i8`
(divide by the scale; a constellation has unit mean energy, so 64QAM's outer points sit at
1.08) and the carrier, counted from the lowest of the mode's carriers, pilots included.

The points are whole OFDM symbols in order. A burst with more than 2048 points keeps every
k-th symbol, so every carrier stays in view. The symbols are copied out of the receiver only
while `--api` is on.

## Status fields vardeFM does not fill

vardeFM always sends these `Status` fields as 0 (or `unknown`):

| Field | Why |
|---|---|
| `resample_cpu` | the resampler runs in the sound card's callback, which is not timed |
| `device_xruns`, `xrun_frames`, `device_errors` | the sound card's own overruns and other errors are printed (`audio input error: ...`), not counted |
| `events_dropped`, `rows_dropped` | events and rows go to the server on the radio's own thread, with no queue in between to drop from |
| `capture_priority` | the capture thread's scheduling is not measured (`unknown`) |
| `link.rx_queued` | received data goes to the host as it arrives |

`cpu` is the time spent stepping the modem, and `tap_cpu` the time spent making waterfall rows and
queueing them for the clients, each as a percentage of the audio received in the same second.
`longest_push_ms` is the longest single modem step in that second. A step takes in the host's
commands and data, runs the receiver and the link, and, when a burst starts, scales its audio and
with `--record` writes it to disk, so with `--record` a long step can be disk time. `overruns` and
`dropped_frames` count the audio chunks, and their samples, dropped because the modem fell
behind; `gaps` counts the `Gap`s sent. `client_rows_dropped` counts every binary frame a slow
client missed, constellations included: they share the waterfall's queue of 32 frames.
