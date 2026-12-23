// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
//
// Adapted from discord/cros-codecs (encoder/stateless/h264/vaapi.rs), itself
// BSD-3-Clause / Copyright The ChromiumOS Authors. See LICENSE.cros-codecs.

//! Thin VA-API H.264 encoder built on the vendored libva binding.
//!
//! Writes the SPS, PPS, and slice headers with `kodecs-h264`, and drives libva
//! directly for surface upload and slice submission. The per-frame VA buffer
//! population is ported from cros-codecs's `encoder/stateless/h264/vaapi.rs`.
//!
//! Low-latency only: IPPP (no B-frames), one reference frame. Output is an
//! Annex-B H.264 elementary stream, and the bare SPS/PPS NAL units (without
//! start codes) are exposed via [`Encoder::sps`] and [`Encoder::pps`] before
//! the first frame is encoded.

use std::mem::MaybeUninit;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use anyhow::Context as _;

use crate::codec::Codec;
use crate::{
	BufferType, Color, Config as VaConfig, Context, Display, EncCodedBuffer, EncMiscParameter,
	EncMiscParameterFrameRate, EncMiscParameterHRD, EncMiscParameterRateControl, EncPackedHeaderParameter,
	EncPackedHeaderType, EncPictureParameter, EncPictureParameterBufferH264, EncSequenceParameter,
	EncSequenceParameterBufferH264, EncSliceParameter, EncSliceParameterBufferH264, GenericValue,
	H264EncFrameCropOffsets, H264EncPicFields, H264EncSeqFields, H264VuiFields, ImageMut, MappedCodedBuffer, Picture,
	PictureH264, RcFlags, Surface, SurfaceMemoryDescriptor, UsageHint, VAConfigAttrib, VAConfigAttribType,
	VAEntrypoint, VAImageFormat, VAProfile, VASurfaceAttribType, VA_ATTRIB_NOT_SUPPORTED,
	VA_CODED_BUF_STATUS_BAD_BITSTREAM, VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW,
	VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK, VA_ENC_PACKED_HEADER_PICTURE, VA_ENC_PACKED_HEADER_SEQUENCE,
	VA_ENC_PACKED_HEADER_SLICE, VA_FOURCC_NV12, VA_INVALID_ID, VA_PICTURE_H264_INVALID,
	VA_PICTURE_H264_SHORT_TERM_REFERENCE, VA_RC_CBR, VA_RC_VBR, VA_RT_FORMAT_YUV420,
};
use kodecs_h264::{
	AspectRatio, Colour, Level, NaluHeader, NaluType, PicOrderCnt, Pps, PpsBuilder, Profile, Restriction, SliceHeader,
	SliceHeaderBuilder, SliceType, Sps, SpsBuilder, Timing, VideoSignal, Vui,
};

/// The recommended H.264 quantizer floor for [`Config::qp`].
///
/// This is a recommendation, not the finest floor [`Encoder::new`] accepts,
/// which is 0.
pub const DEFAULT_MIN_QP: u8 = 24;
/// The H.264 quantizer ceiling and the default end of [`Config::qp`].
pub const MAX_QP: u8 = 51;
/// The HRD buffer, in frames of the bitrate, sent with every picture.
pub const HRD_FRAMES: u32 = 3;
/// Window over which libva's rate controller targets the configured bitrate; matches cros-codecs.
pub const RATE_CONTROL_WINDOW_MS: u32 = 1_500;
/// `max_frame_num` upper bound for the low-delay GOP; matches cros-codecs.
const LIMIT: u32 = 2048;
/// Annex-B 4-byte start code emitted by `kodecs-h264`.
const ANNEX_B_START_CODE: [u8; 4] = [0, 0, 0, 1];
/// Packed headers required so [`Encoder::sps`] and [`Encoder::pps`] match the emitted stream.
const REQUIRED_PACKED_HEADERS: u32 = VA_ENC_PACKED_HEADER_SEQUENCE | VA_ENC_PACKED_HEADER_PICTURE;

/// Encoder configuration. Dimensions must be even (4:2:0 chroma).
///
/// Build it as a struct literal naming every field:
///
/// ```no_run
/// use std::num::NonZeroU32;
/// use std::time::Duration;
///
/// use kodecs_vaapi::encode::Config;
/// use kodecs_vaapi::{Codec, Color};
///
/// let config = Config {
///     codec: Codec::H264,
///     width: 1280,
///     height: 720,
///     framerate: 30,
///     bitrate: 2_000_000,
///     gop: NonZeroU32::new(60).unwrap(),
///     qp: None,
///     device: None,
///     color: Color::infer(720),
///     sync_timeout: Some(Duration::from_secs(2)),
/// };
/// ```
#[derive(Clone, Debug)]
pub struct Config {
	/// The format to encode (H.264 Main profile).
	pub codec: Codec,
	/// Visible frame width in pixels.
	pub width: u32,
	/// Visible frame height in pixels.
	pub height: u32,
	/// Frames per second used for timing and rate control.
	/// Zero denotes an unknown rate; values above 65535 exceed VA-API's numerator limit.
	pub framerate: u32,
	/// The bitrate in bits per second the stream is held to. Must be nonzero and large
	/// enough relative to [`framerate`](Self::framerate) that [`HRD_FRAMES`] frames
	/// hold at least one bit.
	pub bitrate: u32,
	/// Keyframe interval in frames.
	pub gop: NonZeroU32,
	/// Inclusive quantizer bounds. `None` selects `24..=51`.
	/// The range must be nonempty and the ceiling nonzero and at most 51.
	pub qp: Option<RangeInclusive<u8>>,
	/// DRM render node to open (e.g. `/dev/dri/renderD128`).
	///
	/// `None` opens the first node whose driver can encode H.264 at this frame
	/// size, and [`Encoder::config`] then names the node it picked.
	pub device: Option<PathBuf>,
	/// Color space written into the sequence header.
	///
	/// [`Color::infer`] for the height is what a decoder assumes for an
	/// unlabelled stream.
	pub color: Color,
	/// Optional upper bound when polling `vaQuerySurfaceStatus` before calling
	/// `vaSyncSurface`. When `None`, `vaSyncSurface` is called directly without
	/// polling.
	///
	/// Note: a driver ioctl that blocks inside the kernel cannot be interrupted
	/// in-process; hard killability requires running the encoder in an isolated
	/// worker process.
	pub sync_timeout: Option<Duration>,
}

/// The rate control mode that holds a stream to [`Config::bitrate`], picked at
/// open for the driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RateControl {
	/// `VA_RC_VBR` for Intel iHD, targeting 90% of the configured peak bitrate.
	Variable,
	/// `VA_RC_CBR` without filler, for every other driver.
	Constant,
}

impl RateControl {
	/// The mode for the driver named `vendor` (`vaQueryVendorString`), whose
	/// `VAConfigAttribRateControl` reads `offered`.
	fn pick(vendor: &str, offered: u32) -> Self {
		match vendor.starts_with("Intel iHD driver") && offered & VA_RC_VBR != 0 {
			true => Self::Variable,
			false => Self::Constant,
		}
	}

	fn va(self) -> u32 {
		match self {
			Self::Variable => VA_RC_VBR,
			Self::Constant => VA_RC_CBR,
		}
	}
}

/// Per-frame reference metadata.
#[derive(Copy, Clone)]
struct FrameMeta {
	poc: u32,
	frame_num: u32,
}

impl FrameMeta {
	/// Returns the H.264 order count and frame number of the picture `count` pictures after an IDR.
	fn new(count: u32) -> Self {
		Self {
			poc: count.wrapping_mul(2),
			frame_num: count % LIMIT,
		}
	}
}

/// The picture a P picture predicts from: the previous one.
#[derive(Copy, Clone)]
struct Reference {
	/// Its reconstructed surface.
	surface: crate::bindings::VASurfaceID,
	/// How many pictures after the IDR it came.
	count: u32,
}

/// What one picture's parameter buffers are built from.
struct PictureInfo<'a> {
	idr: bool,
	/// How many IDR pictures came before this one.
	idr_id: u32,
	/// How many pictures after the IDR this one comes.
	count: u32,
	/// The surface its reconstruction is written to.
	recon: crate::bindings::VASurfaceID,
	reference: Option<Reference>,
	coded: &'a EncCodedBuffer,
	bitrate: u32,
}

/// The effective quantizer bounds for H.264. A ceiling of zero would turn off libva's limit.
fn quantizers(requested: Option<&RangeInclusive<u8>>) -> anyhow::Result<(u8, u8)> {
	let Some(range) = requested else {
		return Ok((DEFAULT_MIN_QP, MAX_QP));
	};
	anyhow::ensure!(
		!range.is_empty() && (1..=MAX_QP).contains(range.end()),
		"a QP range of {range:?}, which needs a floor at or below a ceiling of 1 to {MAX_QP}"
	);
	Ok((*range.start(), *range.end()))
}

/// Validates `bitrate` and `framerate` so the HRD buffer is guaranteed nonzero.
fn validate_bitrate(bitrate: u32, framerate: u32) -> anyhow::Result<u32> {
	anyhow::ensure!(bitrate > 0, "a bitrate of zero");
	let hrd = hrd_size(bitrate, framerate);
	anyhow::ensure!(
		hrd > 0,
		"bitrate {bitrate} bps at {framerate} fps yields a zero-bit HRD buffer"
	);
	Ok(hrd)
}

