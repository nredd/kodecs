use std::collections::VecDeque;
use std::time::Duration;

use super::{coded_size, quantizers, validate_bitrate, Config, Encoder};
use crate::bindings::{
	VASurfaceStatus, VA_CODED_BUF_STATUS_BAD_BITSTREAM, VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW,
	VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK, VA_ENC_PACKED_HEADER_SEQUENCE,
};
use crate::mock::{Call, Mock, Segment, State};
use crate::testing::encode_config;

fn mock_encoder(state: State, sync_timeout: Option<Duration>) -> (Encoder, std::sync::Arc<Mock>) {
	let (display, mock) = Mock::open(state);
	let config = Config {
		sync_timeout,
		..encode_config(64, 64, 2_000_000, 30)
	};
	let encoder = Encoder::open_with_display(config, display).expect("open mock encoder");
	(encoder, mock)
}

fn frame() -> Vec<u8> {
	vec![128u8; 64 * 64 * 3 / 2]
}

#[test]
fn a_coded_buffer_holds_three_bytes_per_macroblock_pixel_and_headers() {
	assert_eq!(coded_size((1920, 1080)).expect("a 1080p size"), 3 * 1920 * 1088 + 65536);
}

#[test]
fn a_size_past_usize_or_u32_is_refused() {
	coded_size((u32::MAX, 16)).expect_err("a width past u32 once rounded up");
	#[cfg(target_pointer_width = "64")]
	coded_size((u32::MAX - 15, u32::MAX - 15)).expect_err("three times the area overflows usize");
}

#[test]
fn quantizer_bounds_are_validated_for_h264() {
	assert_eq!(quantizers(None).unwrap(), (24, 51));
	assert!(quantizers(Some(&(0..=52))).is_err());
	assert_eq!(quantizers(Some(&(1..=1))).unwrap(), (1, 1));
	assert!(quantizers(Some(&(0..=0))).is_err());
	let mut empty = 5..=5;
	empty.next();
	assert!(quantizers(Some(&empty)).is_err());
}

#[test]
fn bitrate_validation_rejects_zero_and_zero_hrd() {
	assert!(validate_bitrate(0, 30).is_err());
	assert!(validate_bitrate(1, 30).is_err());
	assert!(validate_bitrate(10, 60).is_err());
	assert!(validate_bitrate(10, 30).is_ok());
}

#[test]
fn refuses_driver_without_packed_sps_and_pps() {
	let (display, _mock) = Mock::open(State {
		packed_headers: VA_ENC_PACKED_HEADER_SEQUENCE,
		..Default::default()
	});
	assert!(Encoder::open_with_display(encode_config(64, 64, 2_000_000, 30), display).is_err());
}

#[test]
fn zero_framerate_clamps_misc_param_to_one() {
	let (display, mock) = Mock::open(State {
		coded: vec![Segment::new(0, &[0, 0, 0, 1, 0x65, 0x88])],
		..Default::default()
	});
	let config = Config {
		framerate: 0,
		..encode_config(64, 64, 2_000_000, 30)
	};
	let mut encoder = Encoder::open_with_display(config, display).expect("open mock encoder");
	encoder.encode_nv12(&frame(), true).expect("encode succeeds");
	assert_eq!(mock.state().framerate_params, [(1 << 16) | 1]);
}

#[test]
fn encoder_drops_resources_in_va_api_order() {
	let (encoder, mock) = mock_encoder(State::default(), None);
	let _ = mock.take_calls();
	drop(encoder);
	let calls = mock.take_calls();
	let kinds: Vec<&str> = calls
		.iter()
		.map(|call| match call {
			Call::DestroyBuffer(_) => "DestroyBuffer",
			Call::DestroyContext(_) => "DestroyContext",
			Call::DestroySurface(_) => "DestroySurface",
			Call::DestroyConfig(_) => "DestroyConfig",
			Call::Terminate => "Terminate",
			other => panic!("unexpected call during Encoder drop: {other:?}"),
		})
		.collect();
	assert_eq!(
		kinds,
		[
			"DestroyBuffer",
			"DestroyContext",
			"DestroySurface",
			"DestroySurface",
			"DestroySurface",
			"DestroyConfig",
			"Terminate",
		]
	);
	assert!(mock.state().terminated());
}

#[test]
fn upload_into_uninitialized_image_and_encode_succeeds() {
	let (mut encoder, mock) = mock_encoder(
		State {
			coded: vec![Segment::new(0, &[0, 0, 0, 1, 0x65, 0x88])],
			..Default::default()
		},
		None,
	);
	let sps = encoder.sps().to_vec();
	let pps = encoder.pps().to_vec();
	assert_eq!(sps.first().copied(), Some(0x67));
	assert_eq!(pps.first().copied(), Some(0x68));

	let out = encoder.encode_nv12(&frame(), true).expect("encode succeeds");
	assert!(!out.is_empty());
	assert!(!encoder.is_poisoned());
	let packed = &mock.state().packed_data;
	assert!(packed.len() >= 2);
	assert_eq!(&packed[0][4..], sps.as_slice());
	assert_eq!(&packed[1][4..], pps.as_slice());
}

