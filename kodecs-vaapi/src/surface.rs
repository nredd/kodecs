// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::os::raw::c_void;
use std::time::{Duration, Instant};

use thiserror::Error;

use crate::bindings;
use crate::display::Display;
use crate::ffi_int;
use crate::va_check;
use crate::UsageHint;
use crate::VASurfaceID;
use crate::VaError;

/// Error returned when waiting for a surface to complete pending operations.
#[derive(Debug, Error)]
pub(crate) enum SyncError {
	/// A libva call failed.
	#[error("{0}")]
	Va(#[from] VaError),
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

/// Trait describing a memory backing for surfaces.
///
/// Using external memory for backing a VA surface is done in two steps:
///
/// 1. Build the descriptor specific to the memory type we want to use,
/// 2. Mention this descriptor as an attribute to be passed to `vaCreateSurfaces`.
pub trait SurfaceMemoryDescriptor {
	/// Calls `create` with `attrs` and the attributes that attach this memory to the surface.
	///
	/// Whatever those attributes point at lives, unmoved, until `create` returns.
	fn create_with<R>(
		&mut self,
		attrs: Vec<bindings::VASurfaceAttrib>,
		create: impl FnOnce(&mut [bindings::VASurfaceAttrib]) -> R,
	) -> R;
}

/// Used when we want the VA driver to allocate surface memory for us. In this case we don't need
/// to add any specific attribute for surface creation.
impl SurfaceMemoryDescriptor for () {
	fn create_with<R>(
		&mut self,
		mut attrs: Vec<bindings::VASurfaceAttrib>,
		create: impl FnOnce(&mut [bindings::VASurfaceAttrib]) -> R,
	) -> R {
		create(&mut attrs)
	}
}

/// An owned VA surface that is tied to a particular `Display`.
pub struct Surface<D: SurfaceMemoryDescriptor> {
	display: Display,
	id: bindings::VASurfaceID,
	descriptor: D,
	width: u32,
	height: u32,
}

impl From<i32> for bindings::VAGenericValue {
	fn from(i: i32) -> Self {
		Self {
			type_: bindings::VAGenericValueType::VAGenericValueTypeInteger,
			value: bindings::_VAGenericValue__bindgen_ty_1 { i },
		}
	}
}

impl From<f32> for bindings::VAGenericValue {
	fn from(f: f32) -> Self {
		Self {
			type_: bindings::VAGenericValueType::VAGenericValueTypeFloat,
			value: bindings::_VAGenericValue__bindgen_ty_1 { f },
		}
	}
}

impl From<*mut c_void> for bindings::VAGenericValue {
	fn from(p: *mut c_void) -> Self {
		Self {
			type_: bindings::VAGenericValueType::VAGenericValueTypePointer,
			value: bindings::_VAGenericValue__bindgen_ty_1 { p },
		}
	}
}

/// Helpers to build valid `VASurfaceAttrib`s.
impl bindings::VASurfaceAttrib {
	pub fn new_pixel_format(fourcc: u32) -> Self {
		Self {
			type_: bindings::VASurfaceAttribType::VASurfaceAttribPixelFormat,
			flags: bindings::VA_SURFACE_ATTRIB_SETTABLE,
			value: bindings::VAGenericValue::from(fourcc as i32),
		}
	}

	pub fn new_usage_hint(usage_hint: UsageHint) -> Self {
		Self {
			type_: bindings::VASurfaceAttribType::VASurfaceAttribUsageHint,
			flags: bindings::VA_SURFACE_ATTRIB_SETTABLE,
			value: bindings::VAGenericValue::from(usage_hint.bits() as i32),
		}
	}
}

impl<D: SurfaceMemoryDescriptor> Surface<D> {
	/// Create `Surfaces` by wrapping around a `vaCreateSurfaces` call. This is just a helper for
	/// [`Display::create_surfaces`].
	pub(crate) fn new(
		display: Display,
		rt_format: u32,
		va_fourcc: Option<u32>,
		width: u32,
		height: u32,
		usage_hint: Option<UsageHint>,
		descriptors: Vec<D>,
	) -> Result<Vec<Self>, VaError> {
		let mut surfaces = vec![];

		for mut descriptor in descriptors {
			let mut attrs = vec![];

			if let Some(usage_hint) = usage_hint {
				attrs.push(bindings::VASurfaceAttrib::new_usage_hint(usage_hint));
			}

			if let Some(fourcc) = va_fourcc {
				attrs.push(bindings::VASurfaceAttrib::new_pixel_format(fourcc));
			}

			let mut surface_id: VASurfaceID = 0;
			descriptor.create_with(attrs, |attrs| {
				// SAFETY: `display` is a valid initialized `VADisplay`, `surface_id` is writable
				// for the single surface requested, `attrs` is passed with its exact length, and
				// any pointers inside it live until `create_with` returns.
				va_check(unsafe {
					display.api().vaCreateSurfaces(
						display.handle(),
						rt_format,
						width,
						height,
						&mut surface_id,
						1,
						attrs.as_mut_ptr(),
						ffi_int(attrs.len())?,
					)
				})
			})?;
			surfaces.push(Self {
				display: display.clone(),
				id: surface_id,
				descriptor,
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

	/// Wrapper around `vaSyncSurface` that blocks until all pending operations on the render
	/// target have been completed.
	///
	/// Upon return it is safe to use the render target for a different picture.
	pub fn sync(&self) -> Result<(), VaError> {
		// SAFETY: `self.id` is a valid `VASurfaceID` belonging to `self.display`.
		va_check(unsafe { self.display.api().vaSyncSurface(self.display.handle(), self.id) })
	}

	/// Waits for `self` to complete pending operations, optionally polling `vaQuerySurfaceStatus`
	/// until `VASurfaceReady` before calling `vaSyncSurface`.
	pub(crate) fn sync_with_timeout(&self, timeout: Option<Duration>) -> Result<(), SyncError> {
		sync_surface_with_timeout(&self.display, self.id, timeout)
	}

	/// Convenience function to return a VASurfaceID vector. Useful to interface with the C API
	/// where a surface array might be needed.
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

/// Polls `vaQuerySurfaceStatus` on `surface_id` until `VASurfaceReady` within `timeout`,
/// then calls `vaSyncSurface`. When `timeout` is `None`, calls `vaSyncSurface` directly.
pub(crate) fn sync_surface_with_timeout(
	display: &Display,
	surface_id: bindings::VASurfaceID,
	timeout: Option<Duration>,
) -> Result<(), SyncError> {
	let Some(timeout) = timeout else {
		// SAFETY: `surface_id` is a valid `VASurfaceID` belonging to `display`.
		return va_check(unsafe { display.api().vaSyncSurface(display.handle(), surface_id) }).map_err(SyncError::Va);
	};

	let deadline = Instant::now() + timeout;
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
				// SAFETY: `surface_id` is a valid `VASurfaceID` belonging to `display` and
				// reported `VASurfaceReady`.
				return va_check(unsafe { display.api().vaSyncSurface(display.handle(), surface_id) })
					.map_err(SyncError::Va);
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

// No `AsMut`: the surface reads the descriptor's memory for as long as it lives,
// so nothing may replace or close it before the surface drops.
impl<D: SurfaceMemoryDescriptor> AsRef<D> for Surface<D> {
	fn as_ref(&self) -> &D {
		&self.descriptor
	}
}

impl<D: SurfaceMemoryDescriptor> Drop for Surface<D> {
	fn drop(&mut self) {
		// SAFETY: `self.id` is a valid `VASurfaceID` belonging to `self.display`, destroyed once on drop.
		unsafe {
			self.display
				.api()
				.vaDestroySurfaces(self.display.handle(), &mut self.id, 1)
		};
	}
}

#[cfg(test)]
mod test;