/// Strips the leading 4-byte Annex-B start code (`00 00 00 01`), failing if absent or empty.
fn strip_annex_b_start_code(nal: &[u8], name: &str) -> anyhow::Result<Vec<u8>> {
	let bare = nal
		.strip_prefix(&ANNEX_B_START_CODE)
		.ok_or_else(|| anyhow::anyhow!("{name} NAL unit is missing its 4-byte Annex-B start code"))?;
	anyhow::ensure!(!bare.is_empty(), "{name} NAL unit payload is empty");
	Ok(bare.to_vec())
}

/// A low-latency VA-API H.264 encoder producing Annex-B output.
///
/// This type holds `Rc<Context>` and is intentionally `!Send` and `!Sync`.
/// If a submission, sync, upload, or coded-output validation step fails, the
/// encoder is poisoned ([`Self::is_poisoned`]) and refuses further encodes or
/// bitrate updates until dropped and recreated.
///
/// When [`Config::sync_timeout`] is set, surface synchronization polls
/// `vaQuerySurfaceStatus` before calling `vaSyncSurface`. A driver ioctl that
/// blocks inside the kernel cannot be interrupted in-process; hard killability
/// requires process isolation.
pub struct Encoder {
	config: Config,
	qp: (u8, u8),
	sps: Sps,
	pps: Pps,
	/// Serialized SPS NAL unit with Annex-B start code, reused for packed headers.
	sps_nal: Vec<u8>,
	/// Serialized PPS NAL unit with Annex-B start code, reused for packed headers.
	pps_nal: Vec<u8>,
	/// Bare SPS NAL unit (no Annex-B start code).
	sps_bare: Vec<u8>,
	/// Bare PPS NAL unit (no Annex-B start code).
	pps_bare: Vec<u8>,
	/// Packed header kinds accepted by the driver.
	packed: u32,
	/// The driver's NV12 image format, which [`Encoder::encode_nv12`] uploads through; `None` when it has none.
	nv12: Option<VAImageFormat>,
	/// Reference from the previous encoded frame: (recon index, pictures after the IDR).
	reference: Option<(usize, u32)>,

	counter: u32,
	/// IDR pictures coded so far, so two in a row carry different H.264 `idr_pic_id`s.
	idrs: u32,

	/// Set by a bitrate change, and cleared by the next frame, which asks the
	/// driver to restart its rate controller at the new target.
	reset_rate_control: bool,
	rate_control: RateControl,
	/// Set after any submit, sync, upload, or coded-buffer failure so the session is not reused.
	poisoned: bool,

	// Field declaration order defines Rust drop order:
	// coded buffer -> context -> surfaces (input, recon) -> VA config -> display.
	coded: EncCodedBuffer,
	context: Rc<Context>,
	input: Option<Surface<()>>,
	recon: Vec<Surface<()>>,
	_va_config: VaConfig,
	_display: Display,
}

impl Encoder {
	/// Opens [`Config::device`], or the first render node that encodes H.264 at the frame size,
	/// and sets up an encode session for `config`.
	///
	/// # Errors
	///
	/// Fails when the frame size is zero, odd, or outside the driver's [`Limits`];
	/// when `framerate` exceeds `u16::MAX`; when `bitrate` is zero or produces a
	/// zero-bit HRD buffer; when [`Config::qp`] is empty, exceeds 51, or ends at 0;
	/// when libva cannot be loaded; when the driver does not support packed SPS and
	/// PPS headers; or when the driver refuses the session.
	pub fn new(mut config: Config) -> anyhow::Result<Self> {
		validate_config(&config)?;
		let (device, display) = match config.device.take() {
			Some(device) => {
				let display = Display::open_drm_display(&device)
					.map_err(|e| anyhow::anyhow!("open DRM display {device:?}: {e:?}"))?;
				(device, display)
			}
			None => {
				crate::display::open_first(|display| probe(display, config.codec)?.check(config.width, config.height))
					.map_err(|e| {
					e.context(format!(
						"find a render node that encodes H.264 at {}x{}",
						config.width, config.height
					))
				})?
			}
		};
		config.device = Some(device);
		Self::open_with_display(config, display)
	}

