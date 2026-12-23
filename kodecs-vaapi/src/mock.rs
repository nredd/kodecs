//! A fake libva driver, so what the crate does around libva is tested without a GPU.
//!
//! Besides standing in for the driver, it checks the crate's side of libva's contract:
//! every config, context, surface, buffer, and image named in a call is one this display
//! made and has not destroyed, no buffer outlives its context, no picture is left in flight
//! when a context is destroyed, and nothing is left alive when the display terminates.

use std::collections::{HashMap, VecDeque};
use std::mem::MaybeUninit;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use crate::api::VaApi;
use crate::bindings::{
	VABufferID, VABufferType, VACodedBufferSegment, VAConfigAttrib, VAConfigAttribType, VAConfigID, VAContextID,
	VADisplay, VAEntrypoint, VAGenericValue, VAGenericValueType, VAImage, VAImageFormat, VAImageID, VAProfile,
	VAStatus, VASurfaceAttrib, VASurfaceAttribType, VASurfaceID, VASurfaceStatus, VA_ENC_PACKED_HEADER_PICTURE,
	VA_ENC_PACKED_HEADER_SEQUENCE, VA_ENC_PACKED_HEADER_SLICE, VA_FOURCC_NV12, VA_RC_CBR,
	VA_STATUS_ERROR_OPERATION_FAILED, VA_STATUS_SUCCESS,
};
use crate::Display;
use crate::{Config, Context};

/// Panics with the message unless a panic is already unwinding, which a second would abort.
macro_rules! ensure {
	($cond:expr, $($message:tt)+) => {
		if !$cond && !std::thread::panicking() {
			panic!($($message)+);
		}
	};
}

/// A libva call the fake saw, with the ID it made or was handed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Call {
	Initialize,
	Terminate,
	CreateConfig(VAConfigID),
	DestroyConfig(VAConfigID),
	CreateContext(VAContextID),
	DestroyContext(VAContextID),
	CreateSurface(VASurfaceID),
	DestroySurface(VASurfaceID),
	CreateBuffer(VABufferID),
	DestroyBuffer(VABufferID),
	MapBuffer(VABufferID),
	UnmapBuffer(VABufferID),
	BeginPicture(VAContextID, VASurfaceID),
	RenderPicture(VAContextID),
	EndPicture(VAContextID),
	QuerySurfaceStatus(VASurfaceID),
	SyncSurface(VASurfaceID),
	PutImage(VASurfaceID, VAImageID),
}

/// A coded buffer segment the fake maps: `size` bytes at `data`, or a null `buf` when `data` is `None`.
pub(crate) struct Segment {
	pub(crate) status: u32,
	pub(crate) bit_offset: u32,
	pub(crate) size: u32,
	pub(crate) data: Option<Vec<u8>>,
}

impl Segment {
	/// A segment holding `data`.
	pub(crate) fn new(status: u32, data: &[u8]) -> Self {
		Self {
			status,
			bit_offset: 0,
			size: data.len().try_into().expect("a test segment fits a u32"),
			data: Some(data.to_vec()),
		}
	}
}

/// How the fake behaves, and what it saw.
pub(crate) struct State {
	/// The status `vaInitialize` returns.
	pub(crate) initialize: VAStatus,
	/// How many more surfaces `vaCreateSurfaces` makes before failing; unlimited when `None`.
	pub(crate) surfaces_left: Option<usize>,
	/// Whether `vaCreateBuffer` fails.
	pub(crate) fail_buffers: bool,
	/// Whether `vaMapBuffer` fails.
	pub(crate) fail_map: bool,
	/// Whether `vaBeginPicture` fails.
	pub(crate) fail_begin: bool,
	/// Whether `vaRenderPicture` fails.
	pub(crate) fail_render: bool,
	/// Whether `vaEndPicture` fails.
	pub(crate) fail_end: bool,
	/// Whether `vaSyncSurface` fails.
	pub(crate) fail_sync: bool,
	/// Whether `vaPutImage` fails.
	pub(crate) fail_put: bool,
	/// Override for `vaQuerySurfaceAttributes` count (returns this count on the NULL query).
	pub(crate) query_surface_attribs_count: Option<c_uint>,
	/// Override for `vaMaxNumEntrypoints` return value.
	pub(crate) max_entrypoints: Option<c_int>,
	/// Override for `vaMaxNumImageFormats` return value.
	pub(crate) max_image_formats: Option<c_int>,
	/// Whether `vaQuerySurfaceStatus` fails.
	pub(crate) fail_query_status: bool,
	/// Sequence of statuses returned by `vaQuerySurfaceStatus`; repeats the last or returns `VASurfaceReady`.
	pub(crate) surface_statuses: VecDeque<VASurfaceStatus::Type>,
	/// When true, links the last coded segment back to the first to create a cycle.
	pub(crate) cycle_coded: bool,
	/// When true, returns a misaligned non-null pointer from `vaMapBuffer` for coded buffers.
	pub(crate) misalign_coded: bool,
	/// Packed header flags advertised by `vaGetConfigAttributes`.
	pub(crate) packed_headers: u32,
	/// The segments `vaMapBuffer` hands back, in order.
	pub(crate) coded: Vec<Segment>,
	/// Packed header data buffers captured via `vaCreateBuffer`, in creation order.
	pub(crate) packed_data: Vec<Vec<u8>>,
	/// Packed framerate words captured from `VAEncMiscParameterTypeFrameRate`.
	pub(crate) framerate_params: Vec<u32>,
	/// The calls the fake saw, in order.
	pub(crate) calls: Vec<Call>,
	/// What the fake keeps for itself.
	pub(crate) own: Own,
}

