use std::collections::VecDeque;
use std::time::Duration;

use crate::bindings::{VASurfaceStatus, VA_STATUS_ERROR_OPERATION_FAILED};
use crate::mock::{Call, Mock, State};
use crate::surface::SyncError;
use crate::{VA_FOURCC_NV12, VA_RT_FORMAT_YUV420};

#[test]
fn a_failed_surface_destroys_those_made_before_it() {
	let (display, mock) = Mock::open(State {
		surfaces_left: Some(1),
		..Default::default()
	});
	mock.take_calls();
	let made = display.create_surfaces(VA_RT_FORMAT_YUV420, Some(VA_FOURCC_NV12), 64, 64, None, 3);
	assert!(made.is_err());
	let calls = mock.take_calls();
	let [Call::CreateSurface(id), Call::DestroySurface(destroyed)] = calls[..] else {
		panic!("the one surface made must be destroyed: {calls:?}");
	};
	assert_eq!(id, destroyed);
}

#[test]
fn a_surface_keeps_its_display_alive() {
	let (display, mock) = Mock::open(State::default());
	let mut surfaces = display
		.create_surfaces(VA_RT_FORMAT_YUV420, Some(VA_FOURCC_NV12), 64, 64, None, 1)
		.expect("create a surface");
	let surface = surfaces.pop().expect("one surface");
	let id = surface.id();
	drop(display);
	drop(surface);
	assert_eq!(
		mock.take_calls(),
		[
			Call::Initialize,
			Call::CreateSurface(id),
			Call::DestroySurface(id),
			Call::Terminate
		]
	);
}

#[test]
fn sync_with_timeout_waits_for_ready_surface() {
	let (display, mock) = Mock::open(State {
		surface_statuses: VecDeque::from([
			VASurfaceStatus::VASurfaceRendering,
			VASurfaceStatus::VASurfaceDisplaying,
			VASurfaceStatus::VASurfaceReady,
		]),
		..Default::default()
	});
	let surface = display
		.create_surfaces(VA_RT_FORMAT_YUV420, Some(VA_FOURCC_NV12), 64, 64, None, 1)
		.expect("create a surface")
		.pop()
		.expect("one surface");
	let id = surface.id();
	mock.take_calls();

	surface
		.sync_with_timeout(Some(Duration::from_secs(1)))
		.expect("transitions to ready");
	assert_eq!(
		mock.take_calls(),
		[
			Call::QuerySurfaceStatus(id),
			Call::QuerySurfaceStatus(id),
			Call::QuerySurfaceStatus(id),
			Call::SyncSurface(id),
		]
	);
}

#[test]
fn sync_with_timeout_times_out_and_handles_skipped_unknown_overflow_or_error() {
	let (display, mock) = Mock::open(State {
		surface_statuses: VecDeque::from([VASurfaceStatus::VASurfaceRendering]),
		..Default::default()
	});
	let surface = display
		.create_surfaces(VA_RT_FORMAT_YUV420, Some(VA_FOURCC_NV12), 64, 64, None, 1)
		.expect("create a surface")
		.pop()
		.expect("one surface");
	assert!(matches!(
		surface.sync_with_timeout(Some(Duration::MAX)),
		Err(SyncError::InvalidTimeout(Duration::MAX))
	));
	assert!(matches!(
		surface.sync_with_timeout(Some(Duration::from_millis(2))),
		Err(SyncError::Timeout(_))
	));

	mock.state().surface_statuses = VecDeque::from([VASurfaceStatus::VASurfaceSkipped]);
	assert!(matches!(
		surface.sync_with_timeout(Some(Duration::from_secs(1))),
		Err(SyncError::Skipped)
	));

	mock.state().surface_statuses = VecDeque::from([0xdead]);
	assert!(matches!(
		surface.sync_with_timeout(Some(Duration::from_secs(1))),
		Err(SyncError::UnknownStatus(0xdead))
	));

	mock.state().fail_query_status = true;
	let err = surface
		.sync_with_timeout(Some(Duration::from_secs(1)))
		.expect_err("query error");
	assert!(matches!(err, SyncError::Va(va) if va.va_status() == VA_STATUS_ERROR_OPERATION_FAILED as i32));
}