	/// Sets up an encode session on an already opened `display`.
	pub(crate) fn open_with_display(config: Config, display: Display) -> anyhow::Result<Self> {
		validate_config(&config)?;
		let (width, height) = (config.width, config.height);
		let qp = quantizers(config.qp.as_ref())?;
		let codec = config.codec;
		let device = config.device.clone();

		let entrypoint = encode_entrypoint(&display)?;
		let rate_control = RateControl::pick(
			&display.query_vendor_string().unwrap_or_default(),
			config_attribute(&display, entrypoint, VAConfigAttribType::VAConfigAttribRateControl),
		);
		let wanted = REQUIRED_PACKED_HEADERS | VA_ENC_PACKED_HEADER_SLICE;
		let packed =
			config_attribute(&display, entrypoint, VAConfigAttribType::VAConfigAttribEncPackedHeaders) & wanted;
		if packed & REQUIRED_PACKED_HEADERS != REQUIRED_PACKED_HEADERS {
			anyhow::bail!(
				"the driver does not support required packed H.264 SPS/PPS headers (supported mask {packed:#x})"
			);
		}

		let attrs = vec![
			VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribRTFormat,
				value: VA_RT_FORMAT_YUV420,
			},
			VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribRateControl,
				value: rate_control.va(),
			},
			VAConfigAttrib {
				type_: VAConfigAttribType::VAConfigAttribEncPackedHeaders,
				value: packed,
			},
		];
		let mut va_config = display
			.create_config(attrs, VAProfile::VAProfileH264Main, entrypoint)
			.map_err(|e| anyhow::anyhow!("create VA config: {e:?}"))?;
		limits(&mut va_config)?.check(width, height)?;

		let (sps, pps) = build_sps_pps(&config)?;
		let SerializedParameterSets {
			sps_nal,
			pps_nal,
			sps_bare,
			pps_bare,
		} = serialize_parameter_sets(&sps, &pps)?;

		let size = (width, height);
		let context = display
			.create_context::<()>(&va_config, size.0, size.1, None, true)
			.map_err(|e| anyhow::anyhow!("create VA context: {e:?}"))?;

		let coded = context
			.create_enc_coded(coded_size(size)?)
			.map_err(|e| anyhow::anyhow!("create coded buffer: {e:?}"))?;

		let input = make_surface(&display, size)?;
		let nv12 = display
			.query_image_formats()
			.map_err(|e| anyhow::anyhow!("query image formats: {e:?}"))?
			.into_iter()
			.find(|format| format.fourcc == VA_FOURCC_NV12);
		let recon = vec![make_surface(&display, size)?, make_surface(&display, size)?];

		tracing::info!(
			"opened VA-API {codec:?} encoder on {:?}: {}x{} @ {}fps, {} bps, {:?} rate control, low power: {}",
			device,
			config.width,
			config.height,
			config.framerate,
			config.bitrate,
			rate_control,
			entrypoint == VAEntrypoint::VAEntrypointEncSliceLP,
		);
		Ok(Self {
			config,
			qp,
			sps,
			pps,
			sps_nal,
			pps_nal,
			sps_bare,
			pps_bare,
			packed,
			nv12,
			reference: None,
			counter: 0,
			idrs: 0,
			reset_rate_control: false,
			rate_control,
			poisoned: false,
			coded,
			context,
			input: Some(input),
			recon,
			_va_config: va_config,
			_display: display,
		})
	}

	/// Returns whether this encoder has been poisoned by a prior error and must be recreated.
	pub fn is_poisoned(&self) -> bool {
		self.poisoned
	}

	/// Returns the bare H.264 SPS NAL unit (without Annex-B start code).
	pub fn sps(&self) -> &[u8] {
		&self.sps_bare
	}

	/// Returns the bare H.264 PPS NAL unit (without Annex-B start code).
	pub fn pps(&self) -> &[u8] {
		&self.pps_bare
	}

	/// Encodes one tightly-packed NV12 frame, returning an Annex-B elementary stream.
	/// Every keyframe carries sequence headers. `keyframe` forces one.
	///
	/// # Errors
	///
	/// Fails when the encoder is poisoned, when `nv12` is shorter than a frame at
	/// the encoder's size, when the driver has no NV12 image format, when the
	/// upload or encode fails, when surface sync times out, or when the coded
	/// buffer is empty or reports overflow/corruption. Any upload-submit, encode,
	/// sync, or coded-output failure poisons the encoder.
	pub fn encode_nv12(&mut self, nv12: &[u8], keyframe: bool) -> anyhow::Result<Vec<u8>> {
		anyhow::ensure!(!self.poisoned, "encoder is poisoned after an earlier error");
		let format = self
			.nv12
			.ok_or_else(|| anyhow::anyhow!("driver has no NV12 image format"))?;
		let mut lent = self.lend_input();
		let Lent { encoder, input } = &mut lent;
		let input = input.as_mut().expect("input surface present");
		let image = prepare_nv12_image(format, input, encoder.config.width, encoder.config.height, nv12)?;
		if let Err(err) = image.put_with_timeout(encoder.config.sync_timeout) {
			encoder.poisoned = true;
			return Err(anyhow::anyhow!("put image: {err}"));
		}
		encoder.encode_surface(input, keyframe)
	}

	/// Changes [`Config::bitrate`], in bits per second, from the next frame on.
	///
	/// The rate control parameters go out with every frame, so this neither
	/// forces an IDR nor rebuilds the session; the next frame also asks the
	/// driver to reset its rate controller. It then converges over its window,
	/// [`RATE_CONTROL_WINDOW_MS`].
	///
	/// # Errors
	///
	/// Fails when the encoder is poisoned, for a bitrate of zero, or when the
	/// bitrate yields a zero-bit HRD buffer at the configured frame rate. On
	/// error the previous bitrate and reset flag are left unchanged.
	pub fn set_bitrate(&mut self, bitrate: u32) -> anyhow::Result<()> {
		anyhow::ensure!(!self.poisoned, "encoder is poisoned after an earlier error");
		validate_bitrate(bitrate, self.config.framerate)?;
		if bitrate != self.config.bitrate {
			self.reset_rate_control = true;
		}
		self.config.bitrate = bitrate;
		Ok(())
	}

	/// Returns how the bitrate is spent, picked at open from what the driver offers.
	pub fn rate_control(&self) -> RateControl {
		self.rate_control
	}

	/// Returns the configuration in effect, including a bitrate changed since opening and the render node picked when none was named.
	pub fn config(&self) -> &Config {
		&self.config
	}

	/// Lends out the input surface for one frame, which comes back when the loan drops, so a
	/// panic in the frame leaves the encoder whole.
	fn lend_input(&mut self) -> Lent<'_> {
		Lent {
			input: self.input.take(),
			encoder: self,
		}
	}

	/// Encodes the picture in `source`, which must be NV12 at the encoder's size.
	fn encode_surface<D: SurfaceMemoryDescriptor>(
		&mut self,
		source: &Surface<D>,
		keyframe: bool,
	) -> anyhow::Result<Vec<u8>> {
		let is_idr = keyframe || self.counter == u32::MAX || self.counter.is_multiple_of(self.config.gop.get());
		let (frame_count, reference) = if is_idr {
			(0, None)
		} else {
			(
				self.counter,
				self.reference.map(|(index, count)| Reference {
					surface: self.recon[index].id(),
					count,
				}),
			)
		};

		let recon_idx = (frame_count as usize) % self.recon.len();
		let info = PictureInfo {
			idr: is_idr,
			idr_id: self.idrs,
			count: frame_count,
			recon: self.recon[recon_idx].id(),
			reference,
			coded: &self.coded,
			bitrate: self.config.bitrate,
		};
		let buffers = h264_buffers(&self.sps, &self.pps, &self.sps_nal, &self.pps_nal, &info, self.packed)?;

		let mut picture = Picture::new(Rc::clone(&self.context), source);

		// VA-API spec buffer order: sequence, picture, slice, then packed headers,
		// then rate-control misc params.
		for buffer in buffers {
			picture.add_buffer(self.create(buffer)?);
		}

		let bits_per_second = self.config.bitrate;
		// libva reads a zero bound as unset. `new` refuses a ceiling of 0, and a
		// floor of 0 is no floor either way.
		let (min_qp, max_qp) = self.qp;
		let target_percentage = match self.rate_control {
			RateControl::Variable => 90,
			RateControl::Constant => 100,
		};
		let rc = EncMiscParameterRateControl::new(
			bits_per_second,
			target_percentage,
			RATE_CONTROL_WINDOW_MS,
			// libva reads an initial QP of 0, 0..=1's midpoint, as unset too.
			u32::from(min_qp.midpoint(max_qp).max(1)),
			u32::from(min_qp),
			0, // basic_unit_size
			// Do not let rate control drop a frame or add filler bits.
			RcFlags::new(u32::from(self.reset_rate_control), 1, 1, 0, 0, 0, 0, 0, 0),
			0, // icq_quality_factor
			u32::from(max_qp),
			0, // quality_factor
			0, // target_frame_size
		);
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::RateControl(rc)))?);
		// After the rate control parameters, which radeonsi reads as resetting the buffer.
		let hrd = validate_bitrate(bits_per_second, self.config.framerate)?;
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::Hrd(
			EncMiscParameterHRD::new(hrd, hrd),
		)))?);

		let framerate = EncMiscParameterFrameRate::new(
			u16::try_from(self.config.framerate).context("frame rate exceeds the VA-API numerator limit")?,
			0,
		);
		picture.add_buffer(self.create(BufferType::EncMiscParameter(EncMiscParameter::FrameRate(framerate)))?);

		let picture = match picture.begin() {
			Ok(picture) => picture,
			Err(e) => {
				self.poisoned = true;
				return Err(anyhow::anyhow!("picture begin: {e:?}"));
			}
		};
		let picture = match picture.render() {
			Ok(picture) => picture,
			Err((e, begun)) => {
				// Best-effort end so `vaDestroyContext` does not tear down an in-flight picture.
				begun.abort_end();
				self.poisoned = true;
				return Err(anyhow::anyhow!("picture render: {e:?}"));
			}
		};
		let picture = match picture.end() {
			Ok(picture) => picture,
			Err(e) => {
				self.poisoned = true;
				return Err(anyhow::anyhow!("picture end: {e:?}"));
			}
		};
		// Sync (PictureEnd -> PictureSync) so the source is no longer read and
		// the coded buffer is ready.
		if let Err((e, _)) = picture.sync_with_timeout(self.config.sync_timeout) {
			self.poisoned = true;
			return Err(anyhow::anyhow!("picture sync: {e}"));
		}

		// Read and validate the coded bitstream before advancing encoder state.
		let bitstream = match self.read_coded() {
			Ok(bitstream) => bitstream,
			Err(e) => {
				self.poisoned = true;
				return Err(e);
			}
		};

		self.reference = Some((recon_idx, frame_count));
		self.counter = frame_count.saturating_add(1);
		self.idrs = self.idrs.wrapping_add(u32::from(is_idr));
		self.reset_rate_control = false;
		Ok(bitstream)
	}

	fn create(&self, buffer: BufferType) -> anyhow::Result<crate::Buffer> {
		self.context
			.create_buffer(buffer)
			.map_err(|e| anyhow::anyhow!("create VA buffer: {e:?}"))
	}

	fn read_coded(&mut self) -> anyhow::Result<Vec<u8>> {
		let mapped = MappedCodedBuffer::new(&mut self.coded).map_err(|e| anyhow::anyhow!("map coded buffer: {e:?}"))?;
		concat_coded(mapped.iter().map(|segment| (segment.status, segment.buf)))
	}
}

/// Validates static encoder configuration before touching any device.
fn validate_config(config: &Config) -> anyhow::Result<()> {
	let (width, height) = (config.width, config.height);
	if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
		anyhow::bail!("a {width}x{height} frame, which 4:2:0 chroma needs nonzero and even");
	}
	if config.framerate > u32::from(u16::MAX) {
		anyhow::bail!("frame rate {} exceeds the VA-API numerator limit", config.framerate);
	}
	validate_bitrate(config.bitrate, config.framerate)?;
	quantizers(config.qp.as_ref())?;
	Ok(())
}

/// An [`Encoder`] with its input surface lent out, put back on drop.
struct Lent<'a> {
	encoder: &'a mut Encoder,
	input: Option<Surface<()>>,
}

impl Drop for Lent<'_> {
	fn drop(&mut self) {
		self.encoder.input = self.input.take();
	}
}

/// Joins the coded segments, refusing empty output or any driver error flag:
/// slice overflow, frame size overflow, or bad bitstream.
fn concat_coded<'a>(segments: impl IntoIterator<Item = (u32, &'a [u8])>) -> anyhow::Result<Vec<u8>> {
	let mut out = Vec::new();
	let mut saw_segment = false;
	for (status, buf) in segments {
		saw_segment = true;
		if status & VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK != 0 {
			anyhow::bail!("the coded picture overflowed its slice buffer");
		}
		if status & VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW != 0 {
			anyhow::bail!("the coded picture overflowed its maximum frame size");
		}
		if status & VA_CODED_BUF_STATUS_BAD_BITSTREAM != 0 {
			anyhow::bail!("the driver reported a bad or corrupt bitstream");
		}
		out.extend_from_slice(buf);
	}
	anyhow::ensure!(saw_segment && !out.is_empty(), "the coded picture is empty");
	Ok(out)
}

/// The frame sizes a driver encodes H.264 at, as [`probe`] reports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
	/// Smallest coded width in pixels.
	pub min_width: Option<u32>,
	/// Smallest coded height in pixels.
	pub min_height: Option<u32>,
	/// Largest coded width in pixels.
	pub max_width: Option<u32>,
	/// Largest coded height in pixels.
	pub max_height: Option<u32>,
	/// The multiple, across and down, a frame is rounded up to when it is coded.
	round: (u32, u32),
}

