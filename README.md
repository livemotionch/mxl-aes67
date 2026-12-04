# lm-mxl-aes67

A gateway between **AES67** and **MXL** (the EBU Dynamic Media Facility's
shared-memory media exchange), with an NMOS IS-04/IS-05 node. It is part of
Livemotion's MXL stack (livemixer), and also runs on its own.

AES67 is what Dante devices send in AES67 mode (for example an Allen & Heath
dLive with a Dante card), and also RAVENNA, Livewire+, Sonifex and Lawo gear:
multicast RTP, announced with SAP and clocked by PTPv2.

- **Inputs (AES67 → MXL).** Each input receives one stream and writes it to
  an MXL audio flow (float32, 48 kHz). The flow is an NMOS Sender, so the
  stack lists it as a Source. You pick the stream from what SAP announces,
  give its address, or paste its SDP.
- **Outputs (MXL → AES67).** Each output is an NMOS Receiver. The MXL flow
  routed to it goes out as an L24/48 kHz multicast flow with 1 ms packets
  and 1–8 channels. The flow is announced with SAP, so Dante Controller lists
  it and you subscribe to it there.

## Clocking

The gateway follows the network's PTP grandmaster (usually the Dante
device). It never sets a system clock, and the grandmaster does not have to
be on the TAI timescale: a dLive counts PTP time from its own boot.

- Outputs send one packet per millisecond of PTP time. Each packet's
  timestamp counts samples since the PTP epoch (`mediaclk:direct=0`).
  Without PTP an output sends nothing and is not announced.
- MXL runs on the host's TAI clock, which differs from PTP by a few ppm.
  Between the two, a resampling ring reads at the rate difference that PTP
  measures, corrected by how full the ring is. This keeps the delay steady
  without clicks.
- Inputs need no PTP: the ring's fill keeps them in step. When PTP is
  followed, they start from its rate.

The added delay is a few milliseconds in each direction: `AES67_IN_LATENCY_MS`
and `AES67_OUT_LATENCY_MS`, plus the size of the chunks the MXL writer
delivers.

## Channels

Inputs and outputs are *channels*. `AES67_CHANNELS_JSON` seeds them at
start, and `POST/PUT/DELETE /api/v1/channels[/{id}]` changes them at run time
without touching the others:

```json
[
  {"id": "desk", "label": "Desk", "direction": "input", "aes67": {"source": "239.69.146.70:5004"}},
  {"id": "desk2", "direction": "input", "aes67": {"source": "DLIVE : 128", "channels": 2}},
  {"id": "pgm", "label": "PGM", "direction": "output", "aes67": {"name": "LIVEMIXER PGM", "channels": 2}}
]
```

| Field | Direction | Meaning |
| --- | --- | --- |
| `aes67.source` | input | The stream's address `group[:port]` (port 5004 when left out), or its name as SAP announces it. Give the address when you can: it is stable. |
| `aes67.sdp` | input | An SDP pasted by hand, for networks where SAP does not reach the gateway. It wins over `source`. |
| `aes67.channels` | both | Input: the MXL flow's channel count (default: the stream's). Output: 1–8 (default 2), taken from the first channels of the routed flow. |
| `aes67.name` | output | The name SAP announces (default: the label). |
| `aes67.address` | output | The multicast group (default: a stable address in 239.69.0.0/16 that no announced stream uses). |

An address that SAP does not announce works too, if the input is given its
`channels`; the gateway then assumes L24 at 48 kHz.

## Configuration

| Variable | Default | Meaning |
| --- | --- | --- |
| `AES67_INTERFACE` | the default route's | Interface (name or address) the audio network is on |
| `AES67_PTP_DOMAIN` | `0` | PTP domain (Dante's AES67 mode: 0) |
| `AES67_IN_LATENCY_MS` | `3` | Least delay an input buffers |
| `AES67_OUT_LATENCY_MS` | `3` | Least delay an output buffers |
| `AES67_OUT_IDLE_SILENCE` | `true` | An output without a route sends silence, so receivers stay subscribed |
| `AES67_CHANNELS_JSON` | `[]` | The channels at start |
| `AES67_STATE_DIR` | `/config` | Saved channels and IS-05 connections |
| `WEB_PORT`, `NMOS_PORT` | `8230`, `3337` | Web/API/metrics, NMOS node |
| `NMOS_*`, `MXL_DOMAIN_SCAN_PATH`, `MXL_OUTPUT_DOMAIN_DIR`, `MXL_CLEANUP_ON_EXIT`, `MXL_HISTORY_MS`, `SHUTDOWN_TIMEOUT_S`, `LOG_LEVEL` | | As in the other mxl-stack functions |

## Network and privileges

- Use host networking. The gateway needs UDP 319–320 (PTP), 9875 (SAP) and
  the streams' ports (5004) in, and multicast out.
- PTP's ports are privileged. The image sets `cap_net_bind_service` on the
  executable, so it runs as an ordinary user (1000). Without that
  capability, inputs still work, but nothing is sent.
- For steadier packet timing, run with `--ulimit rtprio=60`: the packet
  threads then use `SCHED_FIFO`.

```sh
docker run --network host --ulimit rtprio=60 -v /dev/shm/mxl:/dev/shm/mxl \
  -e MXL_DOMAIN_SCAN_PATH=/dev/shm/mxl -e AES67_INTERFACE=eno2 \
  registry.apps2.livemotion.ch/livemotion/lm-mxl-aes67:<version>
```

## API

- `GET /`: the status page.
- `GET /api/status`: PTP, inputs, outputs, and the streams on the network.
- `GET /api/sources`: the streams SAP announces, as `[{name, url, channels, format, info, problem}]`. `url` is the address an input takes.
- `/api/v1/channels`: the channel API described above.
- `GET /livez`, `/readyz`, `/metrics`: liveness, readiness, and Prometheus metrics with the prefix `lm_mxl_aes67_`.

## Building

```sh
cargo test
docker build -f docker/Dockerfile -t lm-mxl-aes67:dev .
```

## Origin

The PTP follower, SAP, SDP and the resampling ring began as copies of the
AES67 code in Livemotion's livematrix bridge. They are maintained here on
their own and published under the MIT licence. `src/mxlio/domain.rs` comes
from LeeO86/mxl-audio-mixer (MIT).

## Licence

MIT, see [LICENSE](LICENSE).
