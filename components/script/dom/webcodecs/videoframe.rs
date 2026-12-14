/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use pixels::{Snapshot, SnapshotAlphaMode, SnapshotPixelFormat};
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::DOMRectReadOnlyBinding::DOMRectInit;
use crate::dom::bindings::codegen::Bindings::VideoColorSpaceBinding::VideoMatrixCoefficients;
use crate::dom::bindings::codegen::Bindings::VideoFrameBinding::{
    AlphaOption, PlaneLayout, VideoFrameConstructorInit, VideoFrameCopyToOptions,
    VideoFrameMetadata, VideoFrameMethods, VideoFrameSource as VideoFrameSourceUnion,
    VideoPixelFormat,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::domrectreadonly::DOMRectReadOnly;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::webcodecs::videocolorspace::{ColorSpace, VideoColorSpace};
use crate::dom::webcodecs::{buffer_source_byte_length, with_buffer_source_bytes_mut};

/// A rectangle of pixels, in integer coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct PixelRect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// The description of one plane of a [`VideoPixelFormat`].
#[derive(Clone, Copy)]
struct PlaneDescription {
    /// The number of bytes per sample.
    sample_bytes: u32,
    /// The horizontal sub-sampling factor.
    sample_width: u32,
    /// The vertical sub-sampling factor.
    sample_height: u32,
}

const fn plane(sample_bytes: u32, sample_width: u32, sample_height: u32) -> PlaneDescription {
    PlaneDescription {
        sample_bytes,
        sample_width,
        sample_height,
    }
}

const LUMA: PlaneDescription = plane(1, 1, 1);
const CHROMA_420: PlaneDescription = plane(1, 2, 2);
const CHROMA_422: PlaneDescription = plane(1, 2, 1);
const CHROMA_INTERLEAVED_420: PlaneDescription = plane(2, 2, 2);
const PACKED_RGB: PlaneDescription = plane(4, 1, 1);

/// <https://w3c.github.io/webcodecs/#pixel-format>
fn planes(format: VideoPixelFormat) -> &'static [PlaneDescription] {
    match format {
        VideoPixelFormat::I420 => &[LUMA, CHROMA_420, CHROMA_420],
        VideoPixelFormat::I420A => &[LUMA, CHROMA_420, CHROMA_420, LUMA],
        VideoPixelFormat::I422 => &[LUMA, CHROMA_422, CHROMA_422],
        VideoPixelFormat::I444 => &[LUMA, LUMA, LUMA],
        VideoPixelFormat::NV12 => &[LUMA, CHROMA_INTERLEAVED_420],
        VideoPixelFormat::RGBA |
        VideoPixelFormat::RGBX |
        VideoPixelFormat::BGRA |
        VideoPixelFormat::BGRX => &[PACKED_RGB],
    }
}

fn is_rgb_format(format: VideoPixelFormat) -> bool {
    matches!(
        format,
        VideoPixelFormat::RGBA |
            VideoPixelFormat::RGBX |
            VideoPixelFormat::BGRA |
            VideoPixelFormat::BGRX
    )
}

/// <https://w3c.github.io/webcodecs/#equivalent-opaque-format>
fn equivalent_opaque_format(format: VideoPixelFormat) -> VideoPixelFormat {
    match format {
        VideoPixelFormat::I420A => VideoPixelFormat::I420,
        VideoPixelFormat::RGBA => VideoPixelFormat::RGBX,
        VideoPixelFormat::BGRA => VideoPixelFormat::BGRX,
        other => other,
    }
}

/// The [media resource](https://w3c.github.io/webcodecs/#media-resource) referenced by a
/// [`VideoFrame`]: the pixels of every plane of `format`, without any padding between rows
/// or planes. It is immutable and shared between clones.
pub(crate) struct VideoFrameBuffer {
    pub(crate) format: VideoPixelFormat,
    pub(crate) coded_width: u32,
    pub(crate) coded_height: u32,
    pub(crate) data: Vec<u8>,
}

impl VideoFrameBuffer {
    /// The number of bytes in a row of plane `index`.
    fn plane_stride(format: VideoPixelFormat, coded_width: u32, index: usize) -> usize {
        let plane = planes(format)[index];
        coded_width.div_ceil(plane.sample_width) as usize * plane.sample_bytes as usize
    }

    /// The number of rows of plane `index`.
    fn plane_rows(format: VideoPixelFormat, coded_height: u32, index: usize) -> usize {
        coded_height.div_ceil(planes(format)[index].sample_height) as usize
    }

    /// The offset of the first byte of plane `index`.
    fn plane_offset(format: VideoPixelFormat, width: u32, height: u32, index: usize) -> usize {
        (0..index)
            .map(|plane| {
                Self::plane_stride(format, width, plane) * Self::plane_rows(format, height, plane)
            })
            .sum()
    }

    /// The number of bytes needed to store a frame of the given format and size.
    pub(crate) fn byte_length(format: VideoPixelFormat, width: u32, height: u32) -> usize {
        Self::plane_offset(format, width, height, planes(format).len())
    }

    fn stride(&self, index: usize) -> usize {
        Self::plane_stride(self.format, self.coded_width, index)
    }

    fn offset(&self, index: usize) -> usize {
        Self::plane_offset(self.format, self.coded_width, self.coded_height, index)
    }

    fn sample(&self, plane: usize, x: usize, y: usize) -> u8 {
        self.data[self.offset(plane) + y * self.stride(plane) + x]
    }

    /// The pixels of `rect`, as the planes of a frame of the size of `rect`.
    pub(crate) fn cropped(&self, rect: PixelRect) -> Option<Vec<u8>> {
        if rect.x == 0 &&
            rect.y == 0 &&
            rect.width == self.coded_width &&
            rect.height == self.coded_height
        {
            return Some(self.data.clone());
        }
        let layout = compute_layout_and_allocation_size(rect, self.format, None).ok()?;
        let mut data = vec![0; layout.allocation_size];
        copy_planes(
            &self.data,
            self.format,
            self.coded_width,
            self.coded_height,
            &layout,
            &mut data,
        );
        Some(data)
    }

