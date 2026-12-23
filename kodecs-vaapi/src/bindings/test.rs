use std::sync::OnceLock;

use super::*;

#[test]
#[cfg_attr(miri, ignore = "calls dlopen, which Miri cannot run")]
fn a_missing_library_names_itself() {
	let message = load_with(&OnceLock::new(), "/dev/null/missing-libva-drm.so.2")
		.err()
		.expect("a missing library must fail to load")
		.to_string();
	assert!(message.starts_with("dlopen failed: "), "{message}");
	assert!(message.contains("missing-libva-drm.so.2"), "{message}");
}

/// A library lacking a symbol the crate calls fails to load, rather than when the symbol is first called.
#[test]
#[cfg_attr(miri, ignore = "calls dlopen, which Miri cannot run")]
fn a_missing_symbol_fails_the_load() {
	// The test binary itself exports none of libva's symbols.
	let library = libloading::os::unix::Library::this();
	// SAFETY: the program's own handle runs no initializers.
	let message = load_error(
		unsafe { Va::from_library(library) }
			.err()
			.expect("the test binary has no libva symbols"),
	)
	.to_string();
	assert!(message.starts_with("dlsym failed: "), "{message}");
	assert!(message.contains("vaErrorStr"), "{message}");
}

// Cross-architecture ABI layout assertions verified against `/usr/include/va/va.h`
// and `/usr/include/va/va_enc_h264.h`.
#[cfg(all(
	target_os = "linux",
	any(target_arch = "x86_64", target_arch = "aarch64", target_arch = "arm")
))]
const _: () = {
	assert!(std::mem::size_of::<VAConfigAttrib>() == 8);
	assert!(std::mem::align_of::<VAConfigAttrib>() == 4);
	assert!(std::mem::offset_of!(VAConfigAttrib, type_) == 0);
	assert!(std::mem::offset_of!(VAConfigAttrib, value) == 4);

	assert!(std::mem::size_of::<VAImageFormat>() == 48);
	assert!(std::mem::align_of::<VAImageFormat>() == 4);
	assert!(std::mem::offset_of!(VAImageFormat, fourcc) == 0);
	assert!(std::mem::offset_of!(VAImageFormat, bits_per_pixel) == 8);

	assert!(std::mem::size_of::<VAImage>() == 120);
	assert!(std::mem::align_of::<VAImage>() == 4);
	assert!(std::mem::offset_of!(VAImage, image_id) == 0);
	assert!(std::mem::offset_of!(VAImage, format) == 4);
	assert!(std::mem::offset_of!(VAImage, buf) == 52);
	assert!(std::mem::offset_of!(VAImage, width) == 56);
	assert!(std::mem::offset_of!(VAImage, height) == 58);
	assert!(std::mem::offset_of!(VAImage, data_size) == 60);
	assert!(std::mem::offset_of!(VAImage, num_planes) == 64);
	assert!(std::mem::offset_of!(VAImage, pitches) == 68);
	assert!(std::mem::offset_of!(VAImage, offsets) == 80);

	assert!(std::mem::size_of::<VAPictureH264>() == 36);
	assert!(std::mem::align_of::<VAPictureH264>() == 4);
	assert!(std::mem::offset_of!(VAPictureH264, picture_id) == 0);
	assert!(std::mem::offset_of!(VAPictureH264, frame_idx) == 4);
	assert!(std::mem::offset_of!(VAPictureH264, flags) == 8);
	assert!(std::mem::offset_of!(VAPictureH264, TopFieldOrderCnt) == 12);
	assert!(std::mem::offset_of!(VAPictureH264, BottomFieldOrderCnt) == 16);

	assert!(std::mem::size_of::<VAEncSequenceParameterBufferH264>() == 1132);
	assert!(std::mem::align_of::<VAEncSequenceParameterBufferH264>() == 4);
	assert!(std::mem::offset_of!(VAEncSequenceParameterBufferH264, intra_period) == 4);
	assert!(std::mem::offset_of!(VAEncSequenceParameterBufferH264, bits_per_second) == 16);
	assert!(std::mem::offset_of!(VAEncSequenceParameterBufferH264, picture_width_in_mbs) == 24);
	assert!(std::mem::offset_of!(VAEncSequenceParameterBufferH264, seq_fields) == 28);
	assert!(std::mem::offset_of!(VAEncSequenceParameterBufferH264, time_scale) == 1112);

	assert!(std::mem::size_of::<VAEncPictureParameterBufferH264>() == 648);
	assert!(std::mem::align_of::<VAEncPictureParameterBufferH264>() == 4);
	assert!(std::mem::offset_of!(VAEncPictureParameterBufferH264, CurrPic) == 0);
	assert!(std::mem::offset_of!(VAEncPictureParameterBufferH264, ReferenceFrames) == 36);
	assert!(std::mem::offset_of!(VAEncPictureParameterBufferH264, coded_buf) == 612);
	assert!(std::mem::offset_of!(VAEncPictureParameterBufferH264, pic_fields) == 628);

	assert!(std::mem::size_of::<VAEncSliceParameterBufferH264>() == 3140);
	assert!(std::mem::align_of::<VAEncSliceParameterBufferH264>() == 4);
	assert!(std::mem::offset_of!(VAEncSliceParameterBufferH264, macroblock_address) == 0);
	assert!(std::mem::offset_of!(VAEncSliceParameterBufferH264, RefPicList0) == 36);
	assert!(std::mem::offset_of!(VAEncSliceParameterBufferH264, RefPicList1) == 1188);
	assert!(std::mem::offset_of!(VAEncSliceParameterBufferH264, slice_qp_delta) == 3119);

	assert!(std::mem::size_of::<VAEncPackedHeaderParameterBuffer>() == 28);
	assert!(std::mem::align_of::<VAEncPackedHeaderParameterBuffer>() == 4);
	assert!(std::mem::offset_of!(VAEncPackedHeaderParameterBuffer, type_) == 0);
	assert!(std::mem::offset_of!(VAEncPackedHeaderParameterBuffer, bit_length) == 4);
	assert!(std::mem::offset_of!(VAEncPackedHeaderParameterBuffer, has_emulation_bytes) == 8);

	assert!(std::mem::size_of::<VAEncMiscParameterBuffer>() == 4);
	assert!(std::mem::align_of::<VAEncMiscParameterBuffer>() == 4);
	assert!(std::mem::offset_of!(VAEncMiscParameterBuffer, type_) == 0);
	assert!(std::mem::offset_of!(VAEncMiscParameterBuffer, data) == 4);

	assert!(std::mem::size_of::<VAEncMiscParameterRateControl>() == 60);
	assert!(std::mem::align_of::<VAEncMiscParameterRateControl>() == 4);
	assert!(std::mem::offset_of!(VAEncMiscParameterRateControl, bits_per_second) == 0);
	assert!(std::mem::offset_of!(VAEncMiscParameterRateControl, rc_flags) == 24);
	assert!(std::mem::offset_of!(VAEncMiscParameterRateControl, max_qp) == 32);

	assert!(std::mem::size_of::<VAEncMiscParameterHRD>() == 24);
	assert!(std::mem::align_of::<VAEncMiscParameterHRD>() == 4);
	assert!(std::mem::offset_of!(VAEncMiscParameterHRD, initial_buffer_fullness) == 0);
	assert!(std::mem::offset_of!(VAEncMiscParameterHRD, buffer_size) == 4);

	assert!(std::mem::size_of::<VAEncMiscParameterFrameRate>() == 24);
	assert!(std::mem::align_of::<VAEncMiscParameterFrameRate>() == 4);
	assert!(std::mem::offset_of!(VAEncMiscParameterFrameRate, framerate) == 0);
	assert!(std::mem::offset_of!(VAEncMiscParameterFrameRate, framerate_flags) == 4);

	assert!(std::mem::size_of::<VASurfaceStatus::Type>() == 4);
	assert!(std::mem::align_of::<VASurfaceStatus::Type>() == 4);
	assert!(VASurfaceStatus::VASurfaceRendering == 1);
	assert!(VASurfaceStatus::VASurfaceDisplaying == 2);
	assert!(VASurfaceStatus::VASurfaceReady == 4);
	assert!(VASurfaceStatus::VASurfaceSkipped == 8);
};

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
const _: () = {
	assert!(std::mem::size_of::<VAGenericValue>() == 16);
	assert!(std::mem::align_of::<VAGenericValue>() == 8);
	assert!(std::mem::offset_of!(VAGenericValue, type_) == 0);
	assert!(std::mem::offset_of!(VAGenericValue, value) == 8);

	assert!(std::mem::size_of::<VASurfaceAttrib>() == 24);
	assert!(std::mem::align_of::<VASurfaceAttrib>() == 8);
	assert!(std::mem::offset_of!(VASurfaceAttrib, type_) == 0);
	assert!(std::mem::offset_of!(VASurfaceAttrib, flags) == 4);
	assert!(std::mem::offset_of!(VASurfaceAttrib, value) == 8);

	assert!(std::mem::size_of::<VACodedBufferSegment>() == 48);
	assert!(std::mem::align_of::<VACodedBufferSegment>() == 8);
	assert!(std::mem::offset_of!(VACodedBufferSegment, size) == 0);
	assert!(std::mem::offset_of!(VACodedBufferSegment, bit_offset) == 4);
	assert!(std::mem::offset_of!(VACodedBufferSegment, status) == 8);
	assert!(std::mem::offset_of!(VACodedBufferSegment, buf) == 16);
	assert!(std::mem::offset_of!(VACodedBufferSegment, next) == 24);
};

