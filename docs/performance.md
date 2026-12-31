# Performance on a GPU node

Measured 2026-12-31 on one NVIDIA L4 (container limit 6 CPU cores, 2.5 GiB), image built from
`b91dcbf`. Input: 1080p50 H.264 about 8 Mbit/s with AAC over SRT through an SRT Splice relay.
Outputs: 1080p50 6 Mbit/s, 720p50 3 Mbit/s and 360p50 1 Mbit/s. Numbers are from the service's
`stats` log line, one sample every 30 s; `nvidia-smi` covers the whole card.

| | No graphics | Static lower third (CEF) |
|---|---|---|
| CPU, all outputs received | 0.32 cores | 0.31 to 0.37 cores |
| Memory | 108 MB | 448 MB |
| GPU memory | 373 to 377 MiB | 443 MiB |
| GPU / encoder / decoder utilization | 9 to 12 / 7 to 10 / 1 to 2 % | 10 to 12 / 8 to 10 / 0 to 2 % |
| PCIe receive / transmit | 4 to 8 / 1 to 9 MB/s | 3 to 4 / 3 MB/s |
| Frame timestamp to composed, maximum | 243 to 250 ms | 243 to 246 ms |

- `nvh264dec` decodes into CUDA memory, so decoded video does not cross PCIe.
- With nobody receiving, the same setup used **2.5 cores**, 2.2 of them in the three output threads.

## Outputs without a receiver

With `wait-for-connection=false`, `srtsink` polls a socket that is still connecting with a timeout
of zero, in a loop. Behind an SRT Splice relay a publisher stays in that state until a subscriber
arrives. Reproduced on a development machine with one 320x180 output: 80 % of a core against the
relay, about 7 % once a receiver connected, 8 % without one with `wait-for-connection=true`.

Verified on the L4 with the fix (image built from `c626a27`, no graphics): 0.25 to 0.26 cores with
nobody receiving and 0.28 to 0.30 with all three outputs received. 148 s of each received output had
no timestamp jumps.

## Not measured

Animated graphics, end to end latency, and how many renditions or channels fit on one card.