    /// Converts the whole coded area of this buffer to one of the RGB formats.
    /// `alpha_discarded` says that the frame which refers to this buffer has no alpha
    /// channel, whatever the format of the buffer is: its pixels are opaque.
    fn convert_to_rgb(
        &self,
        target: VideoPixelFormat,
        color_space: ColorSpace,
        alpha_discarded: bool,
    ) -> Vec<u8> {
        debug_assert!(is_rgb_format(target));
        let width = self.coded_width as usize;
        let height = self.coded_height as usize;
        let mut output = vec![0u8; width * height * 4];
        let swap_red_and_blue = matches!(target, VideoPixelFormat::BGRA | VideoPixelFormat::BGRX);
        let opaque = matches!(target, VideoPixelFormat::RGBX | VideoPixelFormat::BGRX);

        if is_rgb_format(self.format) {
            let source_is_bgr =
                matches!(self.format, VideoPixelFormat::BGRA | VideoPixelFormat::BGRX);
            let source_is_opaque =
                matches!(self.format, VideoPixelFormat::RGBX | VideoPixelFormat::BGRX);
            for (source, destination) in self.data.chunks_exact(4).zip(output.chunks_exact_mut(4)) {
                destination.copy_from_slice(source);
                if source_is_bgr != swap_red_and_blue {
                    destination.swap(0, 2);
                }
                if opaque || source_is_opaque || alpha_discarded {
                    destination[3] = 255;
                }
            }
            return output;
        }

        // <https://www.itu.int/rec/T-REC-H.273> luma coefficients.
        let (kr, kb) = match color_space.matrix {
            Some(VideoMatrixCoefficients::Bt470bg) | Some(VideoMatrixCoefficients::Smpte170m) => {
                (0.299, 0.114)
            },
            Some(VideoMatrixCoefficients::Bt2020_ncl) => (0.2627, 0.0593),
            _ => (0.2126, 0.0722),
        };
        let kg = 1.0 - kr - kb;
        let full_range = color_space.full_range.unwrap_or(false);
        let (luma_offset, luma_scale, chroma_scale) = if full_range {
            (0.0, 1.0, 1.0)
        } else {
            (16.0, 255.0 / 219.0, 255.0 / 224.0)
        };
        let has_alpha = self.format == VideoPixelFormat::I420A && !alpha_discarded;

        for y in 0..height {
            for x in 0..width {
                let luma = f64::from(self.sample(0, x, y));
                let (cb, cr) = match self.format {
                    VideoPixelFormat::NV12 => (
                        self.sample(1, (x / 2) * 2, y / 2),
                        self.sample(1, (x / 2) * 2 + 1, y / 2),
                    ),
                    VideoPixelFormat::I444 => (self.sample(1, x, y), self.sample(2, x, y)),
                    VideoPixelFormat::I422 => (self.sample(1, x / 2, y), self.sample(2, x / 2, y)),
                    _ => (self.sample(1, x / 2, y / 2), self.sample(2, x / 2, y / 2)),
                };
                let luma = (luma - luma_offset) * luma_scale;
                let cb = (f64::from(cb) - 128.0) * chroma_scale;
                let cr = (f64::from(cr) - 128.0) * chroma_scale;
                let red = luma + 2.0 * (1.0 - kr) * cr;
                let blue = luma + 2.0 * (1.0 - kb) * cb;
                let green = (luma - kr * red - kb * blue) / kg;
                let pixel = &mut output[(y * width + x) * 4..][..4];
                let to_u8 = |value: f64| value.round().clamp(0.0, 255.0) as u8;
                pixel[0] = to_u8(if swap_red_and_blue { blue } else { red });
                pixel[1] = to_u8(green);
                pixel[2] = to_u8(if swap_red_and_blue { red } else { blue });
                pixel[3] = if has_alpha && !opaque {
                    self.sample(3, x, y)
                } else {
                    255
                };
            }
        }
        output
    }
}

/// <https://w3c.github.io/webcodecs/#computed-plane-layout>
struct ComputedPlaneLayout {
    destination_offset: usize,
    destination_stride: usize,
    source_top: usize,
    source_height: usize,
    source_left_bytes: usize,
    source_width_bytes: usize,
}

/// <https://w3c.github.io/webcodecs/#combined-buffer-layout>
struct CombinedBufferLayout {
    allocation_size: usize,
    computed_layouts: Vec<ComputedPlaneLayout>,
}

/// <https://w3c.github.io/webcodecs/#videoframe-verify-rect-offset-alignment>
fn verify_rect_offset_alignment(format: VideoPixelFormat, rect: PixelRect) -> bool {
    planes(format)
        .iter()
        .all(|plane| rect.x % plane.sample_width == 0 && rect.y % plane.sample_height == 0)
}

/// Converts a `DOMRectInit` to integer coordinates, returning `None` if any of its members is
/// negative or not finite.
fn pixel_rect_from_init(rect: &DOMRectInit) -> Option<PixelRect> {
    let convert = |value: f64| {
        (value.is_finite() && (0.0..=f64::from(u32::MAX)).contains(&value)).then_some(value as u32)
    };
    Some(PixelRect {
        x: convert(rect.x)?,
        y: convert(rect.y)?,
        width: convert(rect.width)?,
        height: convert(rect.height)?,
    })
}

/// <https://w3c.github.io/webcodecs/#videoframe-parse-visible-rect>
fn parse_visible_rect(
    default_rect: PixelRect,
    override_rect: Option<&DOMRectInit>,
    coded_width: u32,
    coded_height: u32,
    format: VideoPixelFormat,
) -> Fallible<PixelRect> {
    // Step 1. Let sourceRect be defaultRect.
    let mut source_rect = default_rect;
    // Step 2. If overrideRect is provided:
    if let Some(override_rect) = override_rect {
        let Some(rect) = pixel_rect_from_init(override_rect) else {
            return Err(Error::Type(
                c"rect members must be finite and not negative".to_owned(),
            ));
        };
        // Step 2.1. If either of overrideRect.width or height is 0, return a TypeError.
        if rect.width == 0 || rect.height == 0 {
            return Err(Error::Type(c"rect must not be empty".to_owned()));
        }
        // Step 2.2. If the sum of overrideRect.x and overrideRect.width is greater than
        // codedWidth, return a TypeError.
        if rect
            .x
            .checked_add(rect.width)
            .is_none_or(|right| right > coded_width)
        {
            return Err(Error::Type(c"rect exceeds the coded width".to_owned()));
        }
        // Step 2.3. If the sum of overrideRect.y and overrideRect.height is greater than
        // codedHeight, return a TypeError.
        if rect
            .y
            .checked_add(rect.height)
            .is_none_or(|bottom| bottom > coded_height)
        {
            return Err(Error::Type(c"rect exceeds the coded height".to_owned()));
        }
        // Step 2.4. Assign overrideRect to sourceRect.
        source_rect = rect;
    }
    // Step 3. Let validAlignment be the result of running the Verify Rect Offset Alignment
    // algorithm with format and sourceRect.
    // Step 4. If validAlignment is false, throw a TypeError.
    if !verify_rect_offset_alignment(format, source_rect) {
        return Err(Error::Type(
            c"rect offset is not sample-aligned for the pixel format".to_owned(),
        ));
    }
    // Step 5. Return sourceRect.
    Ok(source_rect)
}

