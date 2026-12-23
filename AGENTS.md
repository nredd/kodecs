# Fork rules

This fork is maintained for the VA-API H.264 encoder. Preserve upstream licences and attribution.

Before pushing, run the following with the machine's required Cargo serialization and environment:

- `cargo fmt --all --check`
- `cargo clippy --all-targets --all-features --locked -- -D warnings`
- `RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features --locked`
- `cargo test --all-targets --all-features --locked`
- `cargo test --doc --all-features --locked`
- `cargo check --tests --all-features --locked --target aarch64-unknown-linux-gnu`
- `cargo check --tests --all-features --locked --target armv7-unknown-linux-gnueabihf`
- `KODECS_VAAPI_DEVICE=/dev/dri/renderD128 cargo test -p kodecs-vaapi --lib --locked -- --ignored`
- Run the mock tests under Miri when its nightly component is available.

Document unavailable hardware or tooling and do not represent a skipped check as passing. Every unsafe block must have a `SAFETY:` argument. Never put private network or host information into this public fork.
