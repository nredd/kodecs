# kodecs-vaapi

A small, self-contained **VA-API H.264 hardware encoder** for Linux (Intel / AMD),
derived from
[discord/cros-libva @ discord-0.0.13](https://github.com/discord/cros-libva/tree/discord-0.0.13)
and
[discord/cros-codecs @ discord-0.0.5](https://github.com/discord/cros-codecs/tree/discord-0.0.5)
(both BSD-3-Clause), themselves forks of ChromiumOS's
[cros-libva](https://github.com/chromeos/cros-libva) and
[cros-codecs](https://github.com/chromeos/cros-codecs), respectively.

## Scope

This fork retains only the low-latency H.264 encode path (tightly-packed NV12 in,
Annex-B H.264 out, IPPP with one reference frame). H.265, AV1, decode, DMA-BUF,
VPP, surface pooling, and fuzzing harnesses have been removed along with their
unused `libva` symbols.

Key safety properties:

- **Uninitialized mapped memory:** `ImageMut` exposes mapped driver memory only
  as `&mut [MaybeUninit<u8>]` via `ImageMut::as_uninit_mut` (no `AsMut<[u8]>`).
- **Drop order and poisoning:** `Encoder` drops its coded buffer, context,
  surfaces, config, and display in VA-API teardown order. Any upload-submit,
  encode, sync, or coded-output failure poisons the session so it cannot be
  reused. A failed `vaRenderPicture` attempts a best-effort `vaEndPicture`
  before returning.
- **Coded buffer validation:** `MappedCodedBuffer` bounds segment traversal
  (`MAX_CODED_SEGMENTS`), checks segment alignment, rejects null nonzero
  segments, checks total size against the coded buffer capacity, rejects empty
  output, and refuses `SLICE_OVERFLOW`, `FRAME_SIZE_OVERFLOW`, and
  `BAD_BITSTREAM` status flags.
- **Matching SPS/PPS:** `Encoder::new` requires packed SPS and PPS headers and
  exposes the exact bare NAL units via `Encoder::sps()` and `Encoder::pps()`
  before the first frame is encoded.
- **Bounded sync polling:** `Config::sync_timeout` polls `vaQuerySurfaceStatus`
  until `VASurfaceReady` before calling `vaSyncSurface`. A driver ioctl blocked
  inside the kernel cannot be interrupted in-process; hard killability requires
  process isolation.
- **Cross-architecture ABI checks:** `src/bindings/test.rs` enforces compile-time
  size, alignment, and field-offset assertions against the system `libva` headers
  for `x86_64`, `aarch64`, and `arm`.
- **Checked-in runtime bindings:** `libva` is loaded at runtime via `libloading`
  with only the symbols required for H.264 encode. Building needs no `libclang`,
  no `libva-dev`, and no build script.

## Layout

- `src/`: runtime `libva` bindings (`bindings`, `api`), RAII wrappers
  (`display`, `config`, `context`, `surface`, `buffer`, `image`, `picture`,
  `generic_value`), color metadata (`color`), and the H.264 encoder (`encode`).
- `libva-wrapper.h` and [`bindgen.sh`](./bindgen.sh): regenerates
  `src/bindings/libva.rs` for the H.264 encode symbol allowlist.

## Licensing

BSD-3-Clause (see [`LICENSE`](./LICENSE)). Vendored upstreams keep their notices:
[`LICENSE.cros-codecs`](./LICENSE.cros-codecs), and the libva headers the
bindings are generated from under [`LICENSE.libva`](./LICENSE.libva) (MIT).
