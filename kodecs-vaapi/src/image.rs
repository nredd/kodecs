// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::marker::PhantomData;
use std::mem::MaybeUninit;
use std::time::Duration;

use crate::bindings;
use crate::ffi_int;
use crate::surface::{sync_surface_with_timeout, SyncError};
use crate::va_check;
use crate::Display;
use crate::Surface;
use crate::SurfaceMemoryDescriptor;
use crate::VaError;

/// A `VAImage` libva created, destroyed on drop.
struct Created {
	display: Display,
	image: bindings::VAImage,
}

impl Drop for Created {
	fn drop(&mut self) {
		// SAFETY: `self.image` is a valid `VAImage` belonging to `self.display`, destroyed once.
		unsafe {
			self.display
				.api()
				.vaDestroyImage(self.display.handle(), self.image.image_id);
		}
	}
}

/// A [`Created`] image whose buffer is mapped into our address space, unmapped
/// on drop before the image is destroyed.
struct Mapping {
	created: Created,
	data: *mut MaybeUninit<u8>,
	len: usize,
	/// Cleared once the buffer is unmapped, so drop never unmaps it twice.
	mapped: bool,
}

// SAFETY: `data` is plain client memory owned by the mapping, and the libva calls
// that release it go through `Display`, which is thread-safe. `ImageMut` exposes it
// only through `&mut self`, so Rust's borrow rules exclude data races.
unsafe impl Send for Mapping {}
// SAFETY: same as `Send` above; no mutable alias to `data` is exposed through `&self`.
unsafe impl Sync for Mapping {}

impl Mapping {
	/// Maps `created`'s buffer, destroying the image if that fails or if the
	/// returned mapping fails bounds validation.
	fn new(created: Created, display_resolution: (u32, u32)) -> Result<Self, VaError> {
		let mut addr = std::ptr::null_mut();
		// SAFETY: `created.image` is a valid `VAImage` of `created.display`, and `addr` is writable.
		va_check(unsafe {
			created
				.display
				.api()
				.vaMapBuffer(created.display.handle(), created.image.buf, &mut addr)
		})?;
		let len = usize::try_from(created.image.data_size)
			.map_err(|_| VaError::status(bindings::VA_STATUS_ERROR_INVALID_IMAGE));
		let mapping = Self {
			created,
			data: addr.cast(),
			len: len.as_ref().copied().unwrap_or(0),
			mapped: true,
		};

		// The guard unmaps and destroys the image when the driver hands back a
		// mapping we cannot use.
		let image = &mapping.created.image;
		let Ok(len) = len else {
			return Err(VaError::status(bindings::VA_STATUS_ERROR_INVALID_IMAGE));
		};
		if mapping.data.is_null()
			|| len > isize::MAX as usize
			|| !(mapping.data as usize).is_multiple_of(std::mem::align_of::<MaybeUninit<u8>>())
			|| u32::from(image.width) < display_resolution.0
			|| u32::from(image.height) < display_resolution.1
		{
			return Err(VaError::status(bindings::VA_STATUS_ERROR_INVALID_IMAGE));
		}
		Ok(mapping)
	}

	fn image(&self) -> &bindings::VAImage {
		&self.created.image
	}

	/// Unmaps the buffer, leaving the image to be destroyed on drop.
	fn unmap(&mut self) -> Result<(), VaError> {
		self.mapped = false;
		// SAFETY: the buffer was mapped in `new` and has not been unmapped since.
		va_check(unsafe {
			self.created
				.display
				.api()
				.vaUnmapBuffer(self.created.display.handle(), self.created.image.buf)
		})
	}
}

impl Drop for Mapping {
	fn drop(&mut self) {
		if self.mapped {
			// Nothing to report a failure to; the image is destroyed regardless.
			let _ = self.unmap();
		}
	}
}

/// Creates a `VAImage` in `format` at `coded_resolution`.
fn create(
	display: &Display,
	mut format: bindings::VAImageFormat,
	coded_resolution: (u32, u32),
) -> Result<Created, VaError> {
	// An all-zero byte-pattern is a valid initial value for `VAImage`.
	let mut image: bindings::VAImage = Default::default();
	// SAFETY: `display` is a valid initialized `VADisplay`, `format` and `image` are valid
	// pointers, and dimensions are checked with `ffi_int`.
	va_check(unsafe {
		display.api().vaCreateImage(
			display.handle(),
			&mut format,
			ffi_int(coded_resolution.0)?,
			ffi_int(coded_resolution.1)?,
			&mut image,
		)
	})?;
	Ok(Created {
		display: display.clone(),
		image,
	})
}

