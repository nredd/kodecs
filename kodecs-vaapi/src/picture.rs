// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Duration;

use tracing::error;

use crate::buffer::Buffer;
use crate::context::Context;
use crate::ffi_int;
use crate::surface::{sync_surface, sync_surface_with_timeout, Surface, SyncError};
use crate::va_check;
use crate::VaError;

mod private {
	pub trait Sealed {}
}

/// Typestate marker enforcing `vaBeginPicture` -> `vaRenderPicture` -> `vaEndPicture` -> sync.
pub trait PictureState: private::Sealed {}

/// Represents a `Picture` that has just been created.
pub enum PictureNew {}
impl PictureState for PictureNew {}
impl private::Sealed for PictureNew {}

/// Represents a `Picture` after `vaBeginPicture` has been called.
pub enum PictureBegin {}
impl PictureState for PictureBegin {}
impl private::Sealed for PictureBegin {}

/// Represents a `Picture` after `vaRenderPicture` has been called.
pub enum PictureRender {}
impl PictureState for PictureRender {}
impl private::Sealed for PictureRender {}

/// Represents a `Picture` after `vaEndPicture` has been called.
pub enum PictureEnd {}
impl PictureState for PictureEnd {}
impl private::Sealed for PictureEnd {}

/// Represents a `Picture` after surface sync has completed.
pub enum PictureSync {}
impl PictureState for PictureSync {}
impl private::Sealed for PictureSync {}

struct PictureInner<'a> {
	context: Rc<Context>,
	buffers: Vec<Buffer>,
	surface: &'a Surface,
}

/// A [`Surface`] being encoded in typestate order.
pub struct Picture<'a, S: PictureState> {
	inner: Box<PictureInner<'a>>,
	phantom: PhantomData<S>,
}

impl<'a> Picture<'a, PictureNew> {
	/// Creates a new picture targeting `surface`.
	pub fn new(context: Rc<Context>, surface: &'a Surface) -> Self {
		Self {
			inner: Box::new(PictureInner {
				context,
				buffers: Vec::new(),
				surface,
			}),
			phantom: PhantomData,
		}
	}

	/// Adds `buffer` to the picture.
	pub fn add_buffer(&mut self, buffer: Buffer) {
		self.inner.buffers.push(buffer);
	}

	/// Wrapper around `vaBeginPicture`.
	pub fn begin(self) -> Result<Picture<'a, PictureBegin>, VaError> {
		// SAFETY: `self.inner.context` is a valid `VAContext` of its display and
		// `self.inner.surface` is a valid `VASurface` on the same display.
		let res = va_check(unsafe {
			self.inner.context.display().api().vaBeginPicture(
				self.inner.context.display().handle(),
				self.inner.context.id(),
				self.inner.surface.id(),
			)
		});

		res.map(|()| Picture {
			inner: self.inner,
			phantom: PhantomData,
		})
	}
}

impl<'a> Picture<'a, PictureBegin> {
	/// Wrapper around `vaRenderPicture`.
	///
	/// On failure, returns the error along with `self` so the caller can attempt a
	/// best-effort `vaEndPicture` before tearing down the context.
	pub fn render(self) -> Result<Picture<'a, PictureRender>, (VaError, Self)> {
		let mut ids = Buffer::as_id_vec(&self.inner.buffers);
		let count = match ffi_int(ids.len()) {
			Ok(count) => count,
			Err(err) => return Err((err, self)),
		};
		let ids_ptr = if ids.is_empty() {
			std::ptr::null_mut()
		} else {
			ids.as_mut_ptr()
		};
		// SAFETY: `self.inner.context` is a valid `VAContext`, and `ids_ptr` is null when
		// `count == 0` or valid for `count` IDs.
		let res = va_check(unsafe {
			self.inner.context.display().api().vaRenderPicture(
				self.inner.context.display().handle(),
				self.inner.context.id(),
				ids_ptr,
				count,
			)
		});
		match res {
			Ok(()) => Ok(Picture {
				inner: self.inner,
				phantom: PhantomData,
			}),
			Err(err) => Err((err, self)),
		}
	}

	/// Performs a best-effort `vaEndPicture` after `vaRenderPicture` failed so a
	/// subsequent `vaDestroyContext` does not tear down an in-flight picture.
	pub(crate) fn abort_end(self) {
		// SAFETY: `self.inner.context` is a valid `VAContext` with a picture begun.
		let status = va_check(unsafe {
			self.inner
				.context
				.display()
				.api()
				.vaEndPicture(self.inner.context.display().handle(), self.inner.context.id())
		});
		if let Err(e) = status {
			error!("best-effort vaEndPicture after render failure failed: {e}");
		}
	}
}

impl<'a> Picture<'a, PictureRender> {
	/// Wrapper around `vaEndPicture`.
	pub fn end(self) -> Result<Picture<'a, PictureEnd>, VaError> {
		// SAFETY: `self.inner.context` is a valid `VAContext` with a picture begun and rendered.
		va_check(unsafe {
			self.inner
				.context
				.display()
				.api()
				.vaEndPicture(self.inner.context.display().handle(), self.inner.context.id())
		})
		.map(|()| Picture {
			inner: self.inner,
			phantom: PhantomData,
		})
	}
}

impl<'a> Picture<'a, PictureEnd> {
	/// Syncs the picture with an optional timeout, ensuring all pending operations
	/// are complete when this call returns.
	pub(crate) fn sync_with_timeout(
		self,
		timeout: Option<Duration>,
	) -> Result<Picture<'a, PictureSync>, (SyncError, Self)> {
		let display = self.inner.surface.display();
		let id = self.inner.surface.id();
		let result = match timeout {
			None => sync_surface(display, id).map_err(SyncError::Va),
			Some(timeout) => sync_surface_with_timeout(display, id, timeout),
		};
		match result {
			Ok(()) => Ok(Picture {
				inner: self.inner,
				phantom: PhantomData,
			}),
			Err(e) => Err((e, self)),
		}
	}
}
