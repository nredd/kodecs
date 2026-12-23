// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::borrow::Borrow;
use std::marker::PhantomData;
use std::rc::Rc;
use std::time::Duration;

use crate::buffer::Buffer;
use crate::context::Context;
use crate::ffi_int;
use crate::surface::{Surface, SyncError};
use crate::va_check;
use crate::SurfaceMemoryDescriptor;
use crate::VaError;

// Use the sealed trait pattern to make sure that new states are not created in caller code. More
// information about the sealed trait pattern can be found at
// <https://rust-lang.github.io/api-guidelines/future-proofing.html#sealed-traits-protect-against-downstream-implementations-c-sealed>
mod private {
	pub trait Sealed {}
}

/// A `Picture` will only have valid YUV data after a sequence of operations are performed in a
/// particular order. This order corresponds to the following VA-API calls: `vaBeginPicture`,
/// `vaRenderPicture`, `vaEndPicture` and `vaSyncSurface`. This trait enforces this ordering by
/// implementing the Typestate pattern to constrain what operations are available in what particular
/// states.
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

/// Represents a `Picture` after `vaSyncSurface` has been called on the underlying surface.
pub enum PictureSync {}
impl PictureState for PictureSync {}
impl private::Sealed for PictureSync {}

/// Inner type for [`Picture`], that is, the part that exists in all states.
struct PictureInner<T> {
	/// A context associated with this picture.
	context: Rc<Context>,
	/// Contains the buffers used to encode the picture.
	buffers: Vec<Buffer>,
	/// Contains the picture's surface.
	surface: Rc<T>,
}

/// A `Surface` that is being rendered into.
pub struct Picture<S: PictureState, T> {
	inner: Box<PictureInner<T>>,
	phantom: std::marker::PhantomData<S>,
}

impl<T> Picture<PictureNew, T> {
	/// Creates a new Picture. `surface` is the underlying surface that libva will render to.
	pub fn new<D: SurfaceMemoryDescriptor>(context: Rc<Context>, surface: T) -> Self
	where
		T: Borrow<Surface<D>>,
	{
		Self {
			inner: Box::new(PictureInner {
				context,
				buffers: Default::default(),
				surface: Rc::new(surface),
			}),

			phantom: PhantomData,
		}
	}

	/// Add `buffer` to the picture.
	pub fn add_buffer(&mut self, buffer: Buffer) {
		self.inner.buffers.push(buffer);
	}

	/// Wrapper around `vaBeginPicture`.
	pub fn begin<D: SurfaceMemoryDescriptor>(self) -> Result<Picture<PictureBegin, T>, VaError>
	where
		T: Borrow<Surface<D>>,
	{
		// SAFETY: `self.inner.context` is a valid `VAContext` of its display and
		// `self.inner.surface` is a valid `VASurface` on the same display.
		let res = va_check(unsafe {
			self.inner.context.display().api().vaBeginPicture(
				self.inner.context.display().handle(),
				self.inner.context.id(),
				self.surface().id(),
			)
		});

		res.map(|()| Picture {
			inner: self.inner,
			phantom: PhantomData,
		})
	}
}

impl<T> Picture<PictureBegin, T> {
	/// Wrapper around `vaRenderPicture`.
	///
	/// On failure, returns the error along with `self` so the caller can attempt a
	/// best-effort `vaEndPicture` before tearing down the context.
	pub fn render(self) -> Result<Picture<PictureRender, T>, (VaError, Self)> {
		let mut ids = Buffer::as_id_vec(&self.inner.buffers);
		let count = match ffi_int(ids.len()) {
			Ok(count) => count,
			Err(err) => return Err((err, self)),
		};
		// SAFETY: `self.inner.context` is a valid `VAContext`, and `ids` is passed with its
		// exact length converted via `ffi_int`.
		let res = va_check(unsafe {
			self.inner.context.display().api().vaRenderPicture(
				self.inner.context.display().handle(),
				self.inner.context.id(),
				ids.as_mut_ptr(),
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
		let _ = unsafe {
			self.inner
				.context
				.display()
				.api()
				.vaEndPicture(self.inner.context.display().handle(), self.inner.context.id())
		};
	}
}

impl<T> Picture<PictureRender, T> {
	/// Wrapper around `vaEndPicture`.
	pub fn end(self) -> Result<Picture<PictureEnd, T>, VaError> {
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

impl<T> Picture<PictureEnd, T> {
	/// Syncs the picture with an optional timeout, ensuring that all pending operations
	/// are complete when this call returns.
	pub(crate) fn sync_with_timeout<D: SurfaceMemoryDescriptor>(
		self,
		timeout: Option<Duration>,
	) -> Result<Picture<PictureSync, T>, (SyncError, Self)>
	where
		T: Borrow<Surface<D>>,
	{
		match self.surface().sync_with_timeout(timeout) {
			Ok(()) => Ok(Picture {
				inner: self.inner,
				phantom: PhantomData,
			}),
			Err(e) => Err((e, self)),
		}
	}
}

impl<S: PictureState, T> Picture<S, T> {
	/// Returns a reference to the underlying `Surface`.
	pub fn surface<D: SurfaceMemoryDescriptor>(&self) -> &Surface<D>
	where
		T: Borrow<Surface<D>>,
	{
		self.as_ref().borrow()
	}
}

impl<S: PictureState, T> AsRef<T> for Picture<S, T> {
	fn as_ref(&self) -> &T {
		(*self.inner.surface).borrow()
	}
}