#[test]
fn set_bitrate_is_atomic_on_invalid_input() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			coded: vec![Segment::new(0, &[0, 0, 0, 1, 0x65, 0x88])],
			..Default::default()
		},
		None,
	);
	assert!(encoder.set_bitrate(0).is_err());
	assert_eq!(encoder.config().bitrate, 2_000_000);
	assert!(!encoder.reset_rate_control);

	assert!(encoder.set_bitrate(1).is_err());
	assert_eq!(encoder.config().bitrate, 2_000_000);
	assert!(!encoder.reset_rate_control);

	encoder.set_bitrate(1_000_000).expect("valid bitrate");
	assert_eq!(encoder.config().bitrate, 1_000_000);
	assert!(encoder.reset_rate_control);
	assert!(!encoder.encode_nv12(&frame(), false).expect("still usable").is_empty());
	assert!(!encoder.reset_rate_control);
}

#[test]
fn counter_at_max_forces_idr_without_overflow() {
	let (mut encoder, mock) = mock_encoder(
		State {
			coded: vec![Segment::new(0, &[0, 0, 0, 1, 0x65, 0x88])],
			..Default::default()
		},
		None,
	);
	encoder.counter = u32::MAX;
	encoder.reference = Some((0, u32::MAX - 1));
	mock.state().packed_data.clear();
	let out = encoder.encode_nv12(&frame(), false).expect("encode forces IDR");
	assert!(!out.is_empty());
	assert_eq!(encoder.counter, 1);
	assert_eq!(encoder.idrs, 1);
	assert_eq!(&mock.state().packed_data[0][4..], encoder.sps());
}

fn assert_poisoned(encoder: &mut Encoder) {
	assert!(encoder.is_poisoned(), "encoder must be poisoned after error");
	let err = encoder.encode_nv12(&frame(), false).expect_err("rejects encode");
	assert!(err.to_string().contains("poisoned"), "{err}");
	let err = encoder.set_bitrate(1_000_000).expect_err("rejects set_bitrate");
	assert!(err.to_string().contains("poisoned"), "{err}");
}

#[test]
fn failed_begin_poisons_encoder() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			fail_begin: true,
			..Default::default()
		},
		None,
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);
}

#[test]
fn failed_render_attempts_abort_end_and_poisons() {
	let (mut encoder, mock) = mock_encoder(
		State {
			fail_render: true,
			..Default::default()
		},
		None,
	);
	let err = encoder.encode_nv12(&frame(), true).expect_err("render fails");
	assert!(err.to_string().contains("picture render"), "{err}");
	assert!(mock.take_calls().iter().any(|call| matches!(call, Call::EndPicture(_))));
	assert_poisoned(&mut encoder);
}

#[test]
fn failed_end_poisons_encoder() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			fail_end: true,
			..Default::default()
		},
		None,
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);
}

#[test]
fn failed_sync_poisons_encoder() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			fail_sync: true,
			..Default::default()
		},
		None,
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);
}

#[test]
fn failed_put_poisons_encoder() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			fail_put: true,
			..Default::default()
		},
		None,
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);
}

#[test]
fn empty_and_corrupt_coded_output_poison_encoder() {
	let cases = [
		vec![],
		vec![Segment::new(0, b"")],
		vec![Segment::new(VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK, b"x")],
		vec![Segment::new(VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW, b"x")],
		vec![Segment::new(VA_CODED_BUF_STATUS_BAD_BITSTREAM, b"x")],
	];
	for coded in cases {
		let (mut encoder, _mock) = mock_encoder(
			State {
				coded,
				..Default::default()
			},
			None,
		);
		assert!(encoder.encode_nv12(&frame(), true).is_err());
		assert_eq!(encoder.counter, 0);
		assert!(encoder.reference.is_none());
		assert_poisoned(&mut encoder);
	}
}

#[test]
fn sync_timeout_transitions_timeout_skipped_unknown_and_error() {
	let (mut encoder, _mock) = mock_encoder(
		State {
			surface_statuses: VecDeque::from([VASurfaceStatus::VASurfaceRendering, VASurfaceStatus::VASurfaceReady]),
			coded: vec![Segment::new(0, &[0, 0, 0, 1, 0x65, 0x88])],
			..Default::default()
		},
		Some(Duration::from_secs(1)),
	);
	assert!(!encoder.encode_nv12(&frame(), true).expect("becomes ready").is_empty());
	assert!(!encoder.is_poisoned());

	let (mut encoder, _mock) = mock_encoder(
		State {
			surface_statuses: VecDeque::from([VASurfaceStatus::VASurfaceRendering]),
			..Default::default()
		},
		Some(Duration::from_millis(2)),
	);
	let err = encoder.encode_nv12(&frame(), true).expect_err("times out");
	assert!(err.to_string().contains("timed out"), "{err}");
	assert_poisoned(&mut encoder);

	let (mut encoder, _mock) = mock_encoder(
		State {
			surface_statuses: VecDeque::from([VASurfaceStatus::VASurfaceSkipped]),
			..Default::default()
		},
		Some(Duration::from_secs(1)),
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);

	let (mut encoder, _mock) = mock_encoder(
		State {
			surface_statuses: VecDeque::from([0xdead]),
			..Default::default()
		},
		Some(Duration::from_secs(1)),
	);
	let err = encoder.encode_nv12(&frame(), true).expect_err("unknown status");
	assert!(err.to_string().contains("unknown VASurfaceStatus"), "{err}");
	assert_poisoned(&mut encoder);

	let (mut encoder, _mock) = mock_encoder(
		State {
			fail_query_status: true,
			..Default::default()
		},
		Some(Duration::from_secs(1)),
	);
	assert!(encoder.encode_nv12(&frame(), true).is_err());
	assert_poisoned(&mut encoder);
}
