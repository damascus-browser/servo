/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};

use crate::dom::bindings::codegen::Bindings::VideoColorSpaceBinding::{
    VideoColorPrimaries, VideoColorSpaceInit, VideoColorSpaceMethods, VideoMatrixCoefficients,
    VideoTransferCharacteristics,
};
use crate::dom::bindings::codegen::Bindings::VideoFrameBinding::VideoPixelFormat;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::globalscope::GlobalScope;

/// The internal slots of a [`VideoColorSpace`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct ColorSpace {
    pub(crate) primaries: Option<VideoColorPrimaries>,
    pub(crate) transfer: Option<VideoTransferCharacteristics>,
    pub(crate) matrix: Option<VideoMatrixCoefficients>,
    pub(crate) full_range: Option<bool>,
}

impl ColorSpace {
    /// <https://w3c.github.io/webcodecs/#srgb-color-space>
    pub(crate) fn srgb() -> Self {
        Self {
            primaries: Some(VideoColorPrimaries::Bt709),
            transfer: Some(VideoTransferCharacteristics::Iec61966_2_1),
            matrix: Some(VideoMatrixCoefficients::Rgb),
            full_range: Some(true),
        }
    }

    /// <https://w3c.github.io/webcodecs/#rec709-color-space>
    pub(crate) fn rec709() -> Self {
        Self {
            primaries: Some(VideoColorPrimaries::Bt709),
            transfer: Some(VideoTransferCharacteristics::Bt709),
            matrix: Some(VideoMatrixCoefficients::Bt709),
            full_range: Some(false),
        }
    }

    /// <https://w3c.github.io/webcodecs/#videoframe-pick-color-space>
    pub(crate) fn pick(
        override_color_space: Option<&VideoColorSpaceInit>,
        format: VideoPixelFormat,
    ) -> Fallible<Self> {
        // Step 1. If overrideColorSpace is provided, return a new VideoColorSpace constructed
        // with overrideColorSpace.
        if let Some(init) = override_color_space {
            return Self::try_from(init);
        }
        // Step 2. If format is an RGB format return a new instance of the sRGB Color Space.
        // Step 3. Otherwise, return a new instance of the REC709 Color Space.
        Ok(Self::default_for_format(format))
    }

    pub(crate) fn default_for_format(format: VideoPixelFormat) -> Self {
        match format {
            VideoPixelFormat::RGBA |
            VideoPixelFormat::RGBX |
            VideoPixelFormat::BGRA |
            VideoPixelFormat::BGRX => Self::srgb(),
            _ => Self::rec709(),
        }
    }

    /// Converts the internal slots back to a `VideoColorSpaceInit`.
    pub(crate) fn to_init(self) -> VideoColorSpaceInit {
        VideoColorSpaceInit {
            primaries: self.primaries.map(|value| DOMString::from(value.as_str())),
            transfer: self.transfer.map(|value| DOMString::from(value.as_str())),
            matrix: self.matrix.map(|value| DOMString::from(value.as_str())),
            fullRange: self.full_range,
        }
    }
}

/// Converts a nullable string member of `VideoColorSpaceInit` to its enumeration type.
fn enumeration_member<T: Copy>(
    value: &Option<DOMString>,
    values: &[(&str, T)],
) -> Fallible<Option<T>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value.to_string();
    values
        .iter()
        .find(|(name, _)| *name == value)
        .map(|(_, variant)| Some(*variant))
        .ok_or_else(|| Error::Type(c"invalid enumeration value in VideoColorSpaceInit".to_owned()))
}

impl TryFrom<&VideoColorSpaceInit> for ColorSpace {
    type Error = Error;

    fn try_from(init: &VideoColorSpaceInit) -> Fallible<Self> {
        Ok(Self {
            primaries: enumeration_member(
                &init.primaries,
                &[
                    ("bt709", VideoColorPrimaries::Bt709),
                    ("bt470bg", VideoColorPrimaries::Bt470bg),
                    ("smpte170m", VideoColorPrimaries::Smpte170m),
                    ("bt2020", VideoColorPrimaries::Bt2020),
                    ("smpte432", VideoColorPrimaries::Smpte432),
                ],
            )?,
            transfer: enumeration_member(
                &init.transfer,
                &[
                    ("bt709", VideoTransferCharacteristics::Bt709),
                    ("smpte170m", VideoTransferCharacteristics::Smpte170m),
                    ("iec61966-2-1", VideoTransferCharacteristics::Iec61966_2_1),
                    ("linear", VideoTransferCharacteristics::Linear),
                    ("pq", VideoTransferCharacteristics::Pq),
                    ("hlg", VideoTransferCharacteristics::Hlg),
                ],
            )?,
            matrix: enumeration_member(
                &init.matrix,
                &[
                    ("rgb", VideoMatrixCoefficients::Rgb),
                    ("bt709", VideoMatrixCoefficients::Bt709),
                    ("bt470bg", VideoMatrixCoefficients::Bt470bg),
                    ("smpte170m", VideoMatrixCoefficients::Smpte170m),
                    ("bt2020-ncl", VideoMatrixCoefficients::Bt2020_ncl),
                ],
            )?,
            full_range: init.fullRange,
        })
    }
}

/// <https://w3c.github.io/webcodecs/#video-color-space-interface>
#[dom_struct]
pub(crate) struct VideoColorSpace {
    reflector_: Reflector,
    #[no_trace]
    #[ignore_malloc_size_of = "plain enums"]
    color_space: ColorSpace,
}

impl VideoColorSpace {
    fn new_inherited(color_space: ColorSpace) -> Self {
        Self {
            reflector_: Reflector::new(),
            color_space,
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        color_space: ColorSpace,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(color_space)),
            global,
            proto,
        )
    }

    pub(crate) fn color_space(&self) -> ColorSpace {
        self.color_space
    }
}

impl VideoColorSpaceMethods<crate::DomTypeHolder> for VideoColorSpace {
    /// <https://w3c.github.io/webcodecs/#dom-videocolorspace-videocolorspace>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &VideoColorSpaceInit,
    ) -> Fallible<DomRoot<Self>> {
        Ok(Self::new(cx, global, proto, ColorSpace::try_from(init)?))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videocolorspace-primaries>
    fn GetPrimaries(&self) -> Option<VideoColorPrimaries> {
        self.color_space.primaries
    }

    /// <https://w3c.github.io/webcodecs/#dom-videocolorspace-transfer>
    fn GetTransfer(&self) -> Option<VideoTransferCharacteristics> {
        self.color_space.transfer
    }

    /// <https://w3c.github.io/webcodecs/#dom-videocolorspace-matrix>
    fn GetMatrix(&self) -> Option<VideoMatrixCoefficients> {
        self.color_space.matrix
    }

    /// <https://w3c.github.io/webcodecs/#dom-videocolorspace-fullrange>
    fn GetFullRange(&self) -> Option<bool> {
        self.color_space.full_range
    }
}