/// <https://w3c.github.io/webcodecs/#videoframe-compute-layout-and-allocation-size>
fn compute_layout_and_allocation_size(
    parsed_rect: PixelRect,
    format: VideoPixelFormat,
    layout: Option<&Vec<PlaneLayout>>,
) -> Fallible<CombinedBufferLayout> {
    // Step 1. Let numPlanes be the number of planes as defined by format.
    let planes = planes(format);
    // Step 2. If layout is not undefined and its length does not equal numPlanes, throw a
    // TypeError.
    if layout.is_some_and(|layout| layout.len() != planes.len()) {
        return Err(Error::Type(
            c"layout must have one entry per plane of the pixel format".to_owned(),
        ));
    }
    // Step 3. Let minAllocationSize be 0.
    let mut min_allocation_size = 0usize;
    // Step 4. Let computedLayouts be a new list of computed plane layouts.
    let mut computed_layouts: Vec<ComputedPlaneLayout> = Vec::with_capacity(planes.len());
    // Step 5. Let endOffsets be a new list.
    let mut end_offsets = Vec::with_capacity(planes.len());
    let too_large = || Error::Type(c"plane layout is too large".to_owned());

    // Step 7. While planeIndex < numPlanes:
    for (plane_index, plane) in planes.iter().enumerate() {
        // Steps 7.1 to 7.9. Compute the source region of this plane. Odd dimensions round
        // the sub-sampled planes up, so that every visible sample is covered.
        let source_top = (parsed_rect.y / plane.sample_height) as usize;
        let source_height = parsed_rect.height.div_ceil(plane.sample_height) as usize;
        let source_left_bytes = (parsed_rect.x / plane.sample_width * plane.sample_bytes) as usize;
        let source_width_bytes =
            parsed_rect.width.div_ceil(plane.sample_width) as usize * plane.sample_bytes as usize;

        // Step 7.10. If layout is not undefined:
        let (destination_offset, destination_stride) = match layout {
            Some(layout) => {
                // Step 7.10.1. Let planeLayout be the PlaneLayout in layout at position
                // planeIndex.
                let plane_layout = &layout[plane_index];
                // Step 7.10.2. If planeLayout.stride is less than
                // computedLayout.sourceWidthBytes, return a TypeError.
                if (plane_layout.stride as usize) < source_width_bytes {
                    return Err(Error::Type(
                        c"layout stride is smaller than the plane's row size".to_owned(),
                    ));
                }
                // Step 7.10.3 and 7.10.4. Assign planeLayout.offset and planeLayout.stride.
                (plane_layout.offset as usize, plane_layout.stride as usize)
            },
            // Step 7.11. Otherwise, pack the planes tightly.
            None => (min_allocation_size, source_width_bytes),
        };

        // Step 7.12. Let planeSize be the product of multiplying
        // computedLayout.destinationStride and computedLayout.sourceHeight.
        // Step 7.13. Let planeEnd be the sum of planeSize and
        // computedLayout.destinationOffset.
        // Step 7.14. If planeSize or planeEnd is greater than maximum range of unsigned long,
        // return a TypeError.
        let plane_size = destination_stride
            .checked_mul(source_height.saturating_sub(1))
            .and_then(|size| size.checked_add(source_width_bytes))
            .ok_or_else(too_large)?;
        let plane_end = plane_size
            .checked_add(destination_offset)
            .ok_or_else(too_large)?;
        if plane_end > u32::MAX as usize {
            return Err(too_large());
        }
        // Step 7.15. Append planeEnd to endOffsets.
        end_offsets.push(plane_end);
        // Step 7.16. Assign the maximum of minAllocationSize and planeEnd to
        // minAllocationSize.
        min_allocation_size = min_allocation_size.max(plane_end);
        // Step 7.17 and 7.18. If this plane overlaps an earlier plane, return a TypeError.
        for (earlier_index, earlier) in computed_layouts.iter().enumerate() {
            if plane_end <= earlier.destination_offset ||
                end_offsets[earlier_index] <= destination_offset
            {
                continue;
            }
            return Err(Error::Type(c"plane layouts must not overlap".to_owned()));
        }
        // Step 7.19. Append computedLayout to computedLayouts.
        computed_layouts.push(ComputedPlaneLayout {
            destination_offset,
            destination_stride,
            source_top,
            source_height,
            source_left_bytes,
            source_width_bytes,
        });
    }

    // Steps 8 to 11. Return a combined buffer layout.
    Ok(CombinedBufferLayout {
        allocation_size: min_allocation_size,
        computed_layouts,
    })
}

/// Copies the regions of the planes of a frame that are described by `layout` from `source`,
/// which has no padding between its rows and planes, to `destination`.
fn copy_planes(
    source: &[u8],
    format: VideoPixelFormat,
    coded_width: u32,
    coded_height: u32,
    layout: &CombinedBufferLayout,
    destination: &mut [u8],
) {
    for (index, plane) in layout.computed_layouts.iter().enumerate() {
        let source_stride = VideoFrameBuffer::plane_stride(format, coded_width, index);
        let source_plane_offset =
            VideoFrameBuffer::plane_offset(format, coded_width, coded_height, index);
        for row in 0..plane.source_height {
            let source_offset = source_plane_offset +
                (plane.source_top + row) * source_stride +
                plane.source_left_bytes;
            let destination_offset = plane.destination_offset + row * plane.destination_stride;
            destination[destination_offset..destination_offset + plane.source_width_bytes]
                .copy_from_slice(&source[source_offset..source_offset + plane.source_width_bytes]);
        }
    }
}

