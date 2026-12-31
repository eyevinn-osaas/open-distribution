# Open Distribution

GPU transcoder and [OGraf](https://ograf.ebu.io/) graphics burner. SRT or RTMP in, up to four
synchronized SRT outputs with the graphics burned in. Runs as a Liivo block.

**Status: first version.** Both the CPU and the NVIDIA path are tested, the latter on a GPU node,
and so is the integration with [Open Origin](https://github.com/Eyevinn/open-origin). Performance
has not been measured. See [docs/BLOCK.md](docs/BLOCK.md).

```
SRT/RTMP ─► decode ─► compositor ─► per output: scale ─► H.264 ─► MPEG-TS ─► SRT
                        ▲    ▲
            black slate ┘    └ OGraf in CEF (child process)        audio ─► AAC ─► every output
```

With `VIDEO_BACKEND=nvidia` video stays in CUDA memory from NVDEC to NVENC. Only the graphics
layer is uploaded, and only when it changes.

- The outputs never stop: without input they carry black and silence.
- A failing graphics renderer leaves clean video.
- Each output has its own SRT connection, so a dead destination affects only itself.
- All renditions are encoded from the same frames with the same PTS and IDR positions.

## Run locally (no GPU)

Needs Rust and GStreamer 1.24 or later.

```sh
INPUT_URL=test:// OUTPUT1_URL=srt://127.0.0.1:9001 VIDEO_BACKEND=cpu GRAPHICS_SOURCE=test \
  CONTROL_API_TOKEN=dev cargo run
```

`GRAPHICS_SOURCE=cef` needs `gstcefsrc`, which the Docker image provides.
`scripts/smoke.sh` and `scripts/resilience.sh` run the end to end and failure tests.

## Graphics API

```sh
curl -H "Authorization: Bearer $TOKEN" -H 'Content-Type: application/json' \
  -d '{"template":"lower-third","data":{"title":"Name","subtitle":"Role"}}' \
  http://localhost:8080/graphics/load
```

Also `/graphics/update`, `/graphics/stop`, `/graphics/play`, `/graphics/clear` and `/status`.

A monitor page with stills, resource use, warnings and the SRT addresses is at `/monitor`
([details](docs/BLOCK.md#monitor-page)).

## Feeding Open Origin

Give each rendition its own output and let [Open Origin](https://github.com/Eyevinn/open-origin)
pull them as SRT caller, with [srt-splice](docs/BLOCK.md#srt-through-srt-splice) in between.
Tested with a 720p25 input and three renditions, packaged to HLS. Leave this leg without
`passphrase`: Open Origin cannot receive encrypted SRT through srt-splice.

## Limits of this version

- Audio is re-encoded to AAC (no passthrough yet).
- RTMP is pull only; there is no RTMP server.
- Templates are code running in an unsandboxed Chromium. Load only templates you trust.
- No SCTE-35 passthrough, no interlace.
- Input and program clocks are not locked: expect an occasional repeated or dropped frame.

## More

- [docs/BLOCK.md](docs/BLOCK.md): running as a block, srt-splice and GPU verification
- [docs/graphics-measurements.md](docs/graphics-measurements.md): cost of OGraf rendering
- [SECURITY.md](SECURITY.md): reporting vulnerabilities and known design points

## License

Apache-2.0, see [LICENSE](LICENSE). The Docker build downloads
[gstcefsrc](https://github.com/centricular/gstcefsrc) and the Chromium Embedded Framework, which
have their own licenses.