impl Limits {
	/// Checks that the driver encodes a `width` by `height` frame.
	///
	/// # Errors
	///
	/// Fails on rounding overflow or naming the bound that the frame breaks.
	pub fn check(&self, width: u32, height: u32) -> anyhow::Result<()> {
		let round = |size: u32, to: u32| {
			size.checked_next_multiple_of(to)
				.ok_or_else(|| anyhow::anyhow!("dimension {size} overflows when rounded to a multiple of {to}"))
		};
		let coded = (round(width, self.round.0)?, round(height, self.round.1)?);
		let at = match coded == (width, height) {
			true => String::new(),
			false => format!(" (coded {}x{})", coded.0, coded.1),
		};
		for (axis, size, min, max) in [
			("width", coded.0, self.min_width, self.max_width),
			("height", coded.1, self.min_height, self.max_height),
		] {
			if let Some(min) = min.filter(|&min| size < min) {
				anyhow::bail!("a {width}x{height} frame{at} is under the driver's minimum encode {axis} of {min}");
			}
			if let Some(max) = max.filter(|&max| size > max) {
				anyhow::bail!("a {width}x{height} frame{at} is over the driver's maximum encode {axis} of {max}");
			}
		}
		Ok(())
	}
}

/// Returns the frame sizes `display`'s driver encodes `codec` at, which is what [`Encoder::new`] checks of a render node.
///
/// # Errors
///
/// Fails when the driver offers neither the full nor the low-power Main
/// profile encode entrypoint for H.264, refuses an encode config for it, or
/// cannot be asked.
pub fn probe(display: &Display, codec: Codec) -> anyhow::Result<Limits> {
	let _ = codec;
	let entrypoint = encode_entrypoint(display)?;
	let attrs = vec![VAConfigAttrib {
		type_: VAConfigAttribType::VAConfigAttribRTFormat,
		value: VA_RT_FORMAT_YUV420,
	}];
	let mut va_config = display
		.create_config(attrs, VAProfile::VAProfileH264Main, entrypoint)
		.map_err(|e| anyhow::anyhow!("create H.264 encode config: {e:?}"))?;
	limits(&mut va_config)
}

/// Returns the [`Limits`] of `va_config`, an H.264 encode config.
fn limits(va_config: &mut VaConfig) -> anyhow::Result<Limits> {
	let mut bound = |type_: VASurfaceAttribType::Type| -> anyhow::Result<Option<u32>> {
		let values = va_config
			.query_surface_attributes_by_type(type_)
			.map_err(|e| anyhow::anyhow!("query H.264 encode surface attributes: {e:?}"))?;
		Ok(match values.first() {
			Some(&GenericValue::Integer(value)) => u32::try_from(value).ok().filter(|&value| value > 0),
			_ => None,
		})
	};
	Ok(Limits {
		min_width: bound(VASurfaceAttribType::VASurfaceAttribMinWidth)?,
		min_height: bound(VASurfaceAttribType::VASurfaceAttribMinHeight)?,
		max_width: bound(VASurfaceAttribType::VASurfaceAttribMaxWidth)?,
		max_height: bound(VASurfaceAttribType::VASurfaceAttribMaxHeight)?,
		round: (1, 1),
	})
}

/// Returns the entrypoint to encode H.264 with: the full one, or the low-power one where it is all there is.
fn encode_entrypoint(display: &Display) -> anyhow::Result<VAEntrypoint::Type> {
	let entrypoints = display
		.query_config_entrypoints(VAProfile::VAProfileH264Main)
		.map_err(|e| anyhow::anyhow!("query H.264 Main entrypoints: {e:?}"))?;
	[VAEntrypoint::VAEntrypointEncSlice, VAEntrypoint::VAEntrypointEncSliceLP]
		.into_iter()
		.find(|entrypoint| entrypoints.contains(entrypoint))
		.ok_or_else(|| anyhow::anyhow!("the device has no H.264 Main encode entrypoint"))
}

/// Returns the bits of attribute `type_` the driver offers for encoding H.264, or none when it does not say.
fn config_attribute(display: &Display, entrypoint: VAEntrypoint::Type, type_: VAConfigAttribType::Type) -> u32 {
	let mut attrs = [VAConfigAttrib { type_, value: 0 }];
	if display
		.get_config_attributes(VAProfile::VAProfileH264Main, entrypoint, &mut attrs)
		.is_err()
		|| attrs[0].value & VA_ATTRIB_NOT_SUPPORTED != 0
	{
		return 0;
	}
	attrs[0].value
}

/// Returns the lowest H.264 level, from 4 up, whose frame size, frame shape, and macroblock rate
/// cover the stream.
fn level(width: u32, height: u32, framerate: u32) -> Level {
	// H.264 Table A-1: (level, MaxMBPS, MaxFS).
	const LEVELS: [(Level, u64, u64); 8] = [
		(Level::L4, 245_760, 8_192),
		(Level::L4_2, 522_240, 8_704),
		(Level::L5, 589_824, 22_080),
		(Level::L5_1, 983_040, 36_864),
		(Level::L5_2, 2_073_600, 36_864),
		(Level::L6, 4_177_920, 139_264),
		(Level::L6_1, 8_355_840, 139_264),
		(Level::L6_2, 16_711_680, 139_264),
	];
	let (width_mbs, height_mbs) = (u64::from(width.div_ceil(16)), u64::from(height.div_ceil(16)));
	let frame = width_mbs.saturating_mul(height_mbs);
	let rate = frame.saturating_mul(u64::from(framerate.max(1)));
	// A.3.1 also bounds each side: PicWidthInMbs^2 and FrameHeightInMbs^2 <= 8 * MaxFS.
	let side = width_mbs.max(height_mbs);
	let side_sq = side.saturating_mul(side);
	LEVELS
		.into_iter()
		.find(|&(_, max_rate, max_frame)| {
			frame <= max_frame && side_sq <= max_frame.saturating_mul(8) && rate <= max_rate
		})
		.map(|(level, _, _)| level)
		.unwrap_or(Level::L6_2)
}

/// Returns the HRD buffer in bits for `bitrate`: [`HRD_FRAMES`] frames of it.
fn hrd_size(bitrate: u32, framerate: u32) -> u32 {
	(u64::from(bitrate) * u64::from(HRD_FRAMES) / u64::from(framerate.max(1))).min(u64::from(u32::MAX)) as u32
}

/// Returns the coded buffer size in bytes for a `size` picture: three bytes per
/// macroblock-aligned pixel plus 64 KiB of headers.
fn coded_size(size: (u32, u32)) -> anyhow::Result<usize> {
	let macroblocks = |n: u32| n.checked_next_multiple_of(16).and_then(|n| usize::try_from(n).ok());
	macroblocks(size.0)
		.zip(macroblocks(size.1))
		.and_then(|(width, height)| width.checked_mul(height)?.checked_mul(3)?.checked_add(1 << 16))
		.ok_or_else(|| anyhow::anyhow!("no coded buffer holds a {}x{} picture", size.0, size.1))
}

/// Allocate one NV12 encode surface.
fn make_surface(display: &Display, (width, height): (u32, u32)) -> anyhow::Result<Surface<()>> {
	let mut surfaces = display
		.create_surfaces::<()>(
			VA_RT_FORMAT_YUV420,
			Some(VA_FOURCC_NV12),
			width,
			height,
			Some(UsageHint::USAGE_HINT_ENCODER),
			vec![()],
		)
		.map_err(|e| anyhow::anyhow!("create surface: {e:?}"))?;
	surfaces.pop().ok_or_else(|| anyhow::anyhow!("no surface created"))
}

/// Allocates and fills an uninitialized NV12 `ImageMut` with tightly-packed NV12
/// pixel data without ever materializing `&mut [u8]` over uninitialized memory.
fn prepare_nv12_image<'a>(
	format: VAImageFormat,
	surface: &'a mut Surface<()>,
	width: u32,
	height: u32,
	data: &[u8],
) -> anyhow::Result<ImageMut<'a>> {
	let w = usize::try_from(width).context("width exceeds usize")?;
	let h = usize::try_from(height).context("height exceeds usize")?;
	let luma = w
		.checked_mul(h)
		.ok_or_else(|| anyhow::anyhow!("NV12 luma size overflow for {width}x{height}"))?;
	let chroma = w
		.checked_mul(h / 2)
		.ok_or_else(|| anyhow::anyhow!("NV12 chroma size overflow for {width}x{height}"))?;
	let expected = luma
		.checked_add(chroma)
		.ok_or_else(|| anyhow::anyhow!("NV12 frame size overflow for {width}x{height}"))?;
	if data.len() < expected {
		anyhow::bail!("NV12 frame is {} bytes, {width}x{height} needs {expected}", data.len());
	}

	let mut image =
		ImageMut::create_uninitialized(surface, format).map_err(|e| anyhow::anyhow!("create image: {e:?}"))?;
	let va_image = *image.image();
	anyhow::ensure!(
		va_image.num_planes >= 2,
		"NV12 VA image has {} planes, need at least 2",
		va_image.num_planes
	);
	let dest: &mut [MaybeUninit<u8>] = image.as_uninit_mut();
	let planes = [(&data[..luma], h), (&data[luma..expected], h / 2)];
	for (plane, (src, rows)) in planes.into_iter().enumerate() {
		let offset = usize::try_from(va_image.offsets[plane]).context("image plane offset exceeds usize")?;
		let pitch = usize::try_from(va_image.pitches[plane]).context("image plane pitch exceeds usize")?;
		fill_plane(dest, offset, pitch, src, w, rows)?;
	}
	Ok(image)
}