/// Pixels to write into a surface, borrowing it mutably until [`put`](Self::put)
/// copies them in.
///
/// The mapped memory returned by `vaCreateImage` + `vaMapBuffer` may be
/// uninitialized, so this type exposes it only as `&mut [MaybeUninit<u8>]` via
/// [`as_uninit_mut`](Self::as_uninit_mut) rather than `&mut [u8]`.
///
/// Dropped without `put`, the image is discarded and the surface left as it was.
///
/// An image unmaps and destroys itself only before its surface is destroyed:
///
/// ```compile_fail,E0505
/// fn destroy_first(mut surface: kodecs_vaapi::Surface<()>, format: kodecs_vaapi::VAImageFormat) {
///     let _write = kodecs_vaapi::ImageMut::create_uninitialized(&mut surface, format).unwrap();
///     drop(surface);
/// }
/// ```
///
/// ```compile_fail,E0499
/// fn alias(surface: &mut kodecs_vaapi::Surface<()>, format: kodecs_vaapi::VAImageFormat) {
///     let first = kodecs_vaapi::ImageMut::create_uninitialized(surface, format).unwrap();
///     let second = kodecs_vaapi::ImageMut::create_uninitialized(surface, format).unwrap();
///     drop((first, second));
/// }
/// ```
#[must_use = "an image is written into its surface only by `put`"]
pub struct ImageMut<'a> {
	mapping: Mapping,
	surface_id: bindings::VASurfaceID,
	/// The surface's size, which the driver may have enlarged the image past.
	size: (u32, u32),
	surface: PhantomData<&'a mut ()>,
}

impl<'a> ImageMut<'a> {
	/// Creates an image in `format` at `surface`'s size without reading the
	/// surface back first, so every byte starts unspecified.
	///
	/// Write every pixel [`put`](Self::put) should not leave unspecified: it
	/// copies the image's top-left area, the surface's size, into the surface.
	pub fn create_uninitialized<D: SurfaceMemoryDescriptor>(
		surface: &'a mut Surface<D>,
		format: bindings::VAImageFormat,
	) -> Result<Self, VaError> {
		let size = surface.size();
		let created = create(surface.display(), format, size)?;
		Ok(Self {
			mapping: Mapping::new(created, size)?,
			surface_id: surface.id(),
			size,
			surface: PhantomData,
		})
	}

	/// Get a reference to the underlying `VAImage` that describes this image.
	pub fn image(&self) -> &bindings::VAImage {
		self.mapping.image()
	}

	/// Returns the mapped image buffer as possibly uninitialized bytes.
	///
	/// Writing through this slice avoids materializing `&mut [u8]` over
	/// uninitialized driver memory.
	pub fn as_uninit_mut(&mut self) -> &mut [MaybeUninit<u8>] {
		// SAFETY: `Mapping::new` verified `data` is non-null, aligned for `MaybeUninit<u8>`,
		// and `len <= isize::MAX`. The buffer stays mapped for `len` bytes while `self` lives,
		// and `&mut self` guarantees unique access.
		unsafe { std::slice::from_raw_parts_mut(self.mapping.data, self.mapping.len) }
	}

	/// Copies the image into its surface with `vaPutImage`, returning once the
	/// surface holds it.
	pub fn put(self) -> Result<(), VaError> {
		self.put_with_timeout(None).map_err(|err| match err {
			SyncError::Va(va) => va,
			SyncError::Timeout(_) | SyncError::Skipped | SyncError::UnknownStatus(_) => {
				unreachable!("unbounded sync does not poll vaQuerySurfaceStatus")
			}
		})
	}

	/// Copies the image into its surface with `vaPutImage`, waiting for the
	/// upload to finish using `sync_timeout` when provided.
	pub(crate) fn put_with_timeout(mut self, sync_timeout: Option<Duration>) -> Result<(), SyncError> {
		// libva requires the buffer unmapped before the driver reads it.
		self.mapping.unmap()?;
		let display = &self.mapping.created.display;
		let (width, height) = self.size;
		// SAFETY: `display` is valid, `self.surface_id` is a surface borrowed by `self`,
		// and `image_id` is a valid, unmapped `VAImage` at least `(width, height)` in size.
		va_check(unsafe {
			display.api().vaPutImage(
				display.handle(),
				self.surface_id,
				self.mapping.image().image_id,
				0,
				0,
				width,
				height,
				0,
				0,
				width,
				height,
			)
		})?;
		// The copy may still be in flight, and the borrow ends with `self`, so
		// nothing after would know to wait for it.
		sync_surface_with_timeout(display, self.surface_id, sync_timeout)
	}
}

// The mapping that unmaps and destroys the image carries no lifetime, so this empty
// drop is what makes the drop checker hold the surface borrowed until it has run: libva
// destroys an image only while its surface lives.
impl Drop for ImageMut<'_> {
	fn drop(&mut self) {}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn images_can_cross_threads() {
		fn assert_send_sync<T: Send + Sync>() {}
		assert_send_sync::<ImageMut<'static>>();
	}
}
