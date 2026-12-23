// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::time::{Duration, Instant};

use thiserror::Error;
use tracing::error;

use crate::bindings;
use crate::display::Display;
use crate::ffi_int;
use crate::va_check;
use crate::UsageHint;
use crate::VASurfaceID;
use crate::VaError;

/// Error returned when waiting for a surface to complete pending operations with a timeout.
#[derive(Debug, Error)]
pub(crate) enum SyncError {
	/// A libva call failed.
	#[error("{0}")]
	Va(#[from] VaError),
	/// The configured timeout overflows `Instant`.
	#[error("surface sync timeout {0:?} overflows Instant")]
	InvalidTimeout(Duration),
	/// The surface did not reach `VASurfaceReady` before the configured deadline.
	#[error("surface sync timed out after {0:?}")]
	Timeout(Duration),
	/// The driver reported `VASurfaceSkipped` during encode.
	#[error("driver reported VASurfaceSkipped for encoded surface")]
	Skipped,
	/// The driver returned an unrecognized `VASurfaceStatus`.
	#[error("driver returned unknown VASurfaceStatus {0:#x}")]
	UnknownStatus(u32),
}

/// An owned VA surface tied to a particular [`Display`].
pub struct Surface {
	display: Display,
	id: bindings::VASurfaceID,
	width: u32,
	height: u32,
}

fn generic_int(value: i32) -> bindings::VAGenericValue {
	bindings::VAGenericValue {
		type_: bindings::VAGenericValueType::VAGenericValueTypeInteger,
		value: bindings::_VAGenericValue__bindgen_ty_1 { i: value },
	}
}

fn pixel_format_attrib(fourcc: u32) -> bindings::VASurfaceAttrib {
	bindings::VASurfaceAttrib {
		type_: bindings::VASurfaceAttribType::VASurfaceAttribPixelFormat,
		flags: bindings::VA_SURFACE_ATTRIB_SETTABLE,
		value: generic_int(fourcc as i32),
	}
}

fn usage_hint_attrib(usage_hint: UsageHint) -> bindings::VASurfaceAttrib {
	bindings::VASurfaceAttrib {
		type_: bindings::VASurfaceAttribType::VASurfaceAttribUsageHint,
		flags: bindings::VA_SURFACE_ATTRIB_SETTABLE,
		value: generic_int(usage_hint.bits() as i32),
	}
}

impl Surface {
	/// Creates `count` driver-allocated surfaces by wrapping `vaCreateSurfaces`.
	pub(crate) fn new(
		display: Display,
		rt_format: u32,
		va_fourcc: Option<u32>,
		width: u32,
		height: u32,
		usage_hint: Option<UsageHint>,
		count: usize,
	) -> Result<Vec<Self>, VaError> {
		let mut surfaces = Vec::new();

		for _ in 0..count {
			let mut attrs = Vec::new();
			if let Some(usage_hint) = usage_hint {
				attrs.push(usage_hint_attrib(usage_hint));
			}
			if let Some(fourcc) = va_fourcc {
				attrs.push(pixel_format_attrib(fourcc));
			}
			let attrs_ptr = if attrs.is_empty() {
				std::ptr::null_mut()
			} else {
				attrs.as_mut_ptr()
			};

			let mut surface_id: VASurfaceID = 0;
			// SAFETY: `display` is a valid initialized `VADisplay`, `surface_id` is writable
			// for the single surface requested, and `attrs_ptr` is either null (when `attrs` is
			// empty) or valid for `attrs.len()` initialized entries.
			va_check(unsafe {
				display.api().vaCreateSurfaces(
					display.handle(),
					rt_format,
					width,
					height,
					&mut surface_id,
					1,
					attrs_ptr,
					ffi_int(attrs.len())?,
				)
			})?;
			surfaces.push(Self {
				display: display.clone(),
				id: surface_id,
				width,
				height,
			});
		}

		Ok(surfaces)
	}

