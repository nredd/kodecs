# kodecs fork

This fork of [moq-dev/kodecs](https://github.com/moq-dev/kodecs) provides a narrowed, hardened VA-API H.264 encoder (`kodecs-vaapi`) and its syntax-only H.264 dependency (`kodecs-h264`).

## Scope

- `kodecs-vaapi`: Linux-only VA-API H.264 hardware encoder (NV12 input, Annex-B output, bare SPS/PPS accessors before the first frame, optional `sync_timeout` polling via `vaQuerySurfaceStatus`, session poisoning on submit/sync/output failures, and uninitialized-memory-safe image mapping via `MaybeUninit<u8>`). libva is loaded at runtime via `libloading` with only the H.264 encode symbols resolved.
- `kodecs-h264`: `#![forbid(unsafe_code)]` H.264 syntax parsing and writing (SPS, PPS, slice headers, NAL units).

## Development

Checks and hardware-test prerequisites are listed in [AGENTS.md](AGENTS.md). Hardware tests require a Linux VA-API render node and a compatible driver. The hardware job in the fork workflow runs only on explicit dispatch against a self-hosted runner.

Upstream licences and attribution notices are preserved in each crate directory.
