// Copyright 2022 The ChromiumOS Authors
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bitflags::bitflags;

use crate::bindings;

bitflags! {
	/// Gives the driver a hint of intended usage to optimize allocation (e.g. tiling).
	#[derive(Debug, Clone, Copy)]
	pub struct UsageHint: u32 {
		/// Surface used by video encoder.
		const USAGE_HINT_ENCODER = bindings::VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER;
	}
}
