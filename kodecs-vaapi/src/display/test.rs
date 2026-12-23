use std::path::Path;

use crate::bindings::{VAEntrypoint, VAProfile, VASurfaceAttribType, VA_STATUS_ERROR_OPERATION_FAILED};
use crate::config::MAX_QUERY_COUNT;
use crate::mock::{Call, Mock, State};
use crate::{Display, OpenDrmDisplayError};

#[test]
fn a_failed_initialize_terminates_the_display() {
	let mock = Mock::new(State {
		initialize: VA_STATUS_ERROR_OPERATION_FAILED as i32,
		..Default::default()
	});
	let Err(err) = Display::open_with(mock.clone(), Path::new("/dev/null")) else {
		panic!("a failed vaInitialize must fail the open");
	};
	assert!(matches!(err, OpenDrmDisplayError::VaInitialize(_)), "{err}");
	assert_eq!(mock.take_calls(), [Call::Initialize, Call::Terminate]);
}

#[test]
fn a_missing_device_reaches_no_driver() {
	let mock = Mock::new(State::default());
	let Err(err) = Display::open_with(mock.clone(), Path::new("/dev/null/renderD128")) else {
		panic!("a missing device must fail the open");
	};
	assert!(matches!(err, OpenDrmDisplayError::DeviceOpen(_)), "{err}");
	assert_eq!(mock.take_calls(), []);
}

#[test]
fn the_last_clone_terminates_the_display_once() {
	let (display, mock) = Mock::open(State::default());
	assert_eq!(mock.take_calls(), [Call::Initialize]);
	let clone = display.clone();
	drop(display);
	assert_eq!(mock.take_calls(), []);
	drop(clone);
	assert_eq!(mock.take_calls(), [Call::Terminate]);
}

#[test]
fn a_display_stays_unwind_safe() {
	fn assert_unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	assert_unwind_safe::<Display>();
	assert_unwind_safe::<crate::Surface>();
}

#[test]
fn query_caps_huge_counts_and_short_circuits_zero() {
	let (display, mock) = Mock::open(State::default());
	for bad in [-1, (MAX_QUERY_COUNT + 1) as i32, i32::MAX] {
		mock.state().max_entrypoints = Some(bad);
		assert!(display.query_config_entrypoints(VAProfile::VAProfileH264Main).is_err());
		mock.state().max_image_formats = Some(bad);
		assert!(display.query_image_formats().is_err());
	}
	mock.state().max_entrypoints = Some(0);
	assert!(display
		.query_config_entrypoints(VAProfile::VAProfileH264Main)
		.expect("zero entrypoints")
		.is_empty());
	mock.state().max_image_formats = Some(0);
	assert!(display.query_image_formats().expect("zero formats").is_empty());

	let mut config = display
		.create_config(vec![], VAProfile::VAProfileH264Main, VAEntrypoint::VAEntrypointEncSlice)
		.expect("create config");
	for bad in [(MAX_QUERY_COUNT + 1) as u32, u32::MAX] {
		mock.state().query_surface_attribs_count = Some(bad);
		assert!(config
			.query_surface_attributes_by_type(VASurfaceAttribType::VASurfaceAttribMinWidth)
			.is_err());
	}
	mock.state().query_surface_attribs_count = Some(0);
	assert!(config
		.query_surface_attributes_by_type(VASurfaceAttribType::VASurfaceAttribMinWidth)
		.expect("zero attributes")
		.is_empty());
}
