// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::raw::c_int;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use thiserror::Error;

use crate::api::VaApi;
use crate::bindings;
use crate::config::{Config, MAX_QUERY_COUNT};
use crate::context::Context;
use crate::ffi_int;
use crate::surface::Surface;
use crate::va_check;
use crate::va_err;
use crate::LoadError;
use crate::UsageHint;
use crate::VaError;

/// Iterates over existing DRM devices.
///
/// DRM devices can be passed to [`Display::open_drm_display`] in order to create a `Display` on
/// that device.
pub struct DrmDeviceIterator {
	cur_idx: usize,
}

const DRM_NODE_DEFAULT_PREFIX: &str = "/dev/dri/renderD";
const DRM_NUM_NODES: usize = 64;
const DRM_RENDER_NODE_START: usize = 128;

impl Default for DrmDeviceIterator {
	fn default() -> Self {
		Self {
			cur_idx: DRM_RENDER_NODE_START,
		}
	}
}

impl Iterator for DrmDeviceIterator {
	type Item = PathBuf;

	fn next(&mut self) -> Option<Self::Item> {
		// Skips a missing node rather than stopping at it: numbering follows the
		// order devices probed in, and a device that has been unbound leaves a gap.
		while self.cur_idx < DRM_RENDER_NODE_START + DRM_NUM_NODES {
			let path = PathBuf::from(format!("{}{}", DRM_NODE_DEFAULT_PREFIX, self.cur_idx));
			self.cur_idx += 1;
			if path.exists() {
				return Some(path);
			}
		}
		None
	}
}

/// Opens the first render node whose driver passes `probe`, returning the node with its display.
pub(crate) fn open_first(probe: impl Fn(&Display) -> anyhow::Result<()>) -> anyhow::Result<(PathBuf, Display)> {
	let mut refused = Vec::new();
	for node in DrmDeviceIterator::default() {
		let opened = Display::open_drm_display(&node)
			.map_err(anyhow::Error::from)
			.and_then(|display| probe(&display).map(|()| display));
		match opened {
			Ok(display) => return Ok((node, display)),
			Err(err) => refused.push(format!("{}: {err:#}", node.display())),
		}
	}
	match refused.is_empty() {
		true => anyhow::bail!("no DRM render node under {DRM_NODE_DEFAULT_PREFIX}*"),
		false => anyhow::bail!("no DRM render node qualifies ({})", refused.join("; ")),
	}
}

/// A VADisplay opened over DRM.
///
/// Cloning is cheap and shares the one `VADisplay`, which libva terminates when
/// the last clone and the last surface, config, or context made from it drop.
#[derive(Clone)]
pub struct Display(Arc<Inner>);

/// The state every clone of a [`Display`] shares.
struct Inner {
	/// The libva every call on this display, and on what is made from it, goes through.
	api: Arc<dyn VaApi>,
	/// Handle to interact with the underlying `VADisplay`.
	handle: bindings::VADisplay,
	/// DRM file that must be kept open while the display is in use.
	#[expect(dead_code, reason = "held only so the fd libva uses stays open until drop")]
	drm_file: File,
}

/// Error type for `Display::open_drm_display`.
#[derive(Debug, Error)]
pub enum OpenDrmDisplayError {
	/// The loader could not open libva or resolve a required symbol.
	#[error("libva could not be loaded: {0}")]
	LibvaUnavailable(LoadError),
	/// Opening the DRM device for reading and writing failed.
	#[error("cannot open DRM device: {0}")]
	DeviceOpen(io::Error),
	/// libva returned no display for the open device.
	#[error("vaGetDisplayDRM returned NULL")]
	VaGetDisplayDrm,
	/// The driver failed to initialize the display.
	#[error("call to vaInitialize failed: {0}")]
	VaInitialize(VaError),
}

impl Display {
	/// Opens and initializes a specific DRM `Display`.
	///
	/// `path` is the path to a DRM device that supports VAAPI, e.g. `/dev/dri/renderD128`.
	pub fn open_drm_display<P: AsRef<Path>>(path: P) -> Result<Self, OpenDrmDisplayError> {
		let api = bindings::load().map_err(OpenDrmDisplayError::LibvaUnavailable)?;
		Self::open_with(Arc::new(api), path.as_ref())
	}