/// Copies `rows` rows of `width` bytes from tightly packed `src` into the
/// possibly uninitialized image plane at `offset` with `pitch` bytes per row,
/// failing when the plane does not hold them.
fn fill_plane(
	dst: &mut [MaybeUninit<u8>],
	offset: usize,
	pitch: usize,
	src: &[u8],
	width: usize,
	rows: usize,
) -> anyhow::Result<()> {
	if rows == 0 || width == 0 {
		return Ok(());
	}
	// The last row needs only `width` bytes, not a whole pitch.
	let end = (rows - 1)
		.checked_mul(pitch)
		.and_then(|start| start.checked_add(offset)?.checked_add(width));
	if pitch < width || end.is_none_or(|end| end > dst.len()) {
		anyhow::bail!("VA image plane (offset {offset}, pitch {pitch}) does not hold {rows} rows of {width} bytes");
	}
	let src_needed = rows
		.checked_mul(width)
		.ok_or_else(|| anyhow::anyhow!("source plane size overflow"))?;
	anyhow::ensure!(src.len() >= src_needed, "source plane is too short");
	for (row, src_row) in src.chunks_exact(width).take(rows).enumerate() {
		let start = offset + row * pitch;
		for (dst_byte, &src_byte) in dst[start..start + width].iter_mut().zip(src_row) {
			dst_byte.write(src_byte);
		}
	}
	Ok(())
}

/// Build the SPS/PPS for a low-latency IPPP stream. Ported from
/// discord/cros-codecs `LowDelayH264Delegate::new_sequence` (BSD-3-Clause).
fn build_sps_pps(config: &Config) -> anyhow::Result<(Sps, Pps)> {
	let (primaries, transfer, matrix) = config.color.vui();
	let vui = Vui {
		aspect_ratio: Some(AspectRatio {
			idc: 1, // 1:1, square samples (Table E-1)
			sar_width: 0,
			sar_height: 0,
		}),
		overscan_appropriate: None,
		video_signal: Some(VideoSignal {
			video_format: 5, // unspecified, what a decoder infers when it is absent
			full_range: config.color.full_range,
			colour: Some(Colour {
				primaries,
				transfer,
				matrix,
			}),
		}),
		chroma_loc: None,
		timing: Some(Timing {
			num_units_in_tick: 1,
			// A frame rate of 0 (unknown) writes 1, since a zero time_scale is invalid.
			time_scale: config
				.framerate
				.max(1)
				.checked_mul(2)
				.context("H.264 time scale overflow")?,
			fixed_frame_rate: false,
		}),
		nal_hrd: None,
		vcl_hrd: None,
		low_delay_hrd: false,
		pic_struct_present: false,
		// E.2.1 restriction fields matching what VAEncSequenceParameterBufferH264
		// carries (max_bytes_per_pic_denom and max_bits_per_mb_denom have no VA
		// field, so drivers such as radeonsi emit 0 for both).
		restriction: Some(Restriction {
			motion_vectors_over_pic_boundaries: true,
			max_bytes_per_pic_denom: 0,
			max_bits_per_mb_denom: 0,
			log2_max_mv_length_horizontal: 16,
			log2_max_mv_length_vertical: 16,
			max_num_reorder_frames: 0,
			max_dec_frame_buffering: 1,
		}),
	};
	let sps = SpsBuilder::new(Profile::Main, level(config.width, config.height, config.framerate))
		.log2_max_frame_num(LIMIT.ilog2() as u8)
		.pic_order_cnt(PicOrderCnt::Lsb {
			log2_max_lsb: (LIMIT * 2).ilog2() as u8,
		})
		.max_num_ref_frames(1)
		.resolution(config.width, config.height)
		.vui(vui)
		.build()
		.context("build the SPS")?;

	let pps = PpsBuilder::new(&sps)
		.entropy_coding_mode(true)
		.deblocking_filter_control_present(true)
		.build()
		.context("build the PPS")?;

	Ok((sps, pps))
}

struct SerializedParameterSets {
	sps_nal: Vec<u8>,
	pps_nal: Vec<u8>,
	sps_bare: Vec<u8>,
	pps_bare: Vec<u8>,
}

/// Serializes SPS and PPS once into both Annex-B (with start code) and bare NAL forms.
fn serialize_parameter_sets(sps: &Sps, pps: &Pps) -> anyhow::Result<SerializedParameterSets> {
	let mut sps_nal = Vec::new();
	sps.write(3, &mut sps_nal).context("write the SPS")?;
	let mut pps_nal = Vec::new();
	pps.write(3, &mut pps_nal).context("write the PPS")?;
	let sps_bare = strip_annex_b_start_code(&sps_nal, "SPS")?;
	let pps_bare = strip_annex_b_start_code(&pps_nal, "PPS")?;
	Ok(SerializedParameterSets {
		sps_nal,
		pps_nal,
		sps_bare,
		pps_bare,
	})
}

/// Returns the parameter buffers of one H.264 picture, then the packed headers
/// the driver takes: the SPS and PPS on an IDR, and the slice header.
fn h264_buffers(
	sps: &Sps,
	pps: &Pps,
	sps_nal: &[u8],
	pps_nal: &[u8],
	picture: &PictureInfo<'_>,
	packed: u32,
) -> anyhow::Result<Vec<BufferType>> {
	let meta = FrameMeta::new(picture.count);
	let (slice_type, nal) = match picture.idr {
		true => (
			SliceType::I,
			NaluHeader {
				ref_idc: 3,
				type_: NaluType::SliceIdr,
			},
		),
		false => (
			SliceType::P,
			NaluHeader {
				ref_idc: 1,
				type_: NaluType::Slice,
			},
		),
	};
	let mut builder = SliceHeaderBuilder::new(sps, pps, slice_type)
		.frame_num(meta.frame_num)
		.pic_order_cnt_lsb(meta.poc % (LIMIT * 2));
	if picture.idr {
		// Only consecutive IDRs must differ.
		builder = builder.idr_pic_id(picture.idr_id % 2);
	}
	let header = builder.build(nal).context("build the slice header")?;
	let macroblocks = sps
		.width_mbs
		.checked_mul(sps.height_mbs)
		.ok_or_else(|| anyhow::anyhow!("macroblock count overflow"))?;
	let reference = picture
		.reference
		.map(|reference| (reference.surface, FrameMeta::new(reference.count)));

	let mut buffers = vec![
		build_enc_seq_param(sps, picture.bitrate, LIMIT, 0)?,
		build_enc_pic_param(pps, picture.coded, picture.recon, meta, picture.idr, reference)?,
		build_enc_slice_param(pps, &header, reference, macroblocks)?,
	];
	if picture.idr && packed & REQUIRED_PACKED_HEADERS == REQUIRED_PACKED_HEADERS {
		let sps_bits = sps_nal.len().checked_mul(8).context("SPS bit length overflow")?;
		let pps_bits = pps_nal.len().checked_mul(8).context("PPS bit length overflow")?;
		buffers.extend(packed_header(EncPackedHeaderType::Sequence, sps_nal, sps_bits)?);
		buffers.extend(packed_header(EncPackedHeaderType::Picture, pps_nal, pps_bits)?);
	}
	if packed & VA_ENC_PACKED_HEADER_SLICE != 0 {
		let mut out = Vec::new();
		let trailing = header
			.write(nal, sps, pps, &mut out)
			.context("write the slice header")?;
		// The slice data follows the header's last bit, not its padded last byte.
		let bits = out
			.len()
			.checked_mul(8)
			.and_then(|total| total.checked_sub(usize::from(trailing)))
			.context("slice header bit length overflow")?;
		buffers.extend(packed_header(EncPackedHeaderType::Slice, &out, bits)?);
	}
	Ok(buffers)
}

fn build_invalid_pic() -> PictureH264 {
	PictureH264::new(VA_INVALID_ID, 0, VA_PICTURE_H264_INVALID, 0, 0)
}

fn build_h264_pic(surface_id: u32, meta: FrameMeta) -> anyhow::Result<PictureH264> {
	let poc = meta.poc.cast_signed();
	Ok(PictureH264::new(
		surface_id,
		meta.frame_num,
		VA_PICTURE_H264_SHORT_TERM_REFERENCE,
		poc,
		poc,
	))
}