impl Default for State {
	fn default() -> Self {
		Self {
			initialize: 0,
			surfaces_left: None,
			fail_buffers: false,
			fail_map: false,
			fail_begin: false,
			fail_render: false,
			fail_end: false,
			fail_sync: false,
			fail_put: false,
			query_surface_attribs_count: None,
			max_entrypoints: None,
			max_image_formats: None,
			fail_query_status: false,
			surface_statuses: VecDeque::new(),
			cycle_coded: false,
			misalign_coded: false,
			packed_headers: VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE | VA_ENC_PACKED_HEADER_SLICE,
			coded: Vec::new(),
			packed_data: Vec::new(),
			framerate_params: Vec::new(),
			calls: Vec::new(),
			own: Own::default(),
		}
	}
}

/// What the fake keeps for itself, out of a test's reach.
#[derive(Default)]
pub(crate) struct Own {
	/// The chain the last `vaMapBuffer` handed out, kept in place until unmap or the next map.
	mapped: Vec<VACodedBufferSegment>,
	/// ID of the coded buffer currently mapped, if any.
	mapped_coded: Option<VABufferID>,
	/// Backing storage for returning a misaligned pointer safely.
	misaligned: Vec<u8>,
	next_id: u32,
	/// Every object made and not yet destroyed.
	live: Live,
	/// Whether `vaTerminate` ran.
	terminated: bool,
}

/// The objects a display has made and not destroyed, by ID.
#[derive(Default)]
struct Live {
	configs: HashMap<VAConfigID, VAProfile::Type>,
	contexts: HashMap<VAContextID, ContextState>,
	surfaces: HashMap<VASurfaceID, SurfaceState>,
	buffers: HashMap<VABufferID, BufferState>,
	images: HashMap<VAImageID, ImageState>,
}

struct ContextState {
	config: VAConfigID,
	picture: Option<InFlight>,
}

struct InFlight {
	rendered: Vec<VABufferID>,
}

struct SurfaceState {
	pending: bool,
}

struct BufferState {
	context: VAContextID,
}

struct ImageState {
	buffer: VABufferID,
	/// Intentionally uninitialized backing storage so Miri catches UB if `&mut [u8]` is ever created.
	data: Vec<MaybeUninit<u8>>,
	mapped: bool,
}

impl State {
	fn id(&mut self) -> u32 {
		self.own.next_id += 1;
		self.own.next_id
	}

	/// Whether the display terminated, which it does once nothing refers to it.
	pub(crate) fn terminated(&self) -> bool {
		self.own.terminated
	}

	/// The live surface `id`, which a call is about to use.
	fn surface(&mut self, id: VASurfaceID, call: &str) -> Option<&mut SurfaceState> {
		let surface = self.own.live.surfaces.get_mut(&id);
		ensure!(surface.is_some(), "{call} on surface {id}, which is not live");
		surface
	}