	/// The display that created this surface.
	pub fn display(&self) -> &Display {
		&self.display
	}

	/// Blocks until all pending operations on the render target have completed.
	pub fn sync(&self) -> Result<(), VaError> {
		sync_surface(&self.display, self.id)
	}

	/// Waits for `self` to complete pending operations, polling `vaQuerySurfaceStatus`
	/// until `VASurfaceReady` when `timeout` is `Some`, or calling `vaSyncSurface`
	/// directly when `None`.
	#[cfg(test)]
	pub(crate) fn sync_with_timeout(&self, timeout: Option<Duration>) -> Result<(), SyncError> {
		match timeout {
			None => self.sync().map_err(SyncError::Va),
			Some(timeout) => sync_surface_with_timeout(&self.display, self.id, timeout),
		}
	}

	/// Convenience function to return a `VASurfaceID` vector.
	pub(crate) fn as_id_vec(surfaces: &[Self]) -> Vec<bindings::VASurfaceID> {
		surfaces.iter().map(|surface| surface.id).collect()
	}

	/// Returns the ID of this surface.
	pub(crate) fn id(&self) -> bindings::VASurfaceID {
		self.id
	}

	/// Returns the dimensions of this surface.
	pub fn size(&self) -> (u32, u32) {
		(self.width, self.height)
	}
}

/// Calls `vaSyncSurface` directly without polling `vaQuerySurfaceStatus`.
pub(crate) fn sync_surface(display: &Display, surface_id: bindings::VASurfaceID) -> Result<(), VaError> {
	// SAFETY: `surface_id` is a valid `VASurfaceID` belonging to `display`.
	va_check(unsafe { display.api().vaSyncSurface(display.handle(), surface_id) })
}

/// Polls `vaQuerySurfaceStatus` on `surface_id` until `VASurfaceReady` within `timeout`,
/// then calls `vaSyncSurface`.
pub(crate) fn sync_surface_with_timeout(
	display: &Display,
	surface_id: bindings::VASurfaceID,
	timeout: Duration,
) -> Result<(), SyncError> {
	let deadline = Instant::now()
		.checked_add(timeout)
		.ok_or(SyncError::InvalidTimeout(timeout))?;
	let mut yielded = false;
	let mut sleep = Duration::from_micros(200);
	loop {
		let mut status: bindings::VASurfaceStatus::Type = 0;
		// SAFETY: `display` is valid, `surface_id` is a valid surface on `display`, and
		// `status` is a valid writable output pointer.
		va_check(unsafe {
			display
				.api()
				.vaQuerySurfaceStatus(display.handle(), surface_id, &mut status)
		})?;
		match status {
			bindings::VASurfaceStatus::VASurfaceReady => {
				return sync_surface(display, surface_id).map_err(SyncError::Va);
			}
			bindings::VASurfaceStatus::VASurfaceSkipped => return Err(SyncError::Skipped),
			bindings::VASurfaceStatus::VASurfaceRendering | bindings::VASurfaceStatus::VASurfaceDisplaying => {
				let now = Instant::now();
				if now >= deadline {
					return Err(SyncError::Timeout(timeout));
				}
				if !yielded {
					yielded = true;
					std::thread::yield_now();
				} else {
					let remaining = deadline.saturating_duration_since(now);
					std::thread::sleep(sleep.min(remaining));
					sleep = (sleep * 2).min(Duration::from_millis(1));
				}
			}
			other => return Err(SyncError::UnknownStatus(other)),
		}
	}
}

impl Drop for Surface {
	fn drop(&mut self) {
		// SAFETY: `self.id` is a valid `VASurfaceID` belonging to `self.display`, destroyed once on drop.
		let status = va_check(unsafe {
			self.display
				.api()
				.vaDestroySurfaces(self.display.handle(), &mut self.id, 1)
		});
		if let Err(e) = status {
			error!("vaDestroySurfaces failed: {e}");
		}
	}
}

#[cfg(test)]
mod test;