/// Ported from cros-codecs `build_enc_seq_param` (BSD-3-Clause).
fn build_enc_seq_param(
	sps: &Sps,
	bits_per_second: u32,
	intra_period: u32,
	ip_period: u32,
) -> anyhow::Result<BufferType> {
	let PicOrderCnt::Lsb { log2_max_lsb } = sps.pic_order_cnt else {
		anyhow::bail!("unexpected picture order count type");
	};
	let seq_fields = H264EncSeqFields::new(
		1, // chroma_format_idc: 4:2:0
		1, // frame_mbs_only_flag
		0, // mb_adaptive_frame_field_flag
		u32::from(sps.scaling.is_some()),
		u32::from(sps.direct_8x8_inference),
		u32::from(
			sps.log2_max_frame_num
				.checked_sub(4)
				.context("invalid log2_max_frame_num")?,
		),
		0, // pic_order_cnt_type
		u32::from(
			log2_max_lsb
				.checked_sub(4)
				.context("invalid log2_max_pic_order_cnt_lsb")?,
		),
		0, // delta_pic_order_always_zero_flag
	);

	// VA takes the offsets in 4:2:0 crop units, two luma samples each.
	let frame_crop = sps
		.crop
		.map(|crop| H264EncFrameCropOffsets::new(crop.left / 2, crop.right / 2, crop.top / 2, crop.bottom / 2));

	let vui = sps.vui.as_ref();
	let aspect_ratio = vui.and_then(|vui| vui.aspect_ratio);
	let timing = vui.and_then(|vui| vui.timing);
	let restriction = vui.and_then(|vui| vui.restriction);
	let vui_fields = vui.map(|vui| {
		H264VuiFields::new(
			u32::from(aspect_ratio.is_some()),
			u32::from(timing.is_some()),
			u32::from(restriction.is_some()),
			restriction.map_or(0, |r| u32::from(r.log2_max_mv_length_horizontal)),
			restriction.map_or(0, |r| u32::from(r.log2_max_mv_length_vertical)),
			u32::from(timing.is_some_and(|t| t.fixed_frame_rate)),
			u32::from(vui.low_delay_hrd),
			u32::from(restriction.is_some_and(|r| r.motion_vectors_over_pic_boundaries)),
		)
	});

	Ok(BufferType::EncSequenceParameter(EncSequenceParameter::H264(
		EncSequenceParameterBufferH264::new(
			sps.id,
			sps.level.value(),
			intra_period,
			intra_period,
			ip_period,
			bits_per_second,
			u32::from(sps.max_num_ref_frames),
			u16::try_from(sps.width_mbs).context("picture width in macroblocks exceeds u16")?,
			u16::try_from(sps.height_mbs).context("picture height in macroblocks exceeds u16")?,
			&seq_fields,
			0, // bit_depth_luma_minus8
			0, // bit_depth_chroma_minus8
			0,
			0,
			0,
			[0; 256],
			frame_crop,
			vui_fields,
			aspect_ratio.map_or(0, |a| a.idc),
			aspect_ratio.map_or(0, |a| u32::from(a.sar_width)),
			aspect_ratio.map_or(0, |a| u32::from(a.sar_height)),
			timing.map_or(0, |t| t.num_units_in_tick),
			timing.map_or(0, |t| t.time_scale),
		),
	)))
}

/// Ported from cros-codecs `build_enc_pic_param` (BSD-3-Clause).
fn build_enc_pic_param(
	pps: &Pps,
	coded: &EncCodedBuffer,
	recon_id: u32,
	meta: FrameMeta,
	is_idr: bool,
	reference: Option<(u32, FrameMeta)>,
) -> anyhow::Result<BufferType> {
	let pic_fields = H264EncPicFields::new(
		u32::from(is_idr),
		1, // reference_pic_flag: this frame is a short-term reference
		u32::from(pps.entropy_coding_mode),
		u32::from(pps.weighted_pred),
		u32::from(pps.weighted_bipred_idc),
		u32::from(pps.constrained_intra_pred),
		u32::from(pps.transform_8x8_mode),
		u32::from(pps.deblocking_filter_control_present),
		u32::from(pps.redundant_pic_cnt_present),
		0,
		u32::from(pps.scaling.is_some()),
	);

	let curr_pic = build_h264_pic(recon_id, meta)?;
	let mut reference_frames: [PictureH264; 16] = std::array::from_fn(|_| build_invalid_pic());
	if let Some((id, m)) = reference {
		reference_frames[0] = build_h264_pic(id, m)?;
	}

	Ok(BufferType::EncPictureParameter(EncPictureParameter::H264(
		EncPictureParameterBufferH264::new(
			curr_pic,
			reference_frames,
			coded.id(),
			pps.id,
			pps.sps_id,
			0,
			u16::try_from(meta.frame_num).context("frame_num exceeds u16")?,
			u8::try_from(pps.pic_init_qp).context("pic_init_qp exceeds u8")?,
			pps.num_ref_idx_l0_default_active
				.checked_sub(1)
				.context("invalid num_ref_idx_l0_default_active")?,
			pps.num_ref_idx_l1_default_active
				.checked_sub(1)
				.context("invalid num_ref_idx_l1_default_active")?,
			i8::try_from(pps.chroma_qp_index_offset).context("chroma_qp_index_offset exceeds i8")?,
			i8::try_from(pps.second_chroma_qp_index_offset).context("second_chroma_qp_index_offset exceeds i8")?,
			&pic_fields,
		),
	)))
}

/// Ported from cros-codecs `build_enc_slice_param` (BSD-3-Clause), simplified for
/// IPPP (no weighted prediction, single reference in list 0).
fn build_enc_slice_param(
	pps: &Pps,
	header: &SliceHeader,
	reference: Option<(u32, FrameMeta)>,
	num_macroblocks: u32,
) -> anyhow::Result<BufferType> {
	let mut ref_pic_list_0: [PictureH264; 32] = std::array::from_fn(|_| build_invalid_pic());
	if let Some((id, m)) = reference {
		ref_pic_list_0[0] = build_h264_pic(id, m)?;
	}
	let ref_pic_list_1: [PictureH264; 32] = std::array::from_fn(|_| build_invalid_pic());

	let override_counts =
		header.slice_type == SliceType::P && header.num_ref_idx_l0_active != pps.num_ref_idx_l0_default_active;
	let (l0, l1) = match override_counts {
		true => (header.num_ref_idx_l0_active, header.num_ref_idx_l1_active),
		false => (pps.num_ref_idx_l0_default_active, pps.num_ref_idx_l1_default_active),
	};
	let slice_qp_delta = header
		.slice_qp
		.checked_sub(pps.pic_init_qp)
		.context("slice_qp_delta overflow")?;

	Ok(BufferType::EncSliceParameter(EncSliceParameter::H264(
		EncSliceParameterBufferH264::new(
			header.first_mb_in_slice,
			num_macroblocks,
			VA_INVALID_ID,
			header.slice_type_raw % 5,
			pps.id,
			u16::try_from(header.idr_pic_id.unwrap_or(0)).context("idr_pic_id exceeds u16")?,
			u16::try_from(header.pic_order_cnt_lsb).context("pic_order_cnt_lsb exceeds u16")?,
			header.delta_pic_order_cnt_bottom,
			header.delta_pic_order_cnt,
			u8::from(header.direct_spatial_mv_pred),
			u8::from(override_counts),
			l0.saturating_sub(1),
			l1.saturating_sub(1),
			ref_pic_list_0,
			ref_pic_list_1,
			0,
			0,
			0,
			[0i16; 32],
			[0i16; 32],
			0,
			[[0i16; 2]; 32],
			[[0i16; 2]; 32],
			0,
			[0i16; 32],
			[0i16; 32],
			0,
			[[0i16; 2]; 32],
			[[0i16; 2]; 32],
			header.cabac_init_idc,
			i8::try_from(slice_qp_delta).context("slice_qp_delta exceeds i8")?,
			header.disable_deblocking_filter_idc,
			i8::try_from(header.slice_alpha_c0_offset_div2).context("slice_alpha_c0_offset_div2 exceeds i8")?,
			i8::try_from(header.slice_beta_offset_div2).context("slice_beta_offset_div2 exceeds i8")?,
		),
	)))
}

/// Returns the parameter and data buffers for a complete packed header, including any emulation prevention.
fn packed_header(kind: EncPackedHeaderType, data: &[u8], bits: usize) -> anyhow::Result<[BufferType; 2]> {
	let bit_length = u32::try_from(bits).context("packed header bit length exceeds u32")?;
	let param = BufferType::EncPackedHeaderParameter(EncPackedHeaderParameter::new(kind, bit_length, true));
	let payload = BufferType::EncPackedHeaderData(data.to_vec());
	Ok([param, payload])
}