	/// Lays out an uninitialized NV12 image of `width` by `height`, its rows padded as a driver's are.
	fn image(&mut self, width: u32, height: u32) -> VAImage {
		let (Ok(image_width), Ok(image_height)) = (u16::try_from(width), u16::try_from(height)) else {
			panic!("a {width}x{height} image is past what a VAImage describes");
		};
		let pitch = width.next_multiple_of(64);
		let rows = height.next_multiple_of(16);
		let size = pitch * rows * 3 / 2;
		let (image_id, buffer) = (self.id(), self.id());
		let data = std::iter::repeat_with(MaybeUninit::uninit)
			.take(size as usize)
			.collect();
		self.own.live.images.insert(
			image_id,
			ImageState {
				buffer,
				data,
				mapped: false,
			},
		);
		VAImage {
			image_id,
			format: nv12(),
			buf: buffer,
			width: image_width,
			height: image_height,
			data_size: size,
			num_planes: 2,
			pitches: [pitch, pitch, 0],
			offsets: [0, pitch * rows, 0],
			..Default::default()
		}
	}
}

/// The one image format the fake offers.
fn nv12() -> VAImageFormat {
	VAImageFormat {
		fourcc: VA_FOURCC_NV12,
		bits_per_pixel: 12,
		..Default::default()
	}
}

/// A fake libva driver, for one display.
pub(crate) struct Mock(Mutex<State>);

impl Mock {
	/// Opens a [`Display`] over a fake starting as `state` says.
	pub(crate) fn open(state: State) -> (Display, Arc<Mock>) {
		let mock = Self::new(state);
		let display = Display::open_with(mock.clone(), Path::new("/dev/null")).expect("open a display over the fake");
		(display, mock)
	}

	/// Returns a fake starting as `state` says.
	pub(crate) fn new(state: State) -> Arc<Mock> {
		Arc::new(Self(Mutex::new(state)))
	}

	/// Locks the state, which a failed check panicking with it locked leaves as it was.
	pub(crate) fn state(&self) -> MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// Returns the calls seen so far, forgetting them.
	pub(crate) fn take_calls(&self) -> Vec<Call> {
		std::mem::take(&mut self.state().calls)
	}

	/// Records `call`, after checking `dpy` is the display this fake opened, and returns the state.
	fn call(&self, dpy: VADisplay, call: Call) -> MutexGuard<'_, State> {
		let mut state = self.check(dpy);
		state.calls.push(call);
		state
	}

	/// Checks `dpy` is the display this fake opened, and returns the state.
	fn check(&self, dpy: VADisplay) -> MutexGuard<'_, State> {
		ensure!(dpy == self.handle(), "a call on a display the fake did not open");
		self.state()
	}

	fn handle(&self) -> VADisplay {
		std::ptr::from_ref(self).cast_mut().cast()
	}
}

/// Opens a fake display with a config and context on it, forgetting the calls that took.
///
/// The config comes first, so a caller binding the tuple in order drops the context before it.
pub(crate) fn context(state: State) -> (Config, std::rc::Rc<Context>, Arc<Mock>) {
	let (display, mock) = Mock::open(state);
	let config = display
		.create_config(vec![], VAProfile::VAProfileH264Main, VAEntrypoint::VAEntrypointEncSlice)
		.expect("create a config");
	let context = display
		.create_context(&config, 64, 64, None, true)
		.expect("create a context");
	mock.take_calls();
	(config, context, mock)
}

fn status(failed: bool) -> VAStatus {
	match failed {
		true => VA_STATUS_ERROR_OPERATION_FAILED as VAStatus,
		false => VA_STATUS_SUCCESS as VAStatus,
	}
}

impl VaApi for Mock {
	unsafe fn vaGetDisplayDRM(&self, _fd: c_int) -> VADisplay {
		self.handle()
	}

	unsafe fn vaInitialize(&self, dpy: VADisplay, _major: *mut c_int, _minor: *mut c_int) -> VAStatus {
		self.call(dpy, Call::Initialize).initialize
	}

	unsafe fn vaTerminate(&self, dpy: VADisplay) -> VAStatus {
		let mut state = self.call(dpy, Call::Terminate);
		let live = &state.own.live;
		let leaked = [
			("configs", live.configs.len()),
			("contexts", live.contexts.len()),
			("surfaces", live.surfaces.len()),
			("buffers", live.buffers.len()),
			("images", live.images.len()),
		];
		ensure!(
			leaked.iter().all(|&(_, count)| count == 0),
			"the display terminated with objects alive: {leaked:?}"
		);
		state.own.terminated = true;
		status(false)
	}

