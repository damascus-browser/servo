/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::Arc;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object_with_proto};

use crate::dom::bindings::buffer_source::get_buffer_source_slice;
use crate::dom::bindings::codegen::Bindings::AudioDataBinding::{
    AudioDataCopyToOptions, AudioDataInit, AudioDataMethods, AudioSampleFormat,
};
use crate::dom::bindings::codegen::UnionTypes::ArrayBufferViewOrArrayBuffer;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::webcodecs::{buffer_source_byte_length, with_buffer_source_bytes_mut};

/// The number of bytes used by one sample of `format`.
pub(crate) fn bytes_per_sample(format: AudioSampleFormat) -> usize {
    match format {
        AudioSampleFormat::U8 | AudioSampleFormat::U8_planar => 1,
        AudioSampleFormat::S16 | AudioSampleFormat::S16_planar => 2,
        AudioSampleFormat::S32 |
        AudioSampleFormat::S32_planar |
        AudioSampleFormat::F32 |
        AudioSampleFormat::F32_planar => 4,
    }
}

/// <https://w3c.github.io/webcodecs/#interleaved>
pub(crate) fn is_interleaved(format: AudioSampleFormat) -> bool {
    matches!(
        format,
        AudioSampleFormat::U8 |
            AudioSampleFormat::S16 |
            AudioSampleFormat::S32 |
            AudioSampleFormat::F32
    )
}

/// Reads the sample at `index` (counted in samples, not bytes) as a value in `[-1.0, 1.0]`.
fn read_sample(format: AudioSampleFormat, data: &[u8], index: usize) -> f64 {
    let offset = index * bytes_per_sample(format);
    match format {
        AudioSampleFormat::U8 | AudioSampleFormat::U8_planar => {
            (f64::from(data[offset]) - 128.0) / 128.0
        },
        AudioSampleFormat::S16 | AudioSampleFormat::S16_planar => {
            f64::from(i16::from_ne_bytes([data[offset], data[offset + 1]])) / 32768.0
        },
        AudioSampleFormat::S32 | AudioSampleFormat::S32_planar => {
            f64::from(i32::from_ne_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ])) / 2147483648.0
        },
        AudioSampleFormat::F32 | AudioSampleFormat::F32_planar => f64::from(f32::from_ne_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ])),
    }
}

/// Writes `value` (in `[-1.0, 1.0]`) as the sample at `index` (counted in samples).
fn write_sample(format: AudioSampleFormat, data: &mut [u8], index: usize, value: f64) {
    let offset = index * bytes_per_sample(format);
    match format {
        AudioSampleFormat::U8 | AudioSampleFormat::U8_planar => {
            data[offset] = (value * 128.0 + 128.0).round().clamp(0.0, 255.0) as u8;
        },
        AudioSampleFormat::S16 | AudioSampleFormat::S16_planar => {
            let sample = (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16;
            data[offset..offset + 2].copy_from_slice(&sample.to_ne_bytes());
        },
        AudioSampleFormat::S32 | AudioSampleFormat::S32_planar => {
            let sample = (value * 2147483648.0)
                .round()
                .clamp(-2147483648.0, 2147483647.0) as i32;
            data[offset..offset + 4].copy_from_slice(&sample.to_ne_bytes());
        },
        AudioSampleFormat::F32 | AudioSampleFormat::F32_planar => {
            data[offset..offset + 4].copy_from_slice(&(value as f32).to_ne_bytes());
        },
    }
}

/// The [media resource](https://w3c.github.io/webcodecs/#media-resource) referenced by an
/// [`AudioData`]. It is immutable and shared between clones.
pub(crate) struct AudioBufferResource {
    pub(crate) format: AudioSampleFormat,
    pub(crate) sample_rate: f32,
    pub(crate) number_of_frames: u32,
    pub(crate) number_of_channels: u32,
    /// The samples, in `format`, in native endianness.
    pub(crate) data: Vec<u8>,
}

impl AudioBufferResource {
    /// The index, in samples, of the sample for `channel` in `frame`.
    fn sample_index(&self, frame: usize, channel: usize) -> usize {
        if is_interleaved(self.format) {
            frame * self.number_of_channels as usize + channel
        } else {
            channel * self.number_of_frames as usize + frame
        }
    }

    /// The samples of this resource as interleaved 32 bit floats.
    pub(crate) fn to_interleaved_f32(&self) -> Vec<f32> {
        let frames = self.number_of_frames as usize;
        let channels = self.number_of_channels as usize;
        let mut samples = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            for channel in 0..channels {
                samples.push(
                    read_sample(self.format, &self.data, self.sample_index(frame, channel)) as f32,
                );
            }
        }
        samples
    }
}