	/// Opens `path` as [`open_drm_display`](Self::open_drm_display) does, calling libva through `api`.
	pub(crate) fn open_with(api: Arc<dyn VaApi>, path: &Path) -> Result<Self, OpenDrmDisplayError> {
		let file = std::fs::File::options()
			.read(true)
			.write(true)
			.open(path)
			.map_err(OpenDrmDisplayError::DeviceOpen)?;

		// SAFETY: `fd` is a valid open file descriptor owned by `file`, and the returned
		// pointer is checked for NULL immediately below.
		let display = unsafe { api.vaGetDisplayDRM(file.as_raw_fd()) };
		if display.is_null() {
			return Err(OpenDrmDisplayError::VaGetDisplayDrm);
		}

		let mut major = 0i32;
		let mut minor = 0i32;
		// SAFETY: `display` is non-null, and `major`/`minor` are valid writable `c_int` pointers.
		if let Err(err) = va_check(unsafe { api.vaInitialize(display, &mut major, &mut minor) }) {
			// SAFETY: `display` is the non-null display above, terminated only here.
			unsafe { api.vaTerminate(display) };
			return Err(OpenDrmDisplayError::VaInitialize(err));
		}
		Ok(Self(Arc::new(Inner {
			api,
			handle: display,
			drm_file: file,
		})))
	}

	/// Opens the first device that succeeds and returns its `Display`.
	pub fn open() -> Option<Self> {
		for device in DrmDeviceIterator::default() {
			if let Ok(display) = Self::open_drm_display(device) {
				return Some(display);
			}
		}
		None
	}

	/// Returns the libva this display calls through.
	pub(crate) fn api(&self) -> &dyn VaApi {
		&*self.0.api
	}

	/// Returns the handle of this display.
	pub(crate) fn handle(&self) -> bindings::VADisplay {
		self.0.handle
	}

	/// Whether `self` and `other` are clones of the same opened display.
	pub fn ptr_eq(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self.0, &other.0)
	}

	/// Returns the driver identification string from `vaQueryVendorString` in the vendor's format.
	pub fn query_vendor_string(&self) -> std::result::Result<String, &'static str> {
		// SAFETY: `self` represents a valid initialized `VADisplay`.
		let vendor_string = unsafe { self.api().vaQueryVendorString(self.handle()) };

		if vendor_string.is_null() {
			return Err("vaQueryVendorString() returned NULL");
		}

		// SAFETY: `vendor_string` was checked non-null and libva returns a NUL-terminated static string.
		Ok(unsafe { CStr::from_ptr(vendor_string) }.to_string_lossy().to_string())
	}

	/// Query supported entrypoints for a given profile by wrapping `vaQueryConfigEntrypoints`.
	pub fn query_config_entrypoints(
		&self,
		profile: bindings::VAProfile::Type,
	) -> Result<Vec<bindings::VAEntrypoint::Type>, VaError> {
		// SAFETY: `self` represents a valid initialized `VADisplay`.
		let max = unsafe { self.api().vaMaxNumEntrypoints(self.handle()) };
		// SAFETY: `self` represents a valid initialized `VADisplay`, and `query` allocates
		// and passes a zero-initialized writable buffer of `max` entries along with `num`.
		query(max, |entrypoints, num| unsafe {
			self.api()
				.vaQueryConfigEntrypoints(self.handle(), profile, entrypoints, num)
		})
	}

	/// Writes attributes for a given `profile`/`entrypoint` pair into `attributes`.
	pub(crate) fn get_config_attributes(
		&self,
		profile: bindings::VAProfile::Type,
		entrypoint: bindings::VAEntrypoint::Type,
		attributes: &mut [bindings::VAConfigAttrib],
	) -> Result<(), VaError> {
		// SAFETY: `self` represents a valid initialized `VADisplay`, and `attributes` is passed
		// with its exact length converted via `ffi_int`.
		va_check(unsafe {
			self.api().vaGetConfigAttributes(
				self.handle(),
				profile,
				entrypoint,
				attributes.as_mut_ptr(),
				ffi_int(attributes.len())?,
			)
		})
	}

	/// Creates `count` driver-allocated `Surface`s via `vaCreateSurfaces`.
	pub fn create_surfaces(
		&self,
		rt_format: u32,
		va_fourcc: Option<u32>,
		width: u32,
		height: u32,
		usage_hint: Option<UsageHint>,
		count: usize,
	) -> Result<Vec<Surface>, VaError> {
		Surface::new(self.clone(), rt_format, va_fourcc, width, height, usage_hint, count)
	}

	/// Creates a `Context` by wrapping around a `vaCreateContext` call.
	pub(crate) fn create_context(
		&self,
		config: &Config,
		coded_width: u32,
		coded_height: u32,
		surfaces: Option<&[Surface]>,
		progressive: bool,
	) -> Result<Rc<Context>, VaError> {
		Context::new(self.clone(), config, coded_width, coded_height, surfaces, progressive)
	}

	/// Creates a `Config` by wrapping around the `vaCreateConfig` call.
	pub(crate) fn create_config(
		&self,
		attrs: Vec<bindings::VAConfigAttrib>,
		profile: bindings::VAProfile::Type,
		entrypoint: bindings::VAEntrypoint::Type,
	) -> Result<Config, VaError> {
		Config::new(self.clone(), attrs, profile, entrypoint)
	}

	/// Returns available image formats for this display by wrapping around `vaQueryImageFormats`.
	pub fn query_image_formats(&self) -> Result<Vec<bindings::VAImageFormat>, VaError> {
		// SAFETY: `self` represents a valid initialized `VADisplay`.
		let max = unsafe { self.api().vaMaxNumImageFormats(self.handle()) };
		// SAFETY: `self` represents a valid initialized `VADisplay`, and `query` allocates
		// and passes a zero-initialized writable buffer of `max` entries along with `num`.
		query(max, |formats, num| unsafe {
			self.api().vaQueryImageFormats(self.handle(), formats, num)
		})
	}
}

