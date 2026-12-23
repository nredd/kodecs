// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::rc::Rc;

use tracing::error;

use crate::bindings;
use crate::buffer::Buffer;
use crate::buffer::BufferType;
use crate::display::Display;
use crate::ffi_int;
use crate::va_check;
use crate::Config;
use crate::EncCodedBuffer;
use crate::Surface;
use crate::VaError;

/// A VA context for a particular [`Display`].
pub struct Context {
	display: Display,
	id: bindings::VAContextID,
}

impl Context {
	/// Creates a Context by wrapping around a `vaCreateContext` call. This is just a helper for
	/// [`Display::create_context`].
	pub(crate) fn new(
		display: Display,
		config: &Config,
		coded_width: u32,
		coded_height: u32,
		surfaces: Option<&[Surface]>,
		progressive: bool,
	) -> Result<Rc<Self>, VaError> {
		let mut context_id = 0;
		let flags = if progressive {
			bindings::VA_PROGRESSIVE as i32
		} else {
			0
		};

		let mut render_targets = match surfaces {
			Some(surfaces) => Surface::as_id_vec(surfaces),
			None => Vec::new(),
		};
		let targets_ptr = if render_targets.is_empty() {
			std::ptr::null_mut()
		} else {
			render_targets.as_mut_ptr()
		};

		// SAFETY: `display` is a valid initialized `VADisplay`, `config` is a valid `VAConfig`
		// of `display`, `targets_ptr` is null when `render_targets` is empty (valid when
		// `num_render_targets == 0`) or valid for `render_targets.len()` IDs, and `context_id`
		// is writable.
		va_check(unsafe {
			display.api().vaCreateContext(
				display.handle(),
				config.id(),
				ffi_int(coded_width)?,
				ffi_int(coded_height)?,
				flags,
				targets_ptr,
				ffi_int(render_targets.len())?,
				&mut context_id,
			)
		})?;

		Ok(Rc::new(Self {
			display,
			id: context_id,
		}))
	}

	/// Returns a shared reference to the [`Display`] used by this context.
	pub fn display(&self) -> &Display {
		&self.display
	}

	/// Returns the ID of this context.
	pub(crate) fn id(&self) -> bindings::VAContextID {
		self.id
	}

	/// Create a new buffer of type `type_`.
	pub fn create_buffer(self: &Rc<Self>, type_: BufferType) -> Result<Buffer, VaError> {
		Buffer::new(Rc::clone(self), type_)
	}

	/// Create a new coded bitstream buffer of `size` bytes.
	pub fn create_enc_coded(self: &Rc<Self>, size: usize) -> Result<EncCodedBuffer, VaError> {
		EncCodedBuffer::new(Rc::clone(self), size)
	}
}

impl Drop for Context {
	fn drop(&mut self) {
		// SAFETY: `self.id` is a valid `VAContextID` of `self.display`, destroyed once on drop.
		let status = va_check(unsafe { self.display.api().vaDestroyContext(self.display.handle(), self.id) });

		if let Err(e) = status {
			error!("vaDestroyContext failed: {e}");
		}
	}
}