#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use std::path::PathBuf;

	use super::*;
	use crate::testing::{ffmpeg_decode, nv12_frame};

	const WIDTH: u32 = 640;
	const HEIGHT: u32 = 480;

	fn config() -> Config {
		crate::testing::encode_config(WIDTH, HEIGHT, 2_000_000, 30)
	}

	/// Opens an encoder for `config`, on the node under test unless it names one.
	fn encoder(config: Config) -> Encoder {
		Encoder::new(Config {
			device: config.device.clone().or_else(|| Some(crate::testing::device())),
			..config
		})
		.expect("open the VA-API encoder")
	}

	/// Returns the peak signal-to-noise ratio of the luma planes, in dB.
	fn luma_psnr(a: &[u8], b: &[u8], width: u32, height: u32) -> f64 {
		let len = (width * height) as usize;
		let mse = a[..len]
			.iter()
			.zip(&b[..len])
			.map(|(&x, &y)| (x as f64 - y as f64).powi(2))
			.sum::<f64>()
			/ len as f64;
		10.0 * (255.0f64.powi(2) / mse.max(1e-9)).log10()
	}

	/// Splits an Annex-B stream into bare NAL units (without start codes).
	fn split_annex_b(stream: &[u8]) -> Vec<&[u8]> {
		let mut starts = Vec::new();
		let mut i = 0;
		while i + 3 <= stream.len() {
			if i + 4 <= stream.len() && stream[i..i + 4] == [0, 0, 0, 1] {
				starts.push((i, i + 4));
				i += 4;
			} else if stream[i..i + 3] == [0, 0, 1] {
				starts.push((i, i + 3));
				i += 3;
			} else {
				i += 1;
			}
		}
		let mut nals = Vec::with_capacity(starts.len());
		for idx in 0..starts.len() {
			let data_start = starts[idx].1;
			let data_end = starts.get(idx + 1).map_or(stream.len(), |&(s, _)| s);
			nals.push(&stream[data_start..data_end]);
		}
		nals
	}

	/// Returns the NAL unit types in an Annex-B access unit.
	fn nal_types(unit: &[u8]) -> Vec<u8> {
		split_annex_b(unit)
			.into_iter()
			.filter_map(|nal| nal.first().map(|b| b & 0x1f))
			.collect()
	}

	/// Asks ffprobe for the stream properties in `entries`.
	fn ffprobe(stream: &[u8], entries: &str) -> Option<String> {
		let path = crate::testing::temp_path(Codec::H264);
		std::fs::write(&path, stream).expect("write the elementary stream");
		let output = std::process::Command::new("ffprobe")
			.args(["-v", "error", "-show_entries", entries, "-of", "csv=p=0"])
			.arg(&path)
			.output()
			.ok();
		let _ = std::fs::remove_file(&path);
		Some(String::from_utf8(output?.stdout).ok()?.trim().to_string())
	}

	#[test]
	fn rejects_frame_rates_larger_than_va_api_can_represent() {
		let config = Config {
			framerate: u32::from(u16::MAX) + 1,
			..config()
		};
		assert!(Encoder::new(config)
			.err()
			.is_some_and(|error| error.to_string().contains("numerator")));
	}

	#[test]
	fn rejects_zero_bitrate_and_zero_hrd_combinations() {
		for (bitrate, framerate) in [(0, 30), (1, 30), (10, 60)] {
			let err = Encoder::new(Config {
				bitrate,
				framerate,
				..config()
			})
			.err()
			.expect("invalid bitrate/framerate must be refused");
			let msg = err.to_string();
			assert!(
				msg.contains("bitrate") || msg.contains("HRD"),
				"{bitrate}@{framerate}: {msg}"
			);
		}
	}

	#[test]
	fn rejects_overflowing_h264_time_scale() {
		let config = Config {
			framerate: u32::MAX,
			..config()
		};
		assert!(build_sps_pps(&config).is_err());
	}

	#[test]
	fn level_selection_does_not_overflow_for_large_dimensions() {
		assert_eq!(level(u32::MAX, u32::MAX, u32::MAX), Level::L6_2);
	}

	#[test]
	fn sps_and_pps_strip_start_codes_and_reject_invalid_input() {
		let (sps, pps) = build_sps_pps(&config()).expect("build SPS/PPS");
		let SerializedParameterSets { sps_bare, pps_bare, .. } =
			serialize_parameter_sets(&sps, &pps).expect("serialize parameter sets");
		assert_eq!(sps_bare.first().copied(), Some(0x67));
		assert_eq!(pps_bare.first().copied(), Some(0x68));
		assert!(strip_annex_b_start_code(&[0, 0, 1, 0x67], "SPS").is_err());
		assert!(strip_annex_b_start_code(&[0, 0, 0, 1], "SPS").is_err());
	}

	#[test]
	fn a_truncated_or_corrupt_picture_is_refused() {
		let joined = concat_coded([(0, &[1, 2][..]), (0, &[3][..])]).expect("no overflow");
		assert_eq!(joined, [1, 2, 3]);

		for flag in [
			VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK,
			VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW,
			VA_CODED_BUF_STATUS_BAD_BITSTREAM,
		] {
			for statuses in [[flag, 0], [0, flag | 1]] {
				let segments = statuses.into_iter().zip([&[1u8][..], &[2u8][..]]);
				concat_coded(segments).expect_err("error status flag must be refused");
			}
		}

		// Empty coded output (0 segments or 0-byte segments) is refused.
		concat_coded(std::iter::empty::<(u32, &[u8])>()).expect_err("zero segments must be refused");
		concat_coded([(0, &[][..])]).expect_err("zero-byte segment must be refused");
	}

	#[test]
	fn a_plane_fills_up_to_its_last_byte_and_no_further() {
		let src = [1, 2, 3, 4, 5, 6];
		// Three rows of two bytes at a pitch of four, starting at offset one:
		// the last row ends at byte 1 + 2 * 4 + 2 = 11.
		let mut tight = [MaybeUninit::uninit(); 11];
		fill_plane(&mut tight, 1, 4, &src, 2, 3).expect("the last row fits");
		// SAFETY: `fill_plane` wrote all 6 bytes at offsets 1, 2, 5, 6, 9, and 10.
		assert_eq!(unsafe { tight[1].assume_init() }, 1);
		// SAFETY: initialized by `fill_plane` above.
		assert_eq!(unsafe { tight[2].assume_init() }, 2);
		// SAFETY: initialized by `fill_plane` above.
		assert_eq!(unsafe { tight[5].assume_init() }, 3);
		// SAFETY: initialized by `fill_plane` above.
		assert_eq!(unsafe { tight[6].assume_init() }, 4);
		// SAFETY: initialized by `fill_plane` above.
		assert_eq!(unsafe { tight[9].assume_init() }, 5);
		// SAFETY: initialized by `fill_plane` above.
		assert_eq!(unsafe { tight[10].assume_init() }, 6);

		assert!(
			fill_plane(&mut [MaybeUninit::uninit(); 10], 1, 4, &src, 2, 3).is_err(),
			"a byte short"
		);
		assert!(
			fill_plane(&mut [MaybeUninit::uninit(); 16], 0, 1, &src, 2, 3).is_err(),
			"a pitch narrower than a row"
		);
		assert!(
			fill_plane(&mut [MaybeUninit::uninit(); 4], 0, usize::MAX, &src, 2, 3).is_err(),
			"a pitch that overflows"
		);
		fill_plane(&mut [], 0, 4, &[], 2, 0).expect("no rows need no room");
	}

	#[test]
	fn limits_check_the_coded_size_against_each_bound() {
		let limits = Limits {
			min_width: Some(384),
			min_height: None,
			max_width: Some(4096),
			max_height: Some(2304),
			round: (64, 16),
		};
		for (width, height) in [(384, 2), (322, 2304), (4096, 128)] {
			limits.check(width, height).expect("inside every bound");
		}
		for (width, height, named) in [
			(320, 240, "minimum encode width of 384"),
			(4098, 240, "maximum encode width of 4096"),
			(640, 2306, "maximum encode height of 2304"),
		] {
			let err = limits.check(width, height).expect_err("outside a bound");
			assert!(err.to_string().contains(named), "{width}x{height}: {err:#}");
		}
		// Overflowing rounding must error rather than clamping to u32::MAX.
		let err = limits.check(u32::MAX - 1, 240).expect_err("rounding overflow");
		assert!(err.to_string().contains("overflows"), "{err:#}");

		let unknown = Limits {
			min_width: None,
			min_height: None,
			max_width: None,
			max_height: None,
			round: (1, 1),
		};
		unknown.check(2, 2).expect("no bound to break");
		unknown.check(u32::MAX, u32::MAX).expect("no bound to break");
	}

	#[test]
	fn an_odd_or_empty_size_is_refused() {
		for (width, height) in [(641, 480), (640, 479), (0, 480), (640, 0)] {
			let err = Encoder::new(Config {
				width,
				height,
				..config()
			})
			.err()
			.expect("refused");
			assert!(err.to_string().contains("even"), "{width}x{height}: {err:#}");
		}
	}

	#[test]
	fn an_invalid_qp_range_is_refused() {
		for qp in [30..=52, RangeInclusive::new(34, 30), 0..=0] {
			let err = Encoder::new(Config {
				qp: Some(qp.clone()),
				..config()
			})
			.err()
			.expect("refused");
			assert!(err.to_string().contains("QP range"), "{qp:?}: {err:#}");
		}
	}

	#[test]
	fn the_level_covers_the_frame_size_and_rate() {
		assert_eq!(level(320, 240, 30), Level::L4);
		assert_eq!(level(1920, 1080, 30), Level::L4);
		assert_eq!(level(1920, 1080, 60), Level::L4_2);
		assert_eq!(level(2560, 1440, 30), Level::L5);
		assert_eq!(level(3840, 2160, 30), Level::L5_1);
		assert_eq!(level(3840, 2160, 60), Level::L5_2);
		// 4080 macroblocks fit level 4's MaxFS, but 272 macroblocks across do not.
		assert_eq!(level(4352, 240, 30), Level::L5);
	}

	#[test]
	fn an_unknown_framerate_still_builds_the_parameter_sets() {
		build_sps_pps(&Config {
			framerate: 0,
			..config()
		})
		.expect("build the SPS and PPS for framerate 0");
	}

	#[test]
	#[ignore = "requires a VA-API render node"]
	fn the_render_node_is_found_or_named() {
		let encoder = Encoder::new(config()).expect("open the VA-API encoder");
		let device = encoder.config().device.clone().expect("the picked node is recorded");
		let display = Display::open_drm_display(&device).expect("reopen the picked node");
		probe(&display, Codec::H264).expect("the picked node encodes H.264");

		let named = Config {
			device: Some(PathBuf::from("/dev/null")),
			..config()
		};
		assert!(
			Encoder::new(named).is_err(),
			"a named node that is not a render node was swapped for one that is"
		);
	}

	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn nv12_round_trips_through_a_software_decoder() {
		for (width, height) in [(WIDTH, HEIGHT), (852, 478)] {
			let mut encoder = encoder(Config {
				width,
				height,
				..config()
			});
			let mut stream = Vec::new();
			let mut frames = Vec::new();
			for step in 0..10 {
				let frame = nv12_frame(width, height, step);
				stream.extend(encoder.encode_nv12(&frame, false).expect("encode"));
				frames.push(frame);
			}
			let decoded = ffmpeg_decode(Codec::H264, &stream);
			let len = frames[0].len();
			assert_eq!(
				decoded.len(),
				len * frames.len(),
				"H.264 at {width}x{height}: ffmpeg decoded a different count or size"
			);
			for (index, frame) in frames.iter().enumerate() {
				let psnr = luma_psnr(frame, &decoded[index * len..], width, height);
				assert!(
					psnr > 35.0,
					"H.264 at {width}x{height}: picture {index} decoded at {psnr:.1} dB"
				);
			}
		}
	}

	#[test]
	#[ignore = "requires a VA-API render node"]
	fn exposed_sps_and_pps_match_the_first_idr() {
		for (width, height) in [(WIDTH, HEIGHT), (852, 478)] {
			let mut encoder = encoder(Config {
				width,
				height,
				..config()
			});
			let sps = encoder.sps().to_vec();
			let pps = encoder.pps().to_vec();
			assert_eq!(sps.first().copied(), Some(0x67));
			assert_eq!(pps.first().copied(), Some(0x68));

			let unit = encoder
				.encode_nv12(&nv12_frame(width, height, 0), true)
				.expect("encode");
			let nals = split_annex_b(&unit);
			let emitted_sps = nals
				.iter()
				.copied()
				.find(|nal| nal.first().is_some_and(|b| b & 0x1f == 7))
				.expect("IDR emits SPS");
			let emitted_pps = nals
				.iter()
				.copied()
				.find(|nal| nal.first().is_some_and(|b| b & 0x1f == 8))
				.expect("IDR emits PPS");
			assert_eq!(
				emitted_sps,
				sps.as_slice(),
				"{width}x{height}: exposed SPS must match emitted SPS"
			);
			assert_eq!(
				emitted_pps,
				pps.as_slice(),
				"{width}x{height}: exposed PPS must match emitted PPS"
			);
		}
	}

	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn sync_timeout_works_on_real_hardware() {
		let mut encoder = encoder(Config {
			sync_timeout: Some(Duration::from_secs(5)),
			..config()
		});
		let mut stream = Vec::new();
		for step in 0..5 {
			stream.extend(
				encoder
					.encode_nv12(&nv12_frame(WIDTH, HEIGHT, step), step == 0)
					.expect("encode with sync_timeout"),
			);
		}
		let decoded = ffmpeg_decode(Codec::H264, &stream);
		assert_eq!(decoded.len(), nv12_frame(WIDTH, HEIGHT, 0).len() * 5);
	}

	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn a_noise_keyframe_at_a_low_qp_decodes_whole() {
		let (width, height) = (1920, 1080);
		let mut seed = 0x2545_f491_u32;
		let noise: Vec<u8> = (0..width * height * 3 / 2)
			.map(|_| {
				seed ^= seed << 13;
				seed ^= seed >> 17;
				seed ^= seed << 5;
				seed as u8
			})
			.collect();
		let mut encoder = encoder(Config {
			qp: Some(1..=8),
			..crate::testing::encode_config(width, height, 2_000_000, 30)
		});
		let unit = encoder.encode_nv12(&noise, true).expect("encode");
		assert!(unit.len() > 2_000_000, "H.264: only {} bytes", unit.len());
		let decoded = ffmpeg_decode(Codec::H264, &unit);
		assert_eq!(decoded.len(), noise.len(), "H.264: ffmpeg decoded a different size");
		let psnr = luma_psnr(&noise, &decoded, width, height);
		assert!(psnr > 40.0, "H.264: decoded at {psnr:.1} dB");
	}

	#[test]
	#[ignore = "requires a VA-API render node and FFmpeg"]
	fn the_stream_is_labelled_with_its_color_space() {
		for (color, expected) in [
			(Color::BT601, "tv,smpte170m"),
			(Color::BT709, "tv,bt709"),
			(
				Color {
					full_range: true,
					..Color::BT709
				},
				"pc,bt709",
			),
		] {
			let mut encoder = encoder(Config { color, ..config() });
			let unit = encoder
				.encode_nv12(&nv12_frame(WIDTH, HEIGHT, 0), true)
				.expect("encode");
			let found = ffprobe(&unit, "stream=color_range,color_space").expect("run the FFmpeg tools");
			assert_eq!(found, expected);
		}
	}

	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_frame_under_the_minimum_width_is_refused_naming_it() {
		let display = crate::testing::display();
		let vendor = display.query_vendor_string().unwrap_or_default();
		let limits = probe(&display, Codec::H264).unwrap_or_else(|e| panic!("{vendor}: no H.264 encoder: {e:#}"));
		let min = limits.min_width.expect("the driver names a minimum width");
		let step = limits.round.0.max(2);
		let (under, over) = ((min - 1) / step * step, min.next_multiple_of(step) - step + 2);
		let named = |width| Config {
			width,
			device: Some(crate::testing::device()),
			..config()
		};
		if under > 0 {
			let err = Encoder::new(named(under))
				.err()
				.expect("a frame under the minimum is refused");
			let wanted = format!("minimum encode width of {min}");
			assert!(err.to_string().contains(&wanted), "H.264 {under} wide: {err:#}");
		}
		let mut encoder = Encoder::new(named(over)).unwrap_or_else(|e| panic!("H.264 {over} wide: {e:#}"));
		let frame = encoder.encode_nv12(&nv12_frame(over, HEIGHT, 0), true);
		assert!(!frame.expect("encode").is_empty(), "H.264 {over} wide coded nothing");
	}

	#[test]
	#[ignore = "requires a VA-API render node"]
	fn keyframes_follow_the_group_length() {
		let mut encoder = encoder(Config {
			gop: NonZeroU32::new(10).unwrap(),
			..config()
		});
		for step in 0..25 {
			let unit = encoder
				.encode_nv12(&nv12_frame(WIDTH, HEIGHT, step), false)
				.expect("encode");
			let types = nal_types(&unit);
			let idr = types.contains(&5);
			assert_eq!(idr, step % 10 == 0, "frame {step} has NAL types {types:?}");
			if idr {
				assert!(
					[7u8, 8].iter().all(|kind| types.contains(kind)),
					"an IDR carries its parameter sets: {types:?}"
				);
			}
		}
		for step in 0..=10 {
			let unit = encoder
				.encode_nv12(&nv12_frame(WIDTH, HEIGHT, step), step == 0)
				.expect("encode");
			assert_eq!(
				nal_types(&unit).contains(&5),
				step % 10 == 0,
				"frame {step} after the forced keyframe"
			);
		}
	}

	#[test]
	#[ignore = "requires a VA-API render node"]
	fn a_bitrate_change_takes_effect_without_a_keyframe() {
		let mut encoder = encoder(Config {
			gop: NonZeroU32::new(1_000).unwrap(),
			..config()
		});
		let frame = |step: u32| {
			let (w, h) = (WIDTH as usize, HEIGHT as usize);
			let mut frame = vec![128u8; w * h + w * h.div_ceil(2)];
			for y in 0..h {
				for x in 0..w {
					let (dx, dy) = (x as f64 - w as f64 / 2.0, y as f64 - h as f64 / 2.0);
					let phase = (dx * dx + dy * dy) * 0.002 + f64::from(step) * 0.5;
					frame[y * w + x] = (128.0 + 100.0 * phase.cos()) as u8;
				}
			}
			frame
		};
		let average = |encoder: &mut Encoder, from: u32| {
			let sizes: Vec<usize> = (from..from + 60)
				.map(|step| {
					let unit = encoder.encode_nv12(&frame(step), false).expect("encode");
					if step > 0 {
						assert!(!nal_types(&unit).contains(&5), "picture {step} is an IDR");
					}
					unit.len()
				})
				.collect();
			sizes[30..].iter().sum::<usize>() / 30
		};
		let within = |bytes: usize, bitrate: u32| {
			let target = bitrate as usize / 8 / 30;
			assert!(
				bytes * 4 <= target * 5,
				"at {bitrate} bps: {bytes} bytes per picture, the target is {target}"
			);
		};
		let high = average(&mut encoder, 0);
		within(high, 2_000_000);
		encoder.set_bitrate(250_000).expect("set the bitrate");
		assert_eq!(encoder.config().bitrate, 250_000);
		assert!(encoder.set_bitrate(0).is_err(), "a zero bitrate is refused");
		let low = average(&mut encoder, 60);
		within(low, 250_000);
		assert!(
			low * 3 < high,
			"the rate did not drop: {high} -> {low} bytes per picture"
		);
	}
}