/// <https://w3c.github.io/webcodecs/#videoframe-parse-rotation>
fn parse_rotation(rotation: f64) -> f64 {
    // Step 1. Let alignedRotation be the nearest multiple of 90 to rotation, rounding ties
    // towards positive infinity.
    let aligned = (rotation / 90.0 + 0.5).floor() * 90.0;
    // Step 2. Let fullTurns be the greatest multiple of 360 less than or equal to
    // alignedRotation.
    // Step 3. Return |alignedRotation - fullTurns|.
    aligned.rem_euclid(360.0)
}

/// <https://w3c.github.io/webcodecs/#videoframe-add-rotations>
fn add_rotations(base_rotation: f64, base_flip: bool, rotation: f64) -> f64 {
    // Step 1. If baseFlip is false, let combinedRotation be baseRotation + rotation.
    // Otherwise, let combinedRotation be baseRotation - rotation.
    let combined = if base_flip {
        base_rotation - rotation
    } else {
        base_rotation + rotation
    };
    // Steps 2 and 3. Return the combined rotation normalized to a single turn.
    combined.rem_euclid(360.0)
}

/// The values of the internal slots of a [`VideoFrame`] other than its resource reference.
#[derive(Clone, Copy)]
pub(crate) struct VideoFrameState {
    pub(crate) format: VideoPixelFormat,
    pub(crate) visible_rect: PixelRect,
    pub(crate) rotation: f64,
    pub(crate) flip: bool,
    pub(crate) display_width: u32,
    pub(crate) display_height: u32,
    pub(crate) duration: Option<u64>,
    pub(crate) timestamp: i64,
    pub(crate) color_space: ColorSpace,
}

/// <https://w3c.github.io/webcodecs/#videoframe-interface>
#[dom_struct]
pub(crate) struct VideoFrame {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-resource-reference-slot>
    ///
    /// `None` when [[Detached]] is true.
    #[no_trace]
    #[ignore_malloc_size_of = "shared with clones"]
    resource: DomRefCell<Option<Arc<VideoFrameBuffer>>>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-format-slot>
    format: Cell<VideoPixelFormat>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-visible-left-slot>
    #[no_trace]
    #[ignore_malloc_size_of = "plain data"]
    visible_rect: Cell<PixelRect>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-rotation-slot>
    rotation: Cell<f64>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-flip-slot>
    flip: Cell<bool>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-display-width-slot>
    display_width: Cell<u32>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-display-height-slot>
    display_height: Cell<u32>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-duration-slot>
    duration: Option<u64>,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-timestamp-slot>
    timestamp: i64,
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-color-space-slot>
    color_space: Dom<VideoColorSpace>,
}