/// <https://w3c.github.io/webcodecs/#audiodata-interface>
#[dom_struct]
pub(crate) struct AudioData {
    reflector_: Reflector,
    /// <https://w3c.github.io/webcodecs/#dom-audiodata-resource-reference-slot>
    ///
    /// `None` when [[Detached]] is true.
    #[no_trace]
    #[ignore_malloc_size_of = "shared with clones"]
    resource: DomRefCell<Option<Arc<AudioBufferResource>>>,
    /// <https://w3c.github.io/webcodecs/#dom-audiodata-timestamp-slot>
    timestamp: Cell<i64>,
}

impl AudioData {
    fn new_inherited(resource: Arc<AudioBufferResource>, timestamp: i64) -> Self {
        Self {
            reflector_: Reflector::new(),
            resource: DomRefCell::new(Some(resource)),
            timestamp: Cell::new(timestamp),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        resource: Arc<AudioBufferResource>,
        timestamp: i64,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(resource, timestamp)),
            global,
            proto,
        )
    }

    /// The media resource of this `AudioData`, or `None` if it is detached.
    pub(crate) fn resource(&self) -> Option<Arc<AudioBufferResource>> {
        self.resource.borrow().clone()
    }

    pub(crate) fn timestamp(&self) -> i64 {
        self.timestamp.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-duration>
    pub(crate) fn duration(&self) -> u64 {
        // Step 1. Let microsecondsPerSecond be 1,000,000.
        // Step 2. Let durationInSeconds be the result of dividing [[number of frames]] by
        // [[sample rate]].
        // Step 3. Return the product of durationInSeconds and microsecondsPerSecond.
        match self.resource.borrow().as_ref() {
            Some(resource) if resource.sample_rate > 0.0 => {
                (f64::from(resource.number_of_frames) / f64::from(resource.sample_rate) *
                    1_000_000.0) as u64
            },
            _ => 0,
        }
    }

    /// <https://w3c.github.io/webcodecs/#compute-copy-element-count>
    fn compute_copy_element_count(
        resource: &AudioBufferResource,
        options: &AudioDataCopyToOptions,
    ) -> Fallible<(AudioSampleFormat, usize)> {
        // Step 1. Let destFormat be the value of [[format]].
        // Step 2. If options.format exists, assign options.format to destFormat.
        let dest_format = options.format.unwrap_or(resource.format);

        // Step 3. If destFormat describes an interleaved AudioSampleFormat and
        // options.planeIndex is greater than 0, throw a RangeError.
        if is_interleaved(dest_format) {
            if options.planeIndex > 0 {
                return Err(Error::Range(
                    c"planeIndex must be 0 for interleaved formats".to_owned(),
                ));
            }
        }
        // Step 4. Otherwise, if destFormat describes a planar AudioSampleFormat and if
        // options.planeIndex is greater or equal to [[number of channels]], throw a RangeError.
        else if options.planeIndex >= resource.number_of_channels {
            return Err(Error::Range(
                c"planeIndex is greater than or equal to numberOfChannels".to_owned(),
            ));
        }

        // Step 5. If [[format]] does not equal destFormat and the User Agent does not support
        // the requested AudioSampleFormat conversion, throw a NotSupportedError DOMException.
        // All conversions between the eight sample formats are supported.

        // Step 6. Let frameCount be the number of frames in the plane identified by
        // options.planeIndex.
        let frame_count = resource.number_of_frames;

        // Step 7. If options.frameOffset is greater than or equal to frameCount, throw a
        // RangeError.
        if options.frameOffset >= frame_count {
            return Err(Error::Range(
                c"frameOffset is greater than or equal to numberOfFrames".to_owned(),
            ));
        }

        // Step 8. Let copyFrameCount be the difference of frameCount minus options.frameOffset.
        let mut copy_frame_count = frame_count - options.frameOffset;

        // Step 9. If options.frameCount exists:
        if let Some(requested) = options.frameCount {
            // Step 9.1. If options.frameCount is greater than copyFrameCount, throw a
            // RangeError.
            if requested > copy_frame_count {
                return Err(Error::Range(
                    c"frameCount exceeds the number of available frames".to_owned(),
                ));
            }
            // Step 9.2. Otherwise, assign options.frameCount to copyFrameCount.
            copy_frame_count = requested;
        }

        // Step 10. Let elementCount be copyFrameCount.
        let mut element_count = copy_frame_count as usize;
        // Step 11. If destFormat describes an interleaved AudioSampleFormat, multiply
        // elementCount by [[number of channels]].
        if is_interleaved(dest_format) {
            element_count *= resource.number_of_channels as usize;
        }
        // Step 12. Return elementCount.
        Ok((dest_format, element_count))
    }
}

