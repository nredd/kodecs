// Vendored from discord/cros-codecs (BSD-3-Clause).
// kodecs-h264 parses and writes the H.264 syntax.

/// A video coding format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Codec {
	/// H.264 (AVC).
	H264,
}
