// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use thiserror::Error;
use tracing::error;

use crate::bindings;
use crate::display::Display;
use crate::ffi_int;
use crate::generic_value::GenericValue;
use crate::va_check;
use crate::GenericValueError;
use crate::VaError;

/// A configuration for a given [`Display`].
pub struct Config {
	display: Display,
	id: bindings::VAConfigID,
}

#[derive(Debug, Error)]
pub enum QuerySurfaceAttributesError {
	#[error("error while calling vaQuerySurfaceAttributes: {0}")]
	VaError(#[from] VaError),
	#[error("error while converting attribute: {0}")]
	GenericValueError(#[from] GenericValueError),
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

		// SAFETY: `display` is a valid initialized `VADisplay`, `attrs` is initialized and
		// passed with its exact length via `ffi_int`, and `config_id` is writable.
		va_check(unsafe {
			display.api().vaCreateConfig(
				display.handle(),
				profile,
				entrypoint,
				attrs.as_mut_ptr(),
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

	// Queries surface attributes for this config.
	//
	// This function queries for all supported attributes for this configuration. In particular, if
	// the underlying hardware supports the creation of VA surfaces in various formats, then this
	// function will enumerate all pixel formats that are supported.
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

		let capacity =
			usize::try_from(attrs_len).map_err(|_| VaError::status(bindings::VA_STATUS_ERROR_OPERATION_FAILED))?;
		let mut attrs = Vec::with_capacity(capacity);
		let mut len: std::os::raw::c_uint = attrs_len;
		// SAFETY: `attrs` has capacity for `attrs_len` elements and `len` is initialized to `attrs_len`.
		va_check(unsafe {
			self.display
				.api()
				.vaQuerySurfaceAttributes(self.display.handle(), self.id, attrs.as_mut_ptr(), &mut len)
		})?;
		let len = usize::try_from(len)
			.ok()
			.filter(|&len| len <= capacity)
			.ok_or_else(|| VaError::status(bindings::VA_STATUS_ERROR_OPERATION_FAILED))?;

		// SAFETY: `vaQuerySurfaceAttributes` succeeded and wrote `len <= capacity` initialized entries.
		unsafe {
			attrs.set_len(len);
		}

		Ok(attrs)
	}

	/// Query the surface attributes of type `attr_type`. The attribute may or may not be defined by
	/// the driver.
	pub fn query_surface_attributes_by_type(
		&mut self,
		attr_type: bindings::VASurfaceAttribType::Type,
	) -> Result<Vec<GenericValue>, QuerySurfaceAttributesError> {
		let surface_attributes = self.query_surface_attributes()?;

		surface_attributes
			.into_iter()
			.filter(|attr| attr.type_ == attr_type)
			.map(|attr| GenericValue::try_from(attr.value).map_err(QuerySurfaceAttributesError::GenericValueError))
			.collect()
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