impl VideoFrame {
    fn new_inherited(
        resource: Arc<VideoFrameBuffer>,
        state: VideoFrameState,
        color_space: &VideoColorSpace,
    ) -> Self {
        Self {
            reflector_: Reflector::new(),
            resource: DomRefCell::new(Some(resource)),
            format: Cell::new(state.format),
            visible_rect: Cell::new(state.visible_rect),
            rotation: Cell::new(state.rotation),
            flip: Cell::new(state.flip),
            display_width: Cell::new(state.display_width),
            display_height: Cell::new(state.display_height),
            duration: state.duration,
            timestamp: state.timestamp,
            color_space: Dom::from_ref(color_space),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        resource: Arc<VideoFrameBuffer>,
        state: VideoFrameState,
    ) -> DomRoot<Self> {
        let color_space = VideoColorSpace::new(cx, global, None, state.color_space);
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(resource, state, &color_space)),
            global,
            proto,
        )
    }

    /// Creates a `VideoFrame` showing the whole of `resource`, without rotation.
    pub(crate) fn new_from_resource(
        cx: &mut JSContext,
        global: &GlobalScope,
        resource: Arc<VideoFrameBuffer>,
        timestamp: i64,
        duration: Option<u64>,
        color_space: Option<ColorSpace>,
    ) -> DomRoot<Self> {
        let state = VideoFrameState {
            format: resource.format,
            visible_rect: PixelRect {
                x: 0,
                y: 0,
                width: resource.coded_width,
                height: resource.coded_height,
            },
            rotation: 0.0,
            flip: false,
            display_width: resource.coded_width,
            display_height: resource.coded_height,
            duration,
            timestamp,
            color_space: color_space
                .unwrap_or_else(|| ColorSpace::default_for_format(resource.format)),
        };
        Self::new(cx, global, None, resource, state)
    }

    /// The media resource of this `VideoFrame`, or `None` if it is detached.
    pub(crate) fn resource(&self) -> Option<Arc<VideoFrameBuffer>> {
        self.resource.borrow().clone()
    }

    pub(crate) fn state(&self) -> VideoFrameState {
        VideoFrameState {
            format: self.format.get(),
            visible_rect: self.visible_rect.get(),
            rotation: self.rotation.get(),
            flip: self.flip.get(),
            display_width: self.display_width.get(),
            display_height: self.display_height.get(),
            duration: self.duration,
            timestamp: self.timestamp,
            color_space: self.color_space.color_space(),
        }
    }

    fn is_detached(&self) -> bool {
        self.resource.borrow().is_none()
    }

    /// <https://w3c.github.io/webcodecs/#videoframe-parse-videoframecopytooptions>
    fn parse_copy_to_options(
        &self,
        resource: &VideoFrameBuffer,
        options: &VideoFrameCopyToOptions,
    ) -> Fallible<(VideoPixelFormat, PixelRect, CombinedBufferLayout)> {
        // Step 1. Let defaultRect be the result of performing the getter steps for
        // visibleRect.
        // Step 2. Let overrideRect be undefined.
        // Step 3. If options.rect exists, assign its value to overrideRect.
        // Step 4. Let parsedRect be the result of running the Parse Visible Rect algorithm
        // with defaultRect, overrideRect, [[coded width]], [[coded height]], and [[format]].
        // Step 5. If parsedRect is an exception, return parsedRect.
        let parsed_rect = parse_visible_rect(
            self.visible_rect.get(),
            options.rect.as_ref(),
            resource.coded_width,
            resource.coded_height,
            self.format.get(),
        )?;
        // Step 6. Let optLayout be undefined.
        // Step 7. If options.layout exists, assign its value to optLayout.
        // Step 8. Let format be undefined.
        // Step 9. If options.format does not exist, assign [[format]] to format.
        // Step 10. Otherwise, if options.format is equal to one of RGBA, RGBX, BGRA, BGRX then
        // assign options.format to format, otherwise return a NotSupportedError.
        let format = match options.format {
            None => self.format.get(),
            Some(format) if is_rgb_format(format) => format,
            Some(_) => {
                return Err(Error::NotSupported(Some(
                    "copyTo() can only convert to RGBA, RGBX, BGRA or BGRX".to_owned(),
                )));
            },
        };
        // Step 11. Let combinedLayout be the result of running the Compute Layout and
        // Allocation Size algorithm with parsedRect, format, and optLayout.
        // Step 12. Return combinedLayout.
        let combined_layout =
            compute_layout_and_allocation_size(parsed_rect, format, options.layout.as_ref())?;
        Ok((format, parsed_rect, combined_layout))
    }

    /// Converts the pixels of a `CanvasImageSource` into a `VideoFrame` media resource.
    fn resource_from_snapshot(mut snapshot: Snapshot) -> Fallible<Arc<VideoFrameBuffer>> {
        let size = snapshot.size();
        if size.width == 0 || size.height == 0 {
            return Err(Error::InvalidState(Some(
                "image has no pixel data".to_owned(),
            )));
        }
        let alpha_mode = match snapshot.alpha_mode() {
            SnapshotAlphaMode::Opaque => SnapshotAlphaMode::Opaque,
            _ => SnapshotAlphaMode::Transparent {
                premultiplied: false,
            },
        };
        snapshot.transform(alpha_mode, SnapshotPixelFormat::RGBA);
        Ok(Arc::new(VideoFrameBuffer {
            format: VideoPixelFormat::RGBA,
            coded_width: size.width,
            coded_height: size.height,
            data: snapshot.as_raw_bytes().to_vec(),
        }))
    }

    /// <https://w3c.github.io/webcodecs/#validate-videoframeinit>
    fn validate_init(
        init: &VideoFrameConstructorInit,
        coded_width: u32,
        coded_height: u32,
    ) -> Fallible<()> {
        // Step 1. If visibleRect exists:
        if let Some(visible_rect) = init.visibleRect.as_ref() {
            // Step 1.1. Let validAlignment be the result of running the Verify Rect Offset
            // Alignment (checked while parsing the visible rect).
            // Step 1.3. If any attribute of visibleRect is negative or not finite, return
            // false.
            let Some(rect) = pixel_rect_from_init(visible_rect) else {
                return Err(Error::Type(
                    c"visibleRect members must be finite and not negative".to_owned(),
                ));
            };
            // Step 1.4. If visibleRect.width == 0 or visibleRect.height == 0 return false.
            if rect.width == 0 || rect.height == 0 {
                return Err(Error::Type(c"visibleRect must not be empty".to_owned()));
            }
            // Step 1.5. If visibleRect.y + visibleRect.height > codedHeight, return false.
            // Step 1.6. If visibleRect.x + visibleRect.width > codedWidth, return false.
            if rect
                .y
                .checked_add(rect.height)
                .is_none_or(|bottom| bottom > coded_height) ||
                rect.x
                    .checked_add(rect.width)
                    .is_none_or(|right| right > coded_width)
            {
                return Err(Error::Type(
                    c"visibleRect exceeds the coded size".to_owned(),
                ));
            }
        }
        // Step 2. If codedWidth = 0 or codedHeight = 0, return false.
        if coded_width == 0 || coded_height == 0 {
            return Err(Error::Type(c"coded size must not be empty".to_owned()));
        }
        // Step 3. If only one of displayWidth or displayHeight exists, return false.
        // Step 4. If displayWidth == 0 or displayHeight == 0, return false.
        match (init.displayWidth, init.displayHeight) {
            (None, None) => {},
            (Some(width), Some(height)) if width > 0 && height > 0 => {},
            _ => {
                return Err(Error::Type(
                    c"displayWidth and displayHeight must both be present and not zero".to_owned(),
                ));
            },
        }
        Ok(())
    }

    /// The display size for a visible rectangle shown with `rotation`, unless overridden.
    fn display_size(
        init: &VideoFrameConstructorInit,
        visible_rect: PixelRect,
        rotation: f64,
    ) -> (u32, u32) {
        match (init.displayWidth, init.displayHeight) {
            // If displayWidth and displayHeight exist in init, assign them to
            // [[display width]] and [[display height]] respectively.
            (Some(width), Some(height)) => (width, height),
            // Otherwise, if rotation is equal to 0 or 180, assign the visible size, and
            // otherwise assign the visible size with its dimensions swapped.
            _ if rotation == 0.0 || rotation == 180.0 => (visible_rect.width, visible_rect.height),
            _ => (visible_rect.height, visible_rect.width),
        }
    }

    /// <https://w3c.github.io/webcodecs/#videoframe-initialize-frame-with-resource>
    fn construct_from_image(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        snapshot: Snapshot,
        init: &VideoFrameConstructorInit,
        timestamp: i64,
    ) -> Fallible<DomRoot<Self>> {
        let resource = Self::resource_from_snapshot(snapshot)?;
        Self::validate_init(init, resource.coded_width, resource.coded_height)?;
        // Step 1. Let format be a VideoPixelFormat describing the image.
        // Step 2. If init.alpha is discard, assign format's equivalent opaque format to
        // format.
        let format = match init.alpha {
            AlphaOption::Discard => equivalent_opaque_format(resource.format),
            AlphaOption::Keep => resource.format,
        };
        // Steps 5 to 8. Compute the visible rectangle.
        let default_rect = PixelRect {
            x: 0,
            y: 0,
            width: resource.coded_width,
            height: resource.coded_height,
        };
        let visible_rect = parse_visible_rect(
            default_rect,
            init.visibleRect.as_ref(),
            resource.coded_width,
            resource.coded_height,
            format,
        )?;
        // Steps 9 and 10. Assign the rotation and flip.
        let rotation = parse_rotation(*init.rotation);
        // Steps 11 and 12. Assign the display size.
        let (display_width, display_height) = Self::display_size(init, visible_rect, rotation);
        // Steps 13 to 15. Assign the duration, timestamp and colour space.
        let state = VideoFrameState {
            format,
            visible_rect,
            rotation,
            flip: init.flip,
            display_width,
            display_height,
            duration: init.duration,
            timestamp,
            color_space: ColorSpace::srgb(),
        };
        Ok(Self::new(cx, global, proto, resource, state))
    }

    /// <https://w3c.github.io/webcodecs/#videoframe-initialize-frame-from-other-frame>
    fn construct_from_other_frame(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        other: &VideoFrame,
        init: &VideoFrameConstructorInit,
    ) -> Fallible<DomRoot<Self>> {
        // <https://w3c.github.io/webcodecs/#dom-videoframe-videoframe> If image's [[Detached]]
        // internal slot is true, throw an InvalidStateError DOMException.
        let Some(resource) = other.resource() else {
            return Err(Error::InvalidState(Some(
                "source VideoFrame is closed".to_owned(),
            )));
        };
        Self::validate_init(init, resource.coded_width, resource.coded_height)?;
        let other_state = other.state();
        // Step 1. Let format be otherFrame.format.
        // Step 2. If init.alpha is discard, assign otherFrame.format's equivalent opaque
        // format to format.
        let format = match init.alpha {
            AlphaOption::Discard => equivalent_opaque_format(other_state.format),
            AlphaOption::Keep => other_state.format,
        };
        // Steps 3 to 6. Let parsedRect be the result of running the Parse Visible Rect
        // algorithm with otherFrame's visible rectangle as the default.
        let visible_rect = parse_visible_rect(
            other_state.visible_rect,
            init.visibleRect.as_ref(),
            resource.coded_width,
            resource.coded_height,
            format,
        )?;
        // Steps 7 to 9. Combine the rotations and flips.
        let rotation = parse_rotation(*init.rotation);
        let combined_rotation = add_rotations(other_state.rotation, other_state.flip, rotation);
        let flip = other_state.flip != init.flip;
        // Steps 10 and 11. If displayWidth and displayHeight exist in init, use them.
        // Otherwise, scale otherFrame's display size by the change of the visible rectangle.
        let (display_width, display_height) = match (init.displayWidth, init.displayHeight) {
            (Some(width), Some(height)) => (width, height),
            _ => {
                let (base_width, base_height) =
                    if other_state.rotation == 0.0 || other_state.rotation == 180.0 {
                        (other_state.display_width, other_state.display_height)
                    } else {
                        (other_state.display_height, other_state.display_width)
                    };
                let width_scale = f64::from(base_width) / f64::from(other_state.visible_rect.width);
                let height_scale =
                    f64::from(base_height) / f64::from(other_state.visible_rect.height);
                let width = (f64::from(visible_rect.width) * width_scale).round() as u32;
                let height = (f64::from(visible_rect.height) * height_scale).round() as u32;
                if combined_rotation == 0.0 || combined_rotation == 180.0 {
                    (width, height)
                } else {
                    (height, width)
                }
            },
        };
        // Steps 12 to 15. If duration and timestamp exist in init, use them; otherwise use
        // otherFrame's. The colour space is otherFrame's.
        let state = VideoFrameState {
            format,
            visible_rect,
            rotation: combined_rotation,
            flip,
            display_width,
            display_height,
            duration: init.duration.or(other_state.duration),
            timestamp: init.timestamp.unwrap_or(other_state.timestamp),
            color_space: other_state.color_space,
        };
        Ok(Self::new(cx, global, proto, resource, state))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-videoframe-data-init>
    fn construct_from_buffer(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        data: &ArrayBufferViewOrArrayBuffer,
        init: &VideoFrameConstructorInit,
    ) -> Fallible<DomRoot<Self>> {
        // The members that are required by VideoFrameBufferInit.
        let (Some(format), Some(coded_width), Some(coded_height), Some(timestamp)) = (
            init.format,
            init.codedWidth,
            init.codedHeight,
            init.timestamp,
        ) else {
            return Err(Error::Type(
                c"format, codedWidth, codedHeight and timestamp are required".to_owned(),
            ));
        };

        // Step 1. If init is not a valid VideoFrameBufferInit, throw a TypeError.
        // <https://w3c.github.io/webcodecs/#valid-videoframebufferinit>
        Self::validate_init(init, coded_width, coded_height)?;
        if u64::from(coded_width) * u64::from(coded_height) * 4 > u64::from(u32::MAX) {
            return Err(Error::Type(c"coded size is too large".to_owned()));
        }

        // Step 2. Let defaultRect be «[ "x:" → 0, "y" → 0, "width" → init.codedWidth,
        // "height" → init.codedWidth ]».
        let default_rect = PixelRect {
            x: 0,
            y: 0,
            width: coded_width,
            height: coded_height,
        };
        // Step 3. Let overrideRect be undefined.
        // Step 4. If init.visibleRect exists, assign its value to overrideRect.
        // Step 5. Let parsedRect be the result of running the Parse Visible Rect algorithm
        // with defaultRect, overrideRect, init.codedWidth, init.codedHeight, and init.format.
        // Step 6. If parsedRect is an exception, return parsedRect.
        let visible_rect = parse_visible_rect(
            default_rect,
            init.visibleRect.as_ref(),
            coded_width,
            coded_height,
            format,
        )?;
        // Step 7. Let optLayout be undefined.
        // Step 8. If init.layout exists, assign its value to optLayout.
        // Step 9. Let combinedLayout be the result of running the Compute Layout and
        // Allocation Size algorithm with defaultRect, init.format, and optLayout.
        // Step 10. If combinedLayout is an exception, throw combinedLayout.
        let combined_layout =
            compute_layout_and_allocation_size(default_rect, format, init.layout.as_ref())?;
        // Step 11. If data.byteLength is less than combinedLayout's allocationSize, throw a
        // TypeError.
        if buffer_source_byte_length(data) < combined_layout.allocation_size {
            return Err(Error::Type(
                c"data is too small for the described frame".to_owned(),
            ));
        }

        // Step 14. Let resource be a new media resource allocated in accordance with init,
        // and copy the planes of data into it.
        let mut pixels = Vec::with_capacity(VideoFrameBuffer::byte_length(
            format,
            coded_width,
            coded_height,
        ));
        {
            let source = get_buffer_source_slice(data, cx.no_gc());
            if source.len() < combined_layout.allocation_size {
                return Err(Error::Type(c"data is detached".to_owned()));
            }
            for plane in &combined_layout.computed_layouts {
                for row in 0..plane.source_height {
                    let start = plane.destination_offset + row * plane.destination_stride;
                    pixels.extend_from_slice(&source[start..start + plane.source_width_bytes]);
                }
            }
        }
        let resource = Arc::new(VideoFrameBuffer {
            format,
            coded_width,
            coded_height,
            data: pixels,
        });

        // Steps 15 to 22. Assign the remaining internal slots of the frame.
        let rotation = parse_rotation(*init.rotation);
        let (display_width, display_height) = Self::display_size(init, visible_rect, rotation);
        let state = VideoFrameState {
            format,
            visible_rect,
            rotation,
            flip: init.flip,
            display_width,
            display_height,
            duration: init.duration,
            timestamp,
            // Step 23. Let colorSpace be the result of running the Pick Color Space algorithm,
            // with init.colorSpace and [[format]].
            color_space: ColorSpace::pick(init.colorSpace.as_ref(), format)?,
        };
        Ok(Self::new(cx, global, proto, resource, state))
    }
}

