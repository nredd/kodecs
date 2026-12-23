# kodecs-h264

H.264 bitstream syntax used by the VA-API encoder. This fork retains parsing and writing of NAL units, parameter sets, and slice headers; the upstream software encoder and decoder are not included.

The crate forbids unsafe Rust. Upstream attribution and licensing are retained in `Cargo.toml`, `LICENSE-APACHE`, and `LICENSE-MIT`.