	unsafe fn vaCreateConfig(
		&self,
		dpy: VADisplay,
		profile: VAProfile::Type,
		_entrypoint: VAEntrypoint::Type,
		_attrib_list: *mut VAConfigAttrib,
		_num_attribs: c_int,
		config_id: *mut VAConfigID,
	) -> VAStatus {
		let mut state = self.check(dpy);
		let id = state.id();
		state.calls.push(Call::CreateConfig(id));
		state.own.live.configs.insert(id, profile);
		// SAFETY: libva's contract makes `config_id` writable.
		unsafe { config_id.write(id) };
		status(false)
	}

	unsafe fn vaDestroyConfig(&self, dpy: VADisplay, config_id: VAConfigID) -> VAStatus {
		let mut state = self.call(dpy, Call::DestroyConfig(config_id));
		let live = &mut state.own.live;
		ensure!(
			live.configs.remove(&config_id).is_some(),
			"vaDestroyConfig on config {config_id}, which is not live"
		);
		ensure!(
			live.contexts.values().all(|context| context.config != config_id),
			"config {config_id} destroyed before a context made from it"
		);
		status(false)
	}

	unsafe fn vaCreateSurfaces(
		&self,
		dpy: VADisplay,
		_format: c_uint,
		_width: c_uint,
		_height: c_uint,
		surfaces: *mut VASurfaceID,
		num_surfaces: c_uint,
		_attrib_list: *mut VASurfaceAttrib,
		_num_attribs: c_uint,
	) -> VAStatus {
		ensure!(num_surfaces == 1, "the crate makes surfaces one at a time");
		let mut state = self.check(dpy);
		match &mut state.surfaces_left {
			Some(0) => return status(true),
			Some(left) => *left -= 1,
			None => {}
		}
		let id = state.id();
		state.calls.push(Call::CreateSurface(id));
		state.own.live.surfaces.insert(id, SurfaceState { pending: false });
		// SAFETY: libva's contract makes `num_surfaces` IDs at `surfaces` writable.
		unsafe { surfaces.write(id) };
		status(false)
	}

	unsafe fn vaDestroySurfaces(&self, dpy: VADisplay, surfaces: *mut VASurfaceID, num_surfaces: c_int) -> VAStatus {
		ensure!(num_surfaces == 1, "the crate destroys surfaces one at a time");
		// SAFETY: libva's contract makes `num_surfaces` IDs at `surfaces` readable.
		let id = unsafe { surfaces.read() };
		let mut state = self.call(dpy, Call::DestroySurface(id));
		let live = &mut state.own.live;
		ensure!(
			live.surfaces.remove(&id).is_some(),
			"vaDestroySurfaces on surface {id}, which is not live"
		);
		ensure!(
			live.contexts.is_empty() || live.contexts.values().all(|context| context.picture.is_none()),
			"surface {id} destroyed while a picture is in flight"
		);
		status(false)
	}

	unsafe fn vaCreateContext(
		&self,
		dpy: VADisplay,
		config_id: VAConfigID,
		_picture_width: c_int,
		_picture_height: c_int,
		_flag: c_int,
		_render_targets: *mut VASurfaceID,
		_num_render_targets: c_int,
		context: *mut VAContextID,
	) -> VAStatus {
		let mut state = self.check(dpy);
		ensure!(
			state.own.live.configs.contains_key(&config_id),
			"vaCreateContext on config {config_id}, which is not live"
		);
		let id = state.id();
		state.calls.push(Call::CreateContext(id));
		state.own.live.contexts.insert(
			id,
			ContextState {
				config: config_id,
				picture: None,
			},
		);
		// SAFETY: libva's contract makes `context` writable.
		unsafe { context.write(id) };
		status(false)
	}

	unsafe fn vaDestroyContext(&self, dpy: VADisplay, context: VAContextID) -> VAStatus {
		let mut state = self.call(dpy, Call::DestroyContext(context));
		let live = &mut state.own.live;
		match live.contexts.remove(&context) {
			Some(removed) => ensure!(
				removed.picture.is_none(),
				"context {context} destroyed with a picture begun"
			),
			None => ensure!(false, "vaDestroyContext on context {context}, which is not live"),
		}
		ensure!(
			live.buffers.values().all(|buffer| buffer.context != context),
			"context {context} destroyed before its buffers"
		);
		status(false)
	}