impl VideoFrameMethods<crate::DomTypeHolder> for VideoFrame {
    /// <https://w3c.github.io/webcodecs/#dom-videoframe-videoframe>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        source: VideoFrameSourceUnion,
        init: &VideoFrameConstructorInit,
    ) -> Fallible<DomRoot<Self>> {
        // Step 1. Check the usability of the image argument. If the result is bad, then throw
        // an InvalidStateError DOMException.
        // Step 2. If image is not origin-clean, then throw a SecurityError DOMException.
        let unusable = || Error::InvalidState(Some("image is not usable".to_owned()));
        let tainted = || Error::Security(Some("image is not origin-clean".to_owned()));
        // For the sources that have no natural timestamp: if init.timestamp does not exist,
        // throw a TypeError.
        let required_timestamp = || {
            init.timestamp.ok_or_else(|| {
                Error::Type(c"timestamp is required for this kind of image".to_owned())
            })
        };

        match source {
            VideoFrameSourceUnion::ArrayBufferView(view) => Self::construct_from_buffer(
                cx,
                global,
                proto,
                &ArrayBufferViewOrArrayBuffer::ArrayBufferView(view),
                init,
            ),
            VideoFrameSourceUnion::ArrayBuffer(buffer) => Self::construct_from_buffer(
                cx,
                global,
                proto,
                &ArrayBufferViewOrArrayBuffer::ArrayBuffer(buffer),
                init,
            ),
            VideoFrameSourceUnion::VideoFrame(other) => {
                Self::construct_from_other_frame(cx, global, proto, &other, init)
            },
            VideoFrameSourceUnion::HTMLImageElement(image) => {
                if !image.is_usable()? {
                    return Err(unusable());
                }
                if !image.same_origin(&GlobalScope::entry().origin()) {
                    return Err(tainted());
                }
                let timestamp = required_timestamp()?;
                let snapshot = image.get_raster_image_data().ok_or_else(unusable)?;
                Self::construct_from_image(cx, global, proto, snapshot, init, timestamp)
            },
            VideoFrameSourceUnion::HTMLVideoElement(video) => {
                if !video.is_usable() || video.is_network_state_empty() {
                    return Err(unusable());
                }
                if !video.origin_is_clean() {
                    return Err(tainted());
                }
                let snapshot = video.get_current_frame_data().ok_or_else(unusable)?;
                // The timestamp of the frame at the current playback position is not exposed
                // by the media player, so it has to be provided.
                let timestamp = required_timestamp()?;
                Self::construct_from_image(cx, global, proto, snapshot, init, timestamp)
            },
            VideoFrameSourceUnion::HTMLCanvasElement(canvas) => {
                if canvas.get_size().is_empty() {
                    return Err(unusable());
                }
                if !canvas.origin_is_clean() {
                    return Err(tainted());
                }
                let timestamp = required_timestamp()?;
                let snapshot = canvas.get_image_data().ok_or_else(unusable)?;
                Self::construct_from_image(cx, global, proto, snapshot, init, timestamp)
            },
            VideoFrameSourceUnion::ImageBitmap(bitmap) => {
                if bitmap.is_detached() {
                    return Err(unusable());
                }
                if !bitmap.origin_is_clean() {
                    return Err(tainted());
                }
                let timestamp = required_timestamp()?;
                let snapshot = bitmap.bitmap_data().clone().ok_or_else(unusable)?;
                Self::construct_from_image(cx, global, proto, snapshot, init, timestamp)
            },
            VideoFrameSourceUnion::OffscreenCanvas(canvas) => {
                if canvas.get_size().is_empty() {
                    return Err(unusable());
                }
                if !canvas.origin_is_clean() {
                    return Err(tainted());
                }
                let timestamp = required_timestamp()?;
                let snapshot = canvas.get_image_data().ok_or_else(unusable)?;
                Self::construct_from_image(cx, global, proto, snapshot, init, timestamp)
            },
            VideoFrameSourceUnion::CSSStyleValue(_) => Err(Error::NotSupported(Some(
                "CSSImageValue is not supported as a VideoFrame source".to_owned(),
            ))),
        }
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-format>
    fn GetFormat(&self) -> Option<VideoPixelFormat> {
        (!self.is_detached()).then(|| self.format.get())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-codedwidth>
    fn CodedWidth(&self) -> u32 {
        self.resource
            .borrow()
            .as_ref()
            .map_or(0, |resource| resource.coded_width)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-codedheight>
    fn CodedHeight(&self) -> u32 {
        self.resource
            .borrow()
            .as_ref()
            .map_or(0, |resource| resource.coded_height)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-codedrect>
    fn GetCodedRect(&self, cx: &mut JSContext) -> Option<DomRoot<DOMRectReadOnly>> {
        // Step 1. If [[Detached]] is true, return null.
        let resource = self.resource()?;
        // Step 2. Return a new DOMRectReadOnly with x and y set to 0, and width and height
        // set to [[coded width]] and [[coded height]].
        Some(DOMRectReadOnly::new(
            cx,
            &self.global(),
            None,
            0.0,
            0.0,
            f64::from(resource.coded_width),
            f64::from(resource.coded_height),
        ))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-visiblerect>
    fn GetVisibleRect(&self, cx: &mut JSContext) -> Option<DomRoot<DOMRectReadOnly>> {
        // Step 1. If [[Detached]] is true, return null.
        if self.is_detached() {
            return None;
        }
        // Step 2. Return a new DOMRectReadOnly initialized from the visible rectangle.
        let rect = self.visible_rect.get();
        Some(DOMRectReadOnly::new(
            cx,
            &self.global(),
            None,
            f64::from(rect.x),
            f64::from(rect.y),
            f64::from(rect.width),
            f64::from(rect.height),
        ))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-rotation>
    fn Rotation(&self) -> Finite<f64> {
        Finite::wrap(self.rotation.get())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-flip>
    fn Flip(&self) -> bool {
        self.flip.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-displaywidth>
    fn DisplayWidth(&self) -> u32 {
        self.display_width.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-displayheight>
    fn DisplayHeight(&self) -> u32 {
        self.display_height.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-duration>
    fn GetDuration(&self) -> Option<u64> {
        self.duration
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-timestamp>
    fn Timestamp(&self) -> i64 {
        self.timestamp
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-colorspace>
    fn ColorSpace(&self) -> DomRoot<VideoColorSpace> {
        DomRoot::from_ref(&*self.color_space)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-metadata>
    fn Metadata(&self) -> Fallible<VideoFrameMetadata> {
        // Step 1. If [[Detached]] is true, throw an InvalidStateError DOMException.
        if self.is_detached() {
            return Err(Error::InvalidState(Some("VideoFrame is closed".to_owned())));
        }
        // Step 2. Return the result of calling Copy VideoFrame metadata with [[metadata]].
        Ok(VideoFrameMetadata::default())
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-allocationsize>
    fn AllocationSize(&self, options: &VideoFrameCopyToOptions) -> Fallible<u32> {
        // Step 1. If [[Detached]] is true, throw an InvalidStateError DOMException.
        let Some(resource) = self.resource() else {
            return Err(Error::InvalidState(Some("VideoFrame is closed".to_owned())));
        };
        // Step 2. If [[format]] is null, throw a NotSupportedError DOMException.
        // Step 3. Let combinedLayout be the result of running the Parse
        // VideoFrameCopyToOptions algorithm with options.
        // Step 4. If combinedLayout is an exception, throw combinedLayout.
        let (_, _, combined_layout) = self.parse_copy_to_options(&resource, options)?;
        // Step 5. Return combinedLayout's allocationSize.
        Ok(combined_layout.allocation_size as u32)
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-copyto>
    fn CopyTo(
        &self,
        cx: &mut CurrentRealm,
        mut destination: ArrayBufferViewOrArrayBuffer,
        options: &VideoFrameCopyToOptions,
    ) -> RootedPromise {
        let promise = Promise::new_in_realm(cx);
        // Step 1. If [[Detached]] is true, return a promise rejected with a InvalidStateError
        // DOMException.
        let Some(resource) = self.resource() else {
            promise.reject_error(
                cx,
                Error::InvalidState(Some("VideoFrame is closed".to_owned())),
            );
            return promise;
        };
        // Step 2. If [[format]] is null, return a promise rejected with a NotSupportedError
        // DOMException.
        // Step 3. Let combinedLayout be the result of running the Parse
        // VideoFrameCopyToOptions algorithm with options.
        // Step 4. If combinedLayout is an exception, return a promise rejected with
        // combinedLayout.
        let (format, _, combined_layout) = match self.parse_copy_to_options(&resource, options) {
            Ok(parsed) => parsed,
            Err(error) => {
                promise.reject_error(cx, error);
                return promise;
            },
        };
        // Step 5. If destination.byteLength is less than combinedLayout's allocationSize,
        // return a promise rejected with a TypeError.
        if buffer_source_byte_length(&destination) < combined_layout.allocation_size {
            promise.reject_error(
                cx,
                Error::Type(c"destination is too small for the requested planes".to_owned()),
            );
            return promise;
        }

        // Step 6. If options.format is equal to one of RGBA, RGBX, BGRA, BGRX, convert the
        // frame to that format, using the frame's colour space.
        // The opaque equivalent of a planar format shares the layout of its leading planes.
        // A frame whose alpha was discarded refers to a resource that still has the alpha
        // channel: its pixels are opaque all the same.
        let alpha_discarded = self.format.get() != resource.format;
        let converted;
        let source_data: &[u8] = if is_rgb_format(format) &&
            (format != resource.format || alpha_discarded)
        {
            converted =
                resource.convert_to_rgb(format, self.color_space.color_space(), alpha_discarded);
            &converted
        } else {
            &resource.data
        };
        let source_format = format;

        // Step 7. Let planeLayouts be a new list.
        let mut plane_layouts = Vec::with_capacity(combined_layout.computed_layouts.len());
        // Step 8. Copy the rows of every plane, as described by its computed layout, into
        // destination.
        let copied = with_buffer_source_bytes_mut(&mut destination, cx.no_gc(), |bytes| {
            if bytes.len() < combined_layout.allocation_size {
                return false;
            }
            copy_planes(
                source_data,
                source_format,
                resource.coded_width,
                resource.coded_height,
                &combined_layout,
                bytes,
            );
            true
        });
        if !copied {
            // The bytes of the destination are not accessible: it is detached.
            promise.reject_error(
                cx,
                Error::Type(c"destination is detached or too small".to_owned()),
            );
            return promise;
        }
        for plane in &combined_layout.computed_layouts {
            plane_layouts.push(PlaneLayout {
                offset: plane.destination_offset as u32,
                stride: plane.destination_stride as u32,
            });
        }
        // Step 9. Resolve p with planeLayouts.
        promise.resolve_native(cx, &plane_layouts);
        promise
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-clone>
    fn Clone(&self, cx: &mut JSContext) -> Fallible<DomRoot<Self>> {
        // Step 1. If frame is detached, throw an InvalidStateError DOMException.
        let Some(resource) = self.resource() else {
            return Err(Error::InvalidState(Some("VideoFrame is closed".to_owned())));
        };
        // Step 2. Return the result of running the Clone VideoFrame algorithm with this.
        Ok(Self::new(cx, &self.global(), None, resource, self.state()))
    }

    /// <https://w3c.github.io/webcodecs/#dom-videoframe-close>
    fn Close(&self) {
        // <https://w3c.github.io/webcodecs/#close-videoframe>
        // Step 1. Assign null to frame's [[resource reference]].
        // Step 2. Assign true to frame's [[Detached]].
        self.resource.borrow_mut().take();
        // Step 3. Assign null to frame's format.
        // Step 4. Assign 0 to frame's [[coded width]], [[coded height]], [[visible left]],
        // [[visible top]], [[visible width]], [[visible height]], [[rotation]],
        // [[display width]], and [[display height]].
        self.visible_rect.set(PixelRect::default());
        self.rotation.set(0.0);
        self.display_width.set(0);
        self.display_height.set(0);
        // Step 5. Assign false to frame's [[flip]].
        self.flip.set(false);
    }
}