impl AudioDataMethods<crate::DomTypeHolder> for AudioData {
    /// <https://w3c.github.io/webcodecs/#dom-audiodata-audiodata>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        init: &AudioDataInit,
    ) -> Fallible<DomRoot<Self>> {
        // Step 1. If init is not a valid AudioDataInit, throw a TypeError.
        // <https://w3c.github.io/webcodecs/#valid-audiodatainit>
        let sample_rate = *init.sampleRate;
        if sample_rate <= 0.0 {
            return Err(Error::Type(c"sampleRate must be positive".to_owned()));
        }
        if init.numberOfFrames == 0 {
            return Err(Error::Type(c"numberOfFrames must be positive".to_owned()));
        }
        if init.numberOfChannels == 0 {
            return Err(Error::Type(c"numberOfChannels must be positive".to_owned()));
        }
        let Some(total_size) = bytes_per_sample(init.format)
            .checked_mul(init.numberOfFrames as usize)
            .and_then(|size| size.checked_mul(init.numberOfChannels as usize))
        else {
            return Err(Error::Type(c"AudioDataInit is too large".to_owned()));
        };
        if buffer_source_byte_length(&init.data) < total_size {
            return Err(Error::Type(
                c"data is too small for the described samples".to_owned(),
            ));
        }

        // Step 4. Let resource be a media resource containing a copy of init.data.
        let data = get_buffer_source_slice(&init.data, cx.no_gc())
            .get(..total_size)
            .ok_or_else(|| Error::Type(c"data is detached".to_owned()))?
            .to_vec();
        let resource = Arc::new(AudioBufferResource {
            format: init.format,
            sample_rate,
            number_of_frames: init.numberOfFrames,
            number_of_channels: init.numberOfChannels,
            data,
        });

        // Step 3 and steps 5 to 7. Let frame be a new AudioData object, initialized from init
        // and referencing resource.
        Ok(Self::new(cx, global, proto, resource, init.timestamp))
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-format>
    fn GetFormat(&self) -> Option<AudioSampleFormat> {
        self.resource
            .borrow()
            .as_ref()
            .map(|resource| resource.format)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-samplerate>
    fn SampleRate(&self) -> Finite<f32> {
        Finite::wrap(
            self.resource
                .borrow()
                .as_ref()
                .map_or(0.0, |resource| resource.sample_rate),
        )
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-numberofframes>
    fn NumberOfFrames(&self) -> u32 {
        self.resource
            .borrow()
            .as_ref()
            .map_or(0, |resource| resource.number_of_frames)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-numberofchannels>
    fn NumberOfChannels(&self) -> u32 {
        self.resource
            .borrow()
            .as_ref()
            .map_or(0, |resource| resource.number_of_channels)
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-duration>
    fn Duration(&self) -> u64 {
        self.duration()
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-timestamp>
    fn Timestamp(&self) -> i64 {
        self.timestamp.get()
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-allocationsize>
    fn AllocationSize(&self, options: &AudioDataCopyToOptions) -> Fallible<u32> {
        // Step 1. If [[Detached]] is true, throw an InvalidStateError DOMException.
        let Some(resource) = self.resource() else {
            return Err(Error::InvalidState(Some("AudioData is closed".to_owned())));
        };
        // Step 2. Let copyElementCount be the result of running the Compute Copy Element Count
        // algorithm with options.
        // Step 3. Let destFormat be the value of [[format]].
        // Step 4. If options.format exists, assign options.format to destFormat.
        let (dest_format, element_count) = Self::compute_copy_element_count(&resource, options)?;
        // Step 5. Let bytesPerSample be the number of bytes per sample, as defined by the
        // destFormat.
        // Step 6. Return the product of multiplying bytesPerSample by copyElementCount.
        u32::try_from(bytes_per_sample(dest_format) * element_count)
            .map_err(|_| Error::Range(c"allocation size is too large".to_owned()))
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-copyto>
    fn CopyTo(
        &self,
        cx: &mut JSContext,
        mut destination: ArrayBufferViewOrArrayBuffer,
        options: &AudioDataCopyToOptions,
    ) -> ErrorResult {
        // Step 1. If [[Detached]] is true, throw an InvalidStateError DOMException.
        let Some(resource) = self.resource() else {
            return Err(Error::InvalidState(Some("AudioData is closed".to_owned())));
        };
        // Step 2. Let copyElementCount be the result of running the Compute Copy Element Count
        // algorithm with options.
        // Step 3. Let destFormat be the value of [[format]].
        // Step 4. If options.format exists, assign options.format to destFormat.
        let (dest_format, element_count) = Self::compute_copy_element_count(&resource, options)?;
        // Step 5. Let bytesPerSample be the number of bytes per sample, as defined by the
        // destFormat.
        // Step 6. If the product of multiplying bytesPerSample by copyElementCount is greater
        // than destination.byteLength, throw a RangeError.
        let byte_count = bytes_per_sample(dest_format) * element_count;
        if byte_count > buffer_source_byte_length(&destination) {
            return Err(Error::Range(
                c"destination is too small for the requested samples".to_owned(),
            ));
        }

        // Step 7. Let resource be the media resource referenced by [[resource reference]].
        // Step 8. Let planeFrames be the region of resource corresponding to
        // options.planeIndex.
        // Step 9. Copy elements of planeFrames into destination, starting with the frame
        // positioned at options.frameOffset and stopping after copyElementCount samples have
        // been copied. If destFormat does not equal [[format]], convert elements to the
        // destFormat AudioSampleFormat while making the copy.
        let channels = resource.number_of_channels as usize;
        let frame_offset = options.frameOffset as usize;
        let plane_index = options.planeIndex as usize;
        with_buffer_source_bytes_mut(&mut destination, cx.no_gc(), |bytes| {
            if bytes.len() < byte_count {
                return;
            }
            for element in 0..element_count {
                let (frame, channel) = if is_interleaved(dest_format) {
                    (frame_offset + element / channels, element % channels)
                } else {
                    (frame_offset + element, plane_index)
                };
                let source_index = resource.sample_index(frame, channel);
                if is_same_sample_type(dest_format, resource.format) {
                    // Copy the sample bytes verbatim, which keeps the copy exact.
                    let size = bytes_per_sample(dest_format);
                    bytes[element * size..(element + 1) * size].copy_from_slice(
                        &resource.data[source_index * size..(source_index + 1) * size],
                    );
                } else {
                    let value = read_sample(resource.format, &resource.data, source_index);
                    write_sample(dest_format, bytes, element, value);
                }
            }
        });
        Ok(())
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-clone>
    fn Clone(&self, cx: &mut JSContext) -> Fallible<DomRoot<Self>> {
        // Step 1. If [[Detached]] is true, throw an InvalidStateError DOMException.
        let Some(resource) = self.resource() else {
            return Err(Error::InvalidState(Some("AudioData is closed".to_owned())));
        };
        // Step 2. Return the result of running the Clone AudioData algorithm with this.
        Ok(Self::new(
            cx,
            &self.global(),
            None,
            resource,
            self.timestamp.get(),
        ))
    }

    /// <https://w3c.github.io/webcodecs/#dom-audiodata-close>
    fn Close(&self) {
        // <https://w3c.github.io/webcodecs/#close-audiodata>
        // Step 1. Assign true to data's [[Detached]] internal slot.
        // Step 2. Assign null to data's [[resource reference]].
        // Steps 3 to 6. Assign 0 to [[sample rate]], [[number of frames]] and
        // [[number of channels]], and null to [[format]].
        self.resource.borrow_mut().take();
    }
}

/// Whether two sample formats store samples with the same representation, differing only in
/// whether the channels are interleaved.
fn is_same_sample_type(a: AudioSampleFormat, b: AudioSampleFormat) -> bool {
    fn interleaved(format: AudioSampleFormat) -> AudioSampleFormat {
        match format {
            AudioSampleFormat::U8_planar => AudioSampleFormat::U8,
            AudioSampleFormat::S16_planar => AudioSampleFormat::S16,
            AudioSampleFormat::S32_planar => AudioSampleFormat::S32,
            AudioSampleFormat::F32_planar => AudioSampleFormat::F32,
            other => other,
        }
    }
    interleaved(a) == interleaved(b)
}
