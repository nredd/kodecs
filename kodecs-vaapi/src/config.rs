// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use tracing::error;

use crate::bindings;
use crate::display::Display;
use crate::ffi_int;
use crate::va_check;
use crate::va_err;
use crate::VaError;

/// Upper bound on element counts accepted from driver query APIs.
pub(crate) const MAX_QUERY_COUNT: usize = 4096;

/// A configuration for a given [`Display`].
pub struct Config {
	display: Display,
	id: bindings::VAConfigID,
}

impl Config {
	/// Creates a Config by wrapping around the `vaCreateConfig` call. This is just a helper for
	/// [`Display::create_config`].
	pub(crate) fn new(
		display: Display,
		mut attrs: Vec<bindings::VAConfigAttrib>,
		profile: bindings::VAProfile::Type,
		entrypoint: bindings::VAEntrypoint::Type,
	) -> Result<Self, VaError> {
		let mut config_id = 0u32;
		let attrs_ptr = if attrs.is_empty() {
			std::ptr::null_mut()
		} else {
			attrs.as_mut_ptr()
		};

		// SAFETY: `display` is a valid initialized `VADisplay`, `attrs_ptr` is either null
		// (when `attrs` is empty) or valid for `attrs.len()` initialized entries, and
		// `config_id` is writable.
		va_check(unsafe {
			display.api().vaCreateConfig(
				display.handle(),
				profile,
				entrypoint,
				attrs_ptr,
				ffi_int(attrs.len())?,
				&mut config_id,
			)
		})?;

		Ok(Self { display, id: config_id })
	}

	/// Returns the ID of this config.
	pub(crate) fn id(&self) -> bindings::VAConfigID {
		self.id
	}

	/// Queries surface attributes for this config using a bounded, zero-initialized buffer.
	fn query_surface_attributes(&mut self) -> Result<Vec<bindings::VASurfaceAttrib>, VaError> {
		let mut attrs_len: std::os::raw::c_uint = 0;
		// SAFETY: `self` represents a valid `VAConfig`; passing NULL requests the count.
		va_check(unsafe {
			self.display.api().vaQuerySurfaceAttributes(
				self.display.handle(),
				self.id,
				std::ptr::null_mut(),
				&mut attrs_len,
			)
		})?;

		let capacity = usize::try_from(attrs_len)
			.ok()
			.filter(|&cap| cap <= MAX_QUERY_COUNT)
			.ok_or_else(|| VaError::status(va_err::OPERATION_FAILED))?;
		if capacity == 0 {
			return Ok(Vec::new());
		}

		let mut attrs = Vec::new();
		attrs
			.try_reserve_exact(capacity)
			.map_err(|_| VaError::status(va_err::ALLOCATION_FAILED))?;
		attrs.resize(capacity, bindings::VASurfaceAttrib::default());

		let mut len: std::os::raw::c_uint = attrs_len;
		// SAFETY: `attrs` holds `capacity` initialized elements (`attrs_len`) and `len` is
		// initialized to `attrs_len`.
		va_check(unsafe {
			self.display
				.api()
				.vaQuerySurfaceAttributes(self.display.handle(), self.id, attrs.as_mut_ptr(), &mut len)
		})?;
		let len = usize::try_from(len)
			.ok()
			.filter(|&len| len <= capacity)
			.ok_or_else(|| VaError::status(va_err::OPERATION_FAILED))?;
		attrs.truncate(len);
		Ok(attrs)
	}

	/// Queries integer surface attributes of type `attr_type`.
	pub(crate) fn query_surface_attributes_by_type(
		&mut self,
		attr_type: bindings::VASurfaceAttribType::Type,
	) -> Result<Vec<i32>, VaError> {
		let surface_attributes = self.query_surface_attributes()?;
		Ok(surface_attributes
			.into_iter()
			.filter(|attr| attr.type_ == attr_type)
			.filter_map(|attr| match attr.value.type_ {
				// SAFETY: `type_` identifies the active union field as `i`.
				bindings::VAGenericValueType::VAGenericValueTypeInteger => Some(unsafe { attr.value.value.i }),
				_ => None,
			})
			.collect())
	}
}

impl Drop for Config {
	fn drop(&mut self) {
		// SAFETY: `self.id` is a valid `VAConfigID` of `self.display`, destroyed once on drop.
		let status = va_check(unsafe { self.display.api().vaDestroyConfig(self.display.handle(), self.id) });

		if let Err(e) = status {
			error!("vaDestroyConfig failed: {e}");
		}
	}
}
