// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VA-API H.264 hardware encoder, with libva loaded at runtime.
//!
//! [`encode::Encoder`] opens a [`Display`] and encodes tightly-packed NV12
//! frames into an Annex-B H.264 elementary stream using `kodecs-h264` for SPS,
//! PPS, and slice headers.

// VA-API is Linux-only, so elsewhere the crate is an empty stub.
#![cfg_attr(
	not(target_os = "linux"),
	allow(
		rustdoc::broken_intra_doc_links,
		reason = "the items these docs link to are Linux-only"
	)
)]
#![cfg(target_os = "linux")]

mod api;
mod bindings;
mod buffer;
mod config;
mod context;
mod display;
mod image;
mod picture;
mod surface;
mod usage_hint;

// Vendored from discord/cros-codecs (BSD-3-Clause): thin VA-API H.264 encode
// driver. kodecs-h264 parses and writes the H.264 syntax.
pub mod encode;

// Written for this crate: the color space the encoder labels its stream with.
mod color;

#[cfg(test)]
mod mock;
#[cfg(test)]
mod test;
#[cfg(test)]
mod testing;

// The vendored modules name each other's items through these crate-root globs,
// as upstream does. Only the items below are public.
use bindings::*;
use buffer::*;
use config::*;
use context::*;
use picture::*;

pub use bindings::{LoadError, VAEntrypoint, VAImage, VAImageFormat, VAProfile, VA_FOURCC_NV12, VA_RT_FORMAT_YUV420};
pub use color::{Color, Matrix};
pub use display::{Display, DrmDeviceIterator, OpenDrmDisplayError};
pub use image::ImageMut;
pub use surface::Surface;
pub use usage_hint::UsageHint;

use std::num::NonZeroI32;

/// Non-zero status constants for synthetic `VaError`s.
pub(crate) mod va_err {
	use std::num::NonZeroI32;

	use crate::bindings;

	pub(crate) const OPERATION_FAILED: NonZeroI32 =
		NonZeroI32::new(bindings::VA_STATUS_ERROR_OPERATION_FAILED as i32).unwrap();
	pub(crate) const ALLOCATION_FAILED: NonZeroI32 =
		NonZeroI32::new(bindings::VA_STATUS_ERROR_ALLOCATION_FAILED as i32).unwrap();
	pub(crate) const INVALID_BUFFER: NonZeroI32 =
		NonZeroI32::new(bindings::VA_STATUS_ERROR_INVALID_BUFFER as i32).unwrap();
	pub(crate) const INVALID_IMAGE: NonZeroI32 =
		NonZeroI32::new(bindings::VA_STATUS_ERROR_INVALID_IMAGE as i32).unwrap();
	pub(crate) const INVALID_PARAMETER: NonZeroI32 =
		NonZeroI32::new(bindings::VA_STATUS_ERROR_INVALID_PARAMETER as i32).unwrap();
}

/// A `VAStatus` that is guaranteed to not be `VA_STATUS_SUCCESS`.
#[derive(Debug)]
pub struct VaError(NonZeroI32);

impl VaError {
	/// Returns an error carrying a nonzero `status`, for a call libva reported as
	/// successful whose result we cannot use.
	pub(crate) fn status(status: NonZeroI32) -> Self {
		Self(status)
	}

	/// Returns the `VAStatus` of this error.
	pub fn va_status(&self) -> VAStatus {
		self.0.get() as VAStatus
	}
}

impl std::fmt::Display for VaError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		// An error from a driver means libva loaded; one made up without it has only its code.
		f.write_str(&describe(self.0.get(), bindings::loaded()))
	}
}

/// Describes `status` with `vaErrorStr` from `va`, or by its code without libva.
fn describe(status: VAStatus, va: Option<&bindings::Va>) -> std::borrow::Cow<'static, str> {
	// SAFETY: `vaErrorStr` returns a statically allocated, NUL-terminated string for any
	// status, an unknown one included.
	let text = va.map_or(std::ptr::null(), |va| unsafe { va.vaErrorStr(status) });
	match text.is_null() {
		true => format!("VA-API status {status:#x}").into(),
		// SAFETY: the string is non-null, NUL-terminated, and statically allocated (never freed).
		false => unsafe { std::ffi::CStr::from_ptr(text) }.to_string_lossy(),
	}
}

impl std::error::Error for VaError {}

/// Checks a VA return value and returns a `VaError` if it is not `VA_STATUS_SUCCESS`.
///
/// This can be used on the return value of any VA function returning `VAStatus` in order to
/// convert it to a proper Rust `Result`.
fn va_check(code: VAStatus) -> Result<(), VaError> {
	match NonZeroI32::new(code) {
		None => Ok(()),
		Some(nonzero) => Err(VaError(nonzero)),
	}
}

/// Converts `value` to the integer type a libva parameter takes, failing as an invalid
/// parameter when it does not fit rather than passing libva a wrapped one.
fn ffi_int<T: TryFrom<U>, U>(value: U) -> Result<T, VaError> {
	T::try_from(value).map_err(|_| VaError::status(va_err::INVALID_PARAMETER))
}
