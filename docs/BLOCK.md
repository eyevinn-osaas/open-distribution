# Open Distribution as a Liivo block

Image: the root `Dockerfile`. Proposed catalog metadata: `catalog/service.json`.

## Import

| Setting | Value |
|---|---|
| Repository | `https://github.com/Eyevinn/open-distribution` (the builder needs it to be public) |
| Kind / category / license | instance / media / Apache-2.0 |
| Port, health, readiness | 8080, `GET /health`, `GET /ready` |
| GPU | `gpu-limit` 1, toleration `eyevinn.se/reserved-for-service=media-gpu:NoSchedule` (as `eyevinn-strom`) |
| Memory | 4096 MiB (proposal, not measured) |

The image build compiles `gstcefsrc` and downloads CEF, so it is slow and large.

## SRT through srt-splice

A block cannot receive UDP, so input and outputs are SRT callers. Each stream has its own
streamid. State the direction; `#!::r=ID,m=request` receives and `m=publish` sends, URL encoded:

```
InputUrl    srt://RELAY:PORT?streamid=%23!%3A%3Ar%3Din%2Cm%3Drequest
Output1Url  srt://RELAY:PORT?streamid=%23!%3A%3Ar%3Dout1%2Cm%3Dpublish
```

Add `&passphrase=...&latency=...` as needed and store the whole URL as a secret.

## Verify on the GPU node

Tested on a GPU node: the NVIDIA backend, SRT in and out through srt-splice, the graphic burned
into three renditions with the same PTS and IDR positions, the graphics API, and HLS from Open
Origin. Not yet measured or tested: CPU, PCIe traffic and latency (step 5), 1080p50 with three
outputs, and stopping the renderer (step 6). The full procedure:

1. `docker run --rm --gpus all IMAGE gpu-check` prints `GPU pipeline works`, or the reason.
2. Start with `VIDEO_BACKEND=nvidia`, so it cannot silently fall back.
3. `GET /status`: `backend` is `nvidia`, `srtBytesSent` grows for every connected output.
4. Play an output and check the graphic: edges, transparency and colour.
5. Measure with one 1080p50 input, three outputs and an animated graphic: CPU
   (`kubectl top` or `pidstat`), PCIe traffic and NVENC/NVDEC use (`nvidia-smi dmon -s put`),
   latency. Compare with `GRAPHICS_SOURCE=off`.
6. Stop the input and then the renderer: the outputs must continue.

Open points: whether the Ubuntu build of the `nvcodec` plugin and NVRTC work with the node's
driver; whether decoder output crosses into the program pipeline without a copy; CEF sandboxing.

## Measurements in the log

Every `STATS_INTERVAL_SECONDS` (default 30, 0 is off) the service logs one `stats` line: CPU and
memory of the container, the busiest threads, frame rates, the longest time from a frame's timestamp
to it leaving the compositor, and with the GPU backend `nvidia-smi` utilization and PCIe traffic
(whole card). The decoder and its output caps are logged when the input connects, which shows
whether decoded video stays in GPU memory.

## Monitor page

`GET /monitor` asks for `CONTROL_API_TOKEN` and then shows, every two seconds: stills of the input
and of the program, CPU and memory of the container, GPU, NVENC and NVDEC use (from `nvidia-smi`,
for the whole card), active alerts, recent warnings and errors, and the SRT addresses. For a splice
stream the address shown is the other end: `m=request` for an output, `m=publish` for the input.

The stills are single H.264 pictures made by the video backend, so uncompressed video stays in GPU
memory, and they are only made while somebody is looking. The browser decodes them with WebCodecs,
which needs HTTPS or localhost.

On a platform that guards paths, leave `/monitor` behind the platform sign-in. The page sends the
control token in `X-Control-Token`, so `Authorization` stays free for the gate.

## Template isolation

Templates are code in a Chromium without a sandbox. In place: an origin allow list, a content
security policy on the renderer page, a renderer environment without the service's configuration,
and a non-dumpable service process. This is **not** a privilege boundary: the renderer has the same
user as the service, and `tini` still holds the full environment, secrets included, readable
in `/proc`. Until the renderer runs under its own user or in its own container,
load only templates you trust.
