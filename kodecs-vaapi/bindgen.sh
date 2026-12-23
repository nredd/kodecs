#!/usr/bin/env bash
# Regenerates src/bindings/libva.rs from the headers of the libva release below,
# and LICENSE.libva from its license. Needs git, bindgen-cli, and rustfmt on the
# PATH (`nix develop --command nix shell nixpkgs#rust-bindgen --command
# ./bindgen.sh`). Bump the tag to move the bindings to a newer libva.
set -euo pipefail
cd "$(dirname "$0")"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tag=2.23.0
libva="$work/libva"
git clone --quiet --depth 1 --branch "$tag" https://github.com/intel/libva.git "$libva"
cp "$libva/COPYING" LICENSE.libva

# libva generates va_version.h from a template at build time, and installs
# va_drm.h beside va.h; stage both where `#include <va/...>` finds them.
mkdir -p "$work/va"
version() { sed -nE "s/^$1\s*=\s*([0-9]+).*/\1/p" "$libva/meson.build"; }
major=$(version va_api_major_version)
minor=$(version va_api_minor_version)
micro=$(version va_api_micro_version)
sed -e "s/@VA_API_MAJOR_VERSION@/$major/" -e "s/@VA_API_MINOR_VERSION@/$minor/" \
    -e "s/@VA_API_MICRO_VERSION@/$micro/" -e "s/@VA_API_VERSION@/$major.$minor.$micro/" \
    "$libva/va/va_version.h.in" >"$work/va/va_version.h"
cp "$libva/va/drm/va_drm.h" "$work/va/va_drm.h"

# Only what the H.264 encode crate names is generated, plus the types those pull in.
functions=(
    vaBeginPicture vaCreateBuffer vaCreateConfig vaCreateContext vaCreateImage vaCreateSurfaces
    vaDestroyBuffer vaDestroyConfig vaDestroyContext vaDestroyImage vaDestroySurfaces
    vaEndPicture vaErrorStr vaGetConfigAttributes vaGetDisplayDRM
    vaInitialize vaMapBuffer vaMaxNumEntrypoints vaMaxNumImageFormats vaPutImage
    vaQueryConfigEntrypoints vaQueryImageFormats vaQuerySurfaceAttributes vaQuerySurfaceStatus
    vaQueryVendorString vaRenderPicture vaSyncSurface vaTerminate vaUnmapBuffer
)
types=(
    VABufferID VABufferType VACodedBufferSegment VAConfigAttrib VAConfigAttribType
    VAConfigID VAContextID VADisplay VAEncMiscParameterBuffer VAEncMiscParameterFrameRate
    VAEncMiscParameterHRD VAEncMiscParameterRateControl VAEncMiscParameterType
    VAEncPackedHeaderParameterBuffer VAEncPackedHeaderType VAEncPictureParameterBufferH264
    VAEncSequenceParameterBufferH264 VAEncSliceParameterBufferH264
    VAEntrypoint VAGenericValue VAGenericValueType VAImage VAImageFormat
    VAPictureH264 VAProfile VAStatus VASurfaceAttrib VASurfaceAttribType VASurfaceID
    VASurfaceStatus
)
vars=(
    VA_ATTRIB_NOT_SUPPORTED
    VA_CODED_BUF_STATUS_BAD_BITSTREAM VA_CODED_BUF_STATUS_BITRATE_HIGH
    VA_CODED_BUF_STATUS_BITRATE_OVERFLOW VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW
    VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK
    VA_ENC_PACKED_HEADER_PICTURE VA_ENC_PACKED_HEADER_SEQUENCE VA_ENC_PACKED_HEADER_SLICE
    VA_FOURCC_NV12 VA_INVALID_ID VA_PICTURE_H264_INVALID VA_PICTURE_H264_SHORT_TERM_REFERENCE
    VA_PROGRESSIVE VA_RC_CBR VA_RC_VBR VA_RT_FORMAT_YUV420
    VA_STATUS_ERROR_INVALID_BUFFER VA_STATUS_ERROR_INVALID_IMAGE
    VA_STATUS_ERROR_INVALID_PARAMETER VA_STATUS_ERROR_OPERATION_FAILED VA_STATUS_SUCCESS
    VA_SURFACE_ATTRIB_SETTABLE VA_SURFACE_ATTRIB_USAGE_HINT_ENCODER
)
join() { local IFS='|'; echo "$*"; }

# `--dynamic-loading` emits a `Va` struct of function pointers that libloading
# resolves at runtime, rather than link-time externs, so libva is dlopen'd.
# `--dynamic-link-require-all` resolves every symbol at load, so a system libva
# older than these headers fails to load rather than panicking on the first
# call to a symbol it lacks. Freestanding, so the host's C library cannot change
# the output.
bindgen libva-wrapper.h \
    --rust-target 1.85 \
    --rust-edition 2021 \
    --no-layout-tests \
    --with-derive-default \
    --with-derive-eq \
    --constified-enum-module 'VA.*' \
    --allowlist-function "$(join "${functions[@]}")" \
    --allowlist-type "$(join "${types[@]}")" \
    --allowlist-var "$(join "${vars[@]}")" \
    --dynamic-loading Va \
    --dynamic-link-require-all \
    --output "$work/libva.rs" \
    -- -I"$libva" -I"$work" -ffreestanding --target=x86_64-unknown-linux-gnu

# bindgen bounds `Va::new` by `AsRef<OsStr>`, which libloading 0.9's
# `Library::new` no longer accepts.
grep -qF 'P: AsRef<::std::ffi::OsStr>,' "$work/libva.rs"
sed 's/P: AsRef<::std::ffi::OsStr>,$/P: ::libloading::AsFilename,/' "$work/libva.rs" >src/bindings/libva.rs