	unsafe fn vaCreateBuffer(
		&self,
		dpy: VADisplay,
		context: VAContextID,
		type_: VABufferType::Type,
		size: c_uint,
		num_elements: c_uint,
		data: *mut c_void,
		buf_id: *mut VABufferID,
	) -> VAStatus {
		let mut state = self.check(dpy);
		if state.fail_buffers {
			return status(true);
		}
		ensure!(
			state.own.live.contexts.contains_key(&context),
			"vaCreateBuffer on context {context}, which is not live"
		);
		if type_ == VABufferType::VAEncPackedHeaderDataBufferType && !data.is_null() {
			let byte_len = (size as usize)
				.checked_mul(num_elements as usize)
				.expect("vaCreateBuffer size overflow");
			// SAFETY: caller passed `size * num_elements` initialized bytes for `vaCreateBuffer`.
			let slice = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), byte_len) };
			state.packed_data.push(slice.to_vec());
		} else if type_ == VABufferType::VAEncMiscParameterBufferType && !data.is_null() {
			let hdr_size = std::mem::size_of::<crate::bindings::VAEncMiscParameterBuffer>();
			let fr_size = std::mem::size_of::<crate::bindings::VAEncMiscParameterFrameRate>();
			if (size as usize) >= hdr_size + fr_size {
				// SAFETY: caller passed a `MiscEncParamBuffer<T>` starting with `VAEncMiscParameterBuffer`.
				let param_type = unsafe {
					data.cast::<crate::bindings::VAEncMiscParameterBuffer>()
						.read_unaligned()
						.type_
				};
				if param_type == crate::bindings::VAEncMiscParameterType::VAEncMiscParameterTypeFrameRate {
					// SAFETY: `size >= hdr_size + fr_size` and `type_` matches `VAEncMiscParameterFrameRate`.
					let fr = unsafe {
						data.cast::<u8>()
							.add(hdr_size)
							.cast::<crate::bindings::VAEncMiscParameterFrameRate>()
							.read_unaligned()
					};
					state.framerate_params.push(fr.framerate);
				}
			}
		}
		let id = state.id();
		state.calls.push(Call::CreateBuffer(id));
		state.own.live.buffers.insert(id, BufferState { context });
		// SAFETY: libva's contract makes `buf_id` writable.
		unsafe { buf_id.write(id) };
		status(false)
	}

	unsafe fn vaMapBuffer(&self, dpy: VADisplay, buf_id: VABufferID, pbuf: *mut *mut c_void) -> VAStatus {
		let mut state = self.call(dpy, Call::MapBuffer(buf_id));
		if state.fail_map {
			return status(true);
		}
		if let Some(image) = state.own.live.images.values_mut().find(|image| image.buffer == buf_id) {
			ensure!(!image.mapped, "image buffer {buf_id} mapped twice");
			image.mapped = true;
			// SAFETY: libva's contract makes `pbuf` writable.
			unsafe { pbuf.write(image.data.as_mut_ptr().cast()) };
			return status(false);
		}
		ensure!(
			state.own.live.buffers.contains_key(&buf_id),
			"vaMapBuffer on buffer {buf_id}, which is not live"
		);
		ensure!(
			state.own.mapped_coded.is_none(),
			"coded buffer {buf_id} mapped while {:?} is already mapped",
			state.own.mapped_coded
		);
		if state.misalign_coded {
			let len = std::mem::size_of::<VACodedBufferSegment>() + 8;
			state.own.misaligned = vec![0u8; len];
			// SAFETY: adding 1 byte stays within the allocated `Vec<u8>`.
			let misaligned = unsafe { state.own.misaligned.as_mut_ptr().add(1) };
			state.own.mapped_coded = Some(buf_id);
			// SAFETY: libva's contract makes `pbuf` writable.
			unsafe { pbuf.write(misaligned.cast()) };
			return status(false);
		}
		let mut mapped: Vec<VACodedBufferSegment> = state
			.coded
			.iter_mut()
			.map(|segment| VACodedBufferSegment {
				size: segment.size,
				bit_offset: segment.bit_offset,
				status: segment.status,
				buf: segment
					.data
					.as_mut()
					.map_or(std::ptr::null_mut(), |data| data.as_mut_ptr().cast()),
				..Default::default()
			})
			.collect();
		let base = mapped.as_mut_ptr();
		for index in 1..mapped.len() {
			// SAFETY: both indices are in bounds of `mapped`.
			unsafe { (*base.add(index - 1)).next = base.add(index).cast() };
		}
		if state.cycle_coded && !mapped.is_empty() {
			let last = mapped.len() - 1;
			// SAFETY: `last` and `0` are in bounds of `mapped`.
			unsafe { (*base.add(last)).next = base.cast() };
		}
		let head = match mapped.is_empty() {
			true => std::ptr::null_mut(),
			false => base.cast(),
		};
		state.own.mapped = mapped;
		state.own.mapped_coded = Some(buf_id);
		// SAFETY: libva's contract makes `pbuf` writable.
		unsafe { pbuf.write(head) };
		status(false)
	}

	unsafe fn vaUnmapBuffer(&self, dpy: VADisplay, buf_id: VABufferID) -> VAStatus {
		let mut state = self.call(dpy, Call::UnmapBuffer(buf_id));
		if let Some(image) = state.own.live.images.values_mut().find(|image| image.buffer == buf_id) {
			ensure!(image.mapped, "image buffer {buf_id} unmapped while not mapped");
			image.mapped = false;
			return status(false);
		}
		ensure!(
			state.own.mapped_coded == Some(buf_id),
			"vaUnmapBuffer on buffer {buf_id}, mapped was {:?}",
			state.own.mapped_coded
		);
		state.own.mapped_coded = None;
		state.own.mapped.clear();
		state.own.misaligned.clear();
		status(false)
	}

	unsafe fn vaDestroyBuffer(&self, dpy: VADisplay, buffer_id: VABufferID) -> VAStatus {
		let mut state = self.call(dpy, Call::DestroyBuffer(buffer_id));
		ensure!(
			state.own.mapped_coded != Some(buffer_id),
			"coded buffer {buffer_id} destroyed while mapped"
		);
		ensure!(
			state.own.live.buffers.remove(&buffer_id).is_some(),
			"vaDestroyBuffer on buffer {buffer_id}, which is not live"
		);
		status(false)
	}

	unsafe fn vaQueryVendorString(&self, dpy: VADisplay) -> *const c_char {
		drop(self.check(dpy));
		c"kodecs-vaapi fake driver".as_ptr()
	}

	unsafe fn vaMaxNumEntrypoints(&self, dpy: VADisplay) -> c_int {
		self.check(dpy).max_entrypoints.unwrap_or(1)
	}

	unsafe fn vaQueryConfigEntrypoints(
		&self,
		dpy: VADisplay,
		profile: VAProfile::Type,
		entrypoint_list: *mut VAEntrypoint::Type,
		num_entrypoints: *mut c_int,
	) -> VAStatus {
		drop(self.check(dpy));
		let supported = profile == VAProfile::VAProfileH264Main;
		if supported {
			// SAFETY: libva's contract makes `vaMaxNumEntrypoints` entries (one) writable.
			unsafe { entrypoint_list.write(VAEntrypoint::VAEntrypointEncSlice) };
		}
		// SAFETY: libva's contract makes `num_entrypoints` writable.
		unsafe { num_entrypoints.write(c_int::from(supported)) };
		status(false)
	}

	unsafe fn vaGetConfigAttributes(
		&self,
		dpy: VADisplay,
		_profile: VAProfile::Type,
		_entrypoint: VAEntrypoint::Type,
		attrib_list: *mut VAConfigAttrib,
		num_attribs: c_int,
	) -> VAStatus {
		ensure!(num_attribs >= 0, "negative num_attribs {num_attribs}");
		let state = self.check(dpy);
		let attribs = if num_attribs == 0 {
			&mut [][..]
		} else {
			// SAFETY: caller passed `num_attribs` valid `VAConfigAttrib` entries.
			unsafe { std::slice::from_raw_parts_mut(attrib_list, num_attribs as usize) }
		};
		for attrib in attribs {
			attrib.value = match attrib.type_ {
				VAConfigAttribType::VAConfigAttribRateControl => VA_RC_CBR,
				VAConfigAttribType::VAConfigAttribEncPackedHeaders => state.packed_headers,
				_ => 0,
			};
		}
		status(false)
	}

	unsafe fn vaQuerySurfaceAttributes(
		&self,
		dpy: VADisplay,
		_config: VAConfigID,
		attrib_list: *mut VASurfaceAttrib,
		num_attribs: *mut c_uint,
	) -> VAStatus {
		let state = self.check(dpy);
		if let Some(override_count) = state.query_surface_attribs_count {
			if attrib_list.is_null() {
				// SAFETY: libva's contract makes `num_attribs` writable.
				unsafe { num_attribs.write(override_count) };
				return status(false);
			}
		}
		let entries = [
			VASurfaceAttrib {
				type_: VASurfaceAttribType::VASurfaceAttribMinWidth,
				flags: 0,
				value: VAGenericValue {
					type_: VAGenericValueType::VAGenericValueTypeInteger,
					value: crate::bindings::_VAGenericValue__bindgen_ty_1 { i: 64 },
				},
			},
			VASurfaceAttrib {
				type_: VASurfaceAttribType::VASurfaceAttribMinHeight,
				flags: 0,
				value: VAGenericValue {
					type_: VAGenericValueType::VAGenericValueTypeInteger,
					value: crate::bindings::_VAGenericValue__bindgen_ty_1 { i: 64 },
				},
			},
			VASurfaceAttrib {
				type_: VASurfaceAttribType::VASurfaceAttribMaxWidth,
				flags: 0,
				value: VAGenericValue {
					type_: VAGenericValueType::VAGenericValueTypeInteger,
					value: crate::bindings::_VAGenericValue__bindgen_ty_1 { i: 4096 },
				},
			},
			VASurfaceAttrib {
				type_: VASurfaceAttribType::VASurfaceAttribMaxHeight,
				flags: 0,
				value: VAGenericValue {
					type_: VAGenericValueType::VAGenericValueTypeInteger,
					value: crate::bindings::_VAGenericValue__bindgen_ty_1 { i: 4096 },
				},
			},
		];
		if attrib_list.is_null() {
			// SAFETY: libva's contract makes `num_attribs` writable.
			unsafe { num_attribs.write(entries.len() as c_uint) };
			return status(false);
		}
		// SAFETY: caller allocated `num_attribs` entries as returned by the NULL query.
		let cap = unsafe { num_attribs.read() } as usize;
		let count = entries.len().min(cap);
		// SAFETY: `attrib_list` has space for at least `count` entries.
		unsafe {
			std::ptr::copy_nonoverlapping(entries.as_ptr(), attrib_list, count);
			num_attribs.write(count as c_uint);
		}
		status(false)
	}

	unsafe fn vaBeginPicture(&self, dpy: VADisplay, context: VAContextID, render_target: VASurfaceID) -> VAStatus {
		let mut state = self.call(dpy, Call::BeginPicture(context, render_target));
		if state.fail_begin {
			return status(true);
		}
		let _ = state.surface(render_target, "vaBeginPicture");
		let Some(ctx) = state.own.live.contexts.get_mut(&context) else {
			ensure!(false, "vaBeginPicture on context {context}, which is not live");
			return status(true);
		};
		ensure!(
			ctx.picture.is_none(),
			"vaBeginPicture on context {context} with a picture already begun"
		);
		ctx.picture = Some(InFlight { rendered: Vec::new() });
		status(false)
	}

	unsafe fn vaRenderPicture(
		&self,
		dpy: VADisplay,
		context: VAContextID,
		buffers: *mut VABufferID,
		num_buffers: c_int,
	) -> VAStatus {
		ensure!(num_buffers >= 0, "negative num_buffers {num_buffers}");
		let ids = match num_buffers {
			0 => &[][..],
			// SAFETY: libva's contract makes `num_buffers` IDs at `buffers` readable.
			_ => unsafe { std::slice::from_raw_parts(buffers, num_buffers as usize) },
		};
		let mut state = self.call(dpy, Call::RenderPicture(context));
		if state.fail_render {
			return status(true);
		}
		let live = &mut state.own.live;
		for id in ids {
			ensure!(
				live.buffers.get(id).is_some_and(|buffer| buffer.context == context),
				"vaRenderPicture renders buffer {id}, which is not live on context {context}"
			);
		}
		let Some(picture) = live.contexts.get_mut(&context).and_then(|ctx| ctx.picture.as_mut()) else {
			ensure!(false, "vaRenderPicture on context {context} with no picture begun");
			return status(true);
		};
		for id in ids {
			ensure!(
				!picture.rendered.contains(id),
				"buffer {id} rendered twice into one picture"
			);
			picture.rendered.push(*id);
		}
		status(false)
	}

	unsafe fn vaEndPicture(&self, dpy: VADisplay, context: VAContextID) -> VAStatus {
		let mut state = self.call(dpy, Call::EndPicture(context));
		let Some(ctx) = state.own.live.contexts.get_mut(&context) else {
			ensure!(false, "vaEndPicture on context {context}, which is not live");
			return status(true);
		};
		let taken = ctx.picture.take();
		ensure!(
			taken.is_some(),
			"vaEndPicture on context {context} with no picture begun"
		);
		if state.fail_end {
			return status(true);
		}
		status(false)
	}

	unsafe fn vaQuerySurfaceStatus(
		&self,
		dpy: VADisplay,
		render_target: VASurfaceID,
		out_status: *mut VASurfaceStatus::Type,
	) -> VAStatus {
		let mut state = self.call(dpy, Call::QuerySurfaceStatus(render_target));
		if state.fail_query_status {
			return status(true);
		}
		let _ = state.surface(render_target, "vaQuerySurfaceStatus");
		let next = match state.surface_statuses.len() {
			0 => VASurfaceStatus::VASurfaceReady,
			1 => state.surface_statuses[0],
			_ => state.surface_statuses.pop_front().expect("len > 1"),
		};
		// SAFETY: libva's contract makes `out_status` writable.
		unsafe { out_status.write(next) };
		status(false)
	}

	unsafe fn vaSyncSurface(&self, dpy: VADisplay, render_target: VASurfaceID) -> VAStatus {
		let mut state = self.call(dpy, Call::SyncSurface(render_target));
		if state.fail_sync {
			return status(true);
		}
		match state.surface(render_target, "vaSyncSurface") {
			Some(surface) => {
				surface.pending = false;
				status(false)
			}
			None => status(true),
		}
	}

	unsafe fn vaMaxNumImageFormats(&self, dpy: VADisplay) -> c_int {
		self.check(dpy).max_image_formats.unwrap_or(1)
	}

	unsafe fn vaQueryImageFormats(
		&self,
		dpy: VADisplay,
		format_list: *mut VAImageFormat,
		num_formats: *mut c_int,
	) -> VAStatus {
		drop(self.check(dpy));
		// SAFETY: libva's contract makes `vaMaxNumImageFormats` entries (one) writable.
		unsafe {
			format_list.write(nv12());
			num_formats.write(1);
		}
		status(false)
	}

	unsafe fn vaCreateImage(
		&self,
		dpy: VADisplay,
		format: *mut VAImageFormat,
		width: c_int,
		height: c_int,
		image: *mut VAImage,
	) -> VAStatus {
		let mut state = self.check(dpy);
		// SAFETY: libva's contract has `format` point at a readable format.
		let fourcc = unsafe { format.read() }.fourcc;
		ensure!(
			fourcc == VA_FOURCC_NV12,
			"an image of fourcc {fourcc:#x}, which the fake never offered"
		);
		let (Ok(width), Ok(height)) = (u32::try_from(width), u32::try_from(height)) else {
			ensure!(false, "a {width}x{height} image");
			return status(true);
		};
		let created = state.image(width, height);
		// SAFETY: libva's contract makes `image` writable.
		unsafe { image.write(created) };
		status(false)
	}

	unsafe fn vaDestroyImage(&self, dpy: VADisplay, image: VAImageID) -> VAStatus {
		let mut state = self.check(dpy);
		match state.own.live.images.remove(&image) {
			Some(removed) => ensure!(!removed.mapped, "image {image} destroyed while mapped"),
			None => ensure!(false, "vaDestroyImage on image {image}, which is not live"),
		}
		status(false)
	}

	unsafe fn vaPutImage(
		&self,
		dpy: VADisplay,
		surface: VASurfaceID,
		image: VAImageID,
		_src_x: c_int,
		_src_y: c_int,
		_src_width: c_uint,
		_src_height: c_uint,
		_dest_x: c_int,
		_dest_y: c_int,
		_dest_width: c_uint,
		_dest_height: c_uint,
	) -> VAStatus {
		let mut state = self.call(dpy, Call::PutImage(surface, image));
		match state.own.live.images.get(&image) {
			Some(img) => ensure!(!img.mapped, "vaPutImage called while image {image} is mapped"),
			None => ensure!(false, "vaPutImage from image {image}, which is not live"),
		}
		if state.fail_put {
			return status(true);
		}
		if let Some(surface) = state.surface(surface, "vaPutImage") {
			surface.pending = true;
		}
		status(false)
	}
}

// SAFETY: the raw pointers `State` holds point only into `State` itself, which `Mutex`
// guards, and the fake hands them to one display's calls at a time.
unsafe impl Send for Mock {}
// SAFETY: same as `Send` above; all mutable access is serialized by `Mutex`.
unsafe impl Sync for Mock {}