#[cfg(all(target_os = "linux", target_arch = "arm"))]
const _: () = {
	assert!(std::mem::size_of::<VAGenericValue>() == 8);
	assert!(std::mem::align_of::<VAGenericValue>() == 4);
	assert!(std::mem::offset_of!(VAGenericValue, type_) == 0);
	assert!(std::mem::offset_of!(VAGenericValue, value) == 4);

	assert!(std::mem::size_of::<VASurfaceAttrib>() == 16);
	assert!(std::mem::align_of::<VASurfaceAttrib>() == 4);
	assert!(std::mem::offset_of!(VASurfaceAttrib, type_) == 0);
	assert!(std::mem::offset_of!(VASurfaceAttrib, flags) == 4);
	assert!(std::mem::offset_of!(VASurfaceAttrib, value) == 8);

	assert!(std::mem::size_of::<VACodedBufferSegment>() == 40);
	assert!(std::mem::align_of::<VACodedBufferSegment>() == 4);
	assert!(std::mem::offset_of!(VACodedBufferSegment, size) == 0);
	assert!(std::mem::offset_of!(VACodedBufferSegment, bit_offset) == 4);
	assert!(std::mem::offset_of!(VACodedBufferSegment, status) == 8);
	assert!(std::mem::offset_of!(VACodedBufferSegment, buf) == 16);
	assert!(std::mem::offset_of!(VACodedBufferSegment, next) == 20);
};
