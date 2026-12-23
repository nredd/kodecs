// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Wrappers and helpers around H.264 encode `VABuffer`s.

#![expect(
	clippy::too_many_arguments,
	reason = "each constructor takes one argument per field of the libva struct it fills"
)]

macro_rules! va_bitfield_wrapper {
	(
		$(#[$meta:meta])*
		pub struct $name:ident($outer:ident, $field:ident: $inner:ident $(, trailing: $trailing:expr)? $(, padding: $pad:ident)?);
		$(#[$new_meta:meta])*
		fields: [$($arg:ident: $ty:ty),* $(,)?]
	) => {
		$(#[$meta])*
		pub struct $name(bindings::$outer);

		impl $name {
			$(#[$new_meta])*
			pub fn new($($arg: $ty),*) -> Self {
				let _bitfield_1 = bindings::$inner::new_bitfield_1(
					$($arg,)*
					$($trailing,)?
				);
				Self(bindings::$outer {
					$field: bindings::$inner {
						_bitfield_align_1: Default::default(),
						_bitfield_1,
						$($pad: Default::default(),)?
					},
				})
			}
		}
	};
}

mod enc_misc;
mod h264;

pub use enc_misc::*;
pub use h264::*;

use std::rc::Rc;

use tracing::error;

use crate::bindings;
use crate::ffi_int;
use crate::va_check;
use crate::Context;
use crate::VaError;

/// Maximum number of `VACodedBufferSegment` nodes traversed when mapping a coded buffer.
/// Bounds cyclic or runaway driver-returned linked lists.
pub(crate) const MAX_CODED_SEGMENTS: usize = 1024;

/// Wrapper type representing a buffer created with `vaCreateBuffer`.
pub struct Buffer {
	context: Rc<Context>,
	id: bindings::VABufferID,
}

impl Buffer {
	/// Creates a new buffer by wrapping a `vaCreateBuffer` call. This is just a helper for
	/// [`Context::create_buffer`].
	pub(crate) fn new(context: Rc<Context>, mut type_: BufferType) -> Result<Self, VaError> {
		let mut buffer_id = 0;
		let kind = type_.inner();

		// Each parameter struct is borrowed once, so the pointer libva reads comes from the
		// last borrow taken.
		let (ptr, size, nb_elements): (*mut std::ffi::c_void, usize, usize) = match &mut type_ {
			BufferType::EncSequenceParameter(EncSequenceParameter::H264(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncPictureParameter(EncPictureParameter::H264(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncSliceParameter(EncSliceParameter::H264(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncCodedBuffer(size) => (std::ptr::null_mut(), *size, 1),
			BufferType::EncMiscParameter(EncMiscParameter::FrameRate(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncMiscParameter(EncMiscParameter::RateControl(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncMiscParameter(EncMiscParameter::Hrd(wrapper)) => one(wrapper.inner_mut()),
			BufferType::EncPackedHeaderParameter(wrapper) => one(wrapper.inner_mut()),
			BufferType::EncPackedHeaderData(data) => (data.as_mut_ptr().cast(), data.len(), 1),
		};

		let display = context.display();
		// SAFETY: `context` is a valid `VAContext` of `display`, and `ptr` is null (for a
		// coded buffer, which libva allocates) or `nb_elements` elements of `size` bytes owned
		// by `type_`, which outlives the call. libva copies them before returning.
		va_check(unsafe {
			display.api().vaCreateBuffer(
				display.handle(),
				context.id(),
				kind,
				ffi_int(size)?,
				ffi_int(nb_elements)?,
				ptr,
				&mut buffer_id,
			)
		})?;

		Ok(Self { context, id: buffer_id })
	}

	/// Convenience function to return a `VABufferID` vector from a slice of `Buffer`s in order to
	/// easily interface with the C API where a buffer array might be needed.
	pub fn as_id_vec(buffers: &[Self]) -> Vec<bindings::VABufferID> {
		buffers.iter().map(|buffer| buffer.id).collect()
	}
}

impl Drop for Buffer {
	fn drop(&mut self) {
		// SAFETY: `self.id` is a valid buffer created with `vaCreateBuffer` on `self.context`'s
		// display, destroyed once on drop.
		let status = va_check(unsafe {
			self.context
				.display()
				.api()
				.vaDestroyBuffer(self.context.display().handle(), self.id)
		});

		if let Err(e) = status {
			error!("vaDestroyBuffer failed: {e}");
		}
	}
}

/// Returns one parameter struct as the pointer, size, and element count `vaCreateBuffer` takes.
fn one<T>(params: &mut T) -> (*mut std::ffi::c_void, usize, usize) {
	(std::ptr::from_mut(params).cast(), std::mem::size_of::<T>(), 1)
}

/// Abstraction over H.264 encode `VABufferType`s.
#[expect(clippy::enum_variant_names, reason = "variants mirror libva VAEnc*BufferType names")]
pub enum BufferType {
	/// Abstraction over `VAEncSequenceParameterBufferType`.
	EncSequenceParameter(EncSequenceParameter),
	/// Abstraction over `VAEncPictureParameterBufferType`.
	EncPictureParameter(EncPictureParameter),
	/// Abstraction over `VAEncSliceParameterBufferType`.
	EncSliceParameter(EncSliceParameter),
	/// Abstraction over `VAEncCodedBufferType`.
	EncCodedBuffer(usize),
	/// Abstraction over `VAEncMiscParameterBuffer`.
	EncMiscParameter(EncMiscParameter),
	/// Abstraction over `VAEncPackedHeaderParameterBufferType`.
	EncPackedHeaderParameter(EncPackedHeaderParameter),
	/// Abstraction over `VAEncPackedHeaderDataBufferType`.
	EncPackedHeaderData(Vec<u8>),
}

impl BufferType {
	/// Returns the inner FFI buffer type.
	pub(crate) fn inner(&self) -> bindings::VABufferType::Type {
		match self {
			BufferType::EncSequenceParameter(_) => bindings::VABufferType::VAEncSequenceParameterBufferType,
			BufferType::EncPictureParameter(_) => bindings::VABufferType::VAEncPictureParameterBufferType,
			BufferType::EncSliceParameter(_) => bindings::VABufferType::VAEncSliceParameterBufferType,
			BufferType::EncCodedBuffer(_) => bindings::VABufferType::VAEncCodedBufferType,
			BufferType::EncMiscParameter(_) => bindings::VABufferType::VAEncMiscParameterBufferType,
			BufferType::EncPackedHeaderParameter(_) => bindings::VABufferType::VAEncPackedHeaderParameterBufferType,
			BufferType::EncPackedHeaderData(_) => bindings::VABufferType::VAEncPackedHeaderDataBufferType,
		}
	}
}

/// Abstraction over the `EncSequenceParameter` types we support.
pub enum EncSequenceParameter {
	/// Abstraction over `VAEncSequenceParameterBufferH264`.
	H264(h264::EncSequenceParameterBufferH264),
}

/// Abstraction over the `EncPictureParameter` types we support.
pub enum EncPictureParameter {
	/// Abstraction over `VAEncPictureParameterBufferH264`.
	H264(h264::EncPictureParameterBufferH264),
}

/// Abstraction over the `EncSliceParameter` types we support.
pub enum EncSliceParameter {
	/// Abstraction over `VAEncSliceParameterBufferH264`.
	H264(h264::EncSliceParameterBufferH264),
}

/// Wrapper type representing a buffer created with `vaCreateBuffer` with `VAEncCodedBufferType`.
pub struct EncCodedBuffer {
	buffer: Buffer,
	size: usize,
}

impl EncCodedBuffer {
	pub(crate) fn new(context: Rc<Context>, size: usize) -> Result<Self, VaError> {
		Ok(Self {
			buffer: Buffer::new(context, BufferType::EncCodedBuffer(size))?,
			size,
		})
	}

	/// Convenience function to return buffer's `VABufferID`.
	pub fn id(&self) -> bindings::VABufferID {
		self.buffer.id
	}

	/// Allocated byte capacity of this coded buffer.
	pub fn capacity(&self) -> usize {
		self.size
	}
}

/// One segment of a mapped coded buffer, borrowed from its [`MappedCodedBuffer`].
pub struct MappedCodedSegment<'s> {
	pub status: u32,
	pub buf: &'s [u8],
}

/// A `VAEncCodedBufferType` buffer mapped into our address space, unmapped on drop.
///
/// Borrows its buffer exclusively, so the buffer cannot be mapped twice at once, and lends
/// segments only for as long as it is borrowed itself, so none outlives the unmap.
pub struct MappedCodedBuffer<'p> {
	/// Each segment's status and bytes, valid while the buffer stays mapped.
	segments: Vec<(u32, *const u8, usize)>,
	buffer: &'p mut EncCodedBuffer,
}

impl<'p> MappedCodedBuffer<'p> {
	/// Maps a `VAEncCodedBufferType` buffer, validating segment count, alignment,
	/// pointer validity, and total byte count against `buffer.capacity()`.
	pub fn new(buffer: &'p mut EncCodedBuffer) -> Result<Self, VaError> {
		Self::new_with_limit(buffer, buffer.capacity())
	}

	/// Maps a `VAEncCodedBufferType` buffer, capping total bytes at `max_bytes`.
	pub(crate) fn new_with_limit(buffer: &'p mut EncCodedBuffer, max_bytes: usize) -> Result<Self, VaError> {
		let mut addr = std::ptr::null_mut();
		let display = buffer.buffer.context.display();
		// SAFETY: `buffer` is a valid coded buffer of `display`, and the exclusive borrow
		// means no other mapping of it is live.
		va_check(unsafe { display.api().vaMapBuffer(display.handle(), buffer.id(), &mut addr) })?;
		// From here on, drop unmaps the buffer, an early return included.
		let mut mapped = Self {
			segments: Vec::new(),
			buffer,
		};

		let mut total_bytes: usize = 0;
		let mut count: usize = 0;
		while !addr.is_null() {
			if count >= MAX_CODED_SEGMENTS {
				return Err(VaError::status(bindings::VA_STATUS_ERROR_INVALID_BUFFER));
			}
			if !(addr as usize).is_multiple_of(std::mem::align_of::<bindings::VACodedBufferSegment>()) {
				return Err(VaError::status(bindings::VA_STATUS_ERROR_INVALID_BUFFER));
			}
			// SAFETY: `addr` is non-null, properly aligned for `VACodedBufferSegment`, and
			// libva guarantees mapped segment headers remain valid until `vaUnmapBuffer`.
			let segment: &bindings::VACodedBufferSegment = unsafe { &*addr.cast::<bindings::VACodedBufferSegment>() };

			let size =
				usize::try_from(segment.size).map_err(|_| VaError::status(bindings::VA_STATUS_ERROR_INVALID_BUFFER))?;
			if size > isize::MAX as usize || (size != 0 && segment.buf.is_null()) {
				return Err(VaError::status(bindings::VA_STATUS_ERROR_INVALID_BUFFER));
			}
			total_bytes = total_bytes
				.checked_add(size)
				.filter(|&sum| sum <= max_bytes)
				.ok_or_else(|| VaError::status(bindings::VA_STATUS_ERROR_INVALID_BUFFER))?;
			mapped
				.segments
				.push((segment.status, segment.buf.cast_const().cast(), size));

			addr = segment.next;
			count += 1;
		}

		Ok(mapped)
	}

	/// Returns the iterator over segments.
	pub fn iter(&self) -> impl Iterator<Item = MappedCodedSegment<'_>> {
		self.segments.iter().map(|&(status, data, size)| MappedCodedSegment {
			status,
			buf: match size {
				0 => &[],
				// SAFETY: `new_with_limit` verified `data` is non-null and `size <= isize::MAX`,
				// libva keeps the segment mapped until `self` drops, and the slice borrows `self`.
				_ => unsafe { std::slice::from_raw_parts(data, size) },
			},
		})
	}
}

impl Drop for MappedCodedBuffer<'_> {
	fn drop(&mut self) {
		let display = self.buffer.buffer.context.display();
		// SAFETY: `new_with_limit` mapped the buffer, and no segment borrowed from `self` outlives it.
		let status = va_check(unsafe { display.api().vaUnmapBuffer(display.handle(), self.buffer.id()) });

		if let Err(e) = status {
			error!("vaUnmapBuffer failed: {e}");
		}
	}
}

/// Abstraction over the `EncMiscParameterBuffer` types we support.
pub enum EncMiscParameter {
	/// Wrapper over `VAEncMiscParameterBuffer` with `VAEncMiscParameterFrameRate`.
	FrameRate(EncMiscParameterFrameRate),
	/// Wrapper over `VAEncMiscParameterBuffer` with `VAEncMiscParameterRateControl`.
	RateControl(EncMiscParameterRateControl),
	/// Wrapper over `VAEncMiscParameterBuffer` with `VAEncMiscParameterHRD`.
	Hrd(EncMiscParameterHRD),
}

/// Abstraction over the `VAEncPackedHeaderType` enum values we support.
#[repr(u32)]
pub enum EncPackedHeaderType {
	/// Sequence header (SPS).
	Sequence = bindings::VAEncPackedHeaderType::VAEncPackedHeaderSequence,
	/// Picture header (PPS).
	Picture = bindings::VAEncPackedHeaderType::VAEncPackedHeaderPicture,
	/// Slice header.
	Slice = bindings::VAEncPackedHeaderType::VAEncPackedHeaderSlice,
}

/// Abstraction over `EncPackedHeaderParameterBuffer` types we support.
pub struct EncPackedHeaderParameter(Box<bindings::VAEncPackedHeaderParameterBuffer>);

impl EncPackedHeaderParameter {
	/// Creates a new `EncPackedHeaderParameter` from the given `VAEncPackedHeaderParameterBuffer`.
	pub fn new(type_: EncPackedHeaderType, length_in_bits: u32, has_emulation: bool) -> Self {
		Self(Box::new(bindings::VAEncPackedHeaderParameterBuffer {
			type_: type_ as _,
			bit_length: length_in_bits,
			has_emulation_bytes: has_emulation as u8,
			..Default::default()
		}))
	}

	/// Returns a mutable reference to the inner `VAEncPackedHeaderParameterBuffer`.
	pub fn inner_mut(&mut self) -> &mut bindings::VAEncPackedHeaderParameterBuffer {
		&mut self.0
	}
}

#[cfg(test)]
mod test;