/// Runs a libva `query` into a bounded, zero-initialized buffer of `max` entries,
/// failing when `max` is negative, exceeds [`MAX_QUERY_COUNT`], allocation fails,
/// or libva reports more entries than fit.
fn query<T: Default + Clone>(
	max: c_int,
	query: impl FnOnce(*mut T, *mut c_int) -> bindings::VAStatus,
) -> Result<Vec<T>, VaError> {
	let capacity = usize::try_from(max)
		.ok()
		.filter(|&cap| cap <= MAX_QUERY_COUNT)
		.ok_or_else(|| VaError::status(va_err::OPERATION_FAILED))?;
	if capacity == 0 {
		return Ok(Vec::new());
	}
	let mut list = Vec::new();
	list.try_reserve_exact(capacity)
		.map_err(|_| VaError::status(va_err::ALLOCATION_FAILED))?;
	list.resize(capacity, T::default());
	let mut num = max;
	va_check(query(list.as_mut_ptr(), &mut num))?;
	let len = usize::try_from(num)
		.ok()
		.filter(|&len| len <= capacity)
		.ok_or_else(|| VaError::status(va_err::OPERATION_FAILED))?;
	list.truncate(len);
	Ok(list)
}

impl Drop for Inner {
	fn drop(&mut self) {
		// SAFETY: `self.handle` is a valid `VADisplay`, and this `Drop` runs only once the
		// last `Arc<Inner>` reference (including all surfaces, configs, and contexts) is gone.
		unsafe {
			self.api.vaTerminate(self.handle);
		}
	}
}

// SAFETY: `Inner` contains a `File` and `Arc<dyn VaApi>` (both `Send + Sync`), and libva's
// `VADisplay` handle is thread-safe for the operations this crate performs; `Drop` runs only
// once on the last clone.
unsafe impl Send for Inner {}
// SAFETY: same as `Send` above. Per `va.h`, libva calls must not be invoked from signal
// handlers; callers remain responsible for that process-wide invariant. Encode sessions
// (`Context` and `Encoder`) stay `!Send + !Sync` via `Rc<Context>`.
unsafe impl Sync for Inner {}

#[cfg(test)]
mod test;
