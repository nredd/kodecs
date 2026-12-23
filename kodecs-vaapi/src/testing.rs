//! What the hardware tests share: the render node they run on, and fixtures.

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};

use crate::{Codec, Display};

/// The render node every hardware test opens, from `KODECS_VAAPI_DEVICE`.
pub fn device() -> PathBuf {
	match std::env::var_os("KODECS_VAAPI_DEVICE") {
		Some(path) => PathBuf::from(path),
		None => panic!("set KODECS_VAAPI_DEVICE to a render node"),
	}
}

/// Opens [`device`].
pub fn display() -> Display {
	let device = device();
	Display::open_drm_display(&device).unwrap_or_else(|err| panic!("open {}: {err}", device.display()))
}

/// An H.264 configuration at 30 fps with the default QP range, the color a decoder assumes, and no node named.
pub fn encode_config(width: u32, height: u32, bitrate: u32, gop: u32) -> crate::encode::Config {
	crate::encode::Config {
		codec: Codec::H264,
		width,
		height,
		framerate: 30,
		bitrate,
		gop: std::num::NonZeroU32::new(gop).expect("a nonzero GOP"),
		qp: None,
		device: None,
		color: crate::Color::infer(height),
		sync_timeout: None,
	}
}

/// A diagonal gradient with a block moving across it, so a stale or
/// misplaced reference shows up as the block in the wrong place.
pub fn nv12_frame(width: u32, height: u32, step: u32) -> Vec<u8> {
	let (w, h) = (width as usize, height as usize);
	let mut data = vec![128u8; w * h + w * h.div_ceil(2)];
	for y in 0..h {
		for x in 0..w {
			data[y * w + x] = (32 + (x + y) * 160 / (w + h)) as u8;
		}
	}
	let x0 = (step as usize * 8) % (w / 2);
	for y in h / 4..h / 2 {
		for x in x0..x0 + w / 4 {
			data[y * w + x] = 220;
		}
	}
	data
}

/// Returns a temporary file path unique to this call.
pub fn temp_path(codec: Codec) -> PathBuf {
	static NEXT: AtomicU32 = AtomicU32::new(0);
	let index = NEXT.fetch_add(1, Ordering::Relaxed);
	let _ = codec;
	std::env::temp_dir().join(format!("kodecs-vaapi-{}-{index}.264", std::process::id()))
}

/// Decodes an H.264 elementary stream with ffmpeg's software decoder into packed NV12
/// pictures, one after another.
pub fn ffmpeg_decode(codec: Codec, stream: &[u8]) -> Vec<u8> {
	let path = temp_path(codec);
	std::fs::write(&path, stream).expect("write the elementary stream");
	let output = Command::new("ffmpeg")
		.args(["-v", "error", "-i"])
		.arg(&path)
		.args(["-pix_fmt", "nv12", "-f", "rawvideo", "-"])
		.output();
	let _ = std::fs::remove_file(&path);
	let output = output.expect("run ffmpeg");
	assert!(
		output.status.success(),
		"ffmpeg refused the stream: {}",
		String::from_utf8_lossy(&output.stderr)
	);
	output.stdout
}
