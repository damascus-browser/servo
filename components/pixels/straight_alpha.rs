/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! Decoding of images into RGBA pixels whose colour channels are not premultiplied by alpha.
//!
//! [`crate::load_from_memory`] stores premultiplied pixels, which can not be converted back
//! to the exact values of the encoded image. APIs that expose the decoded pixels directly,
//! such as WebCodecs' `ImageDecoder`, need the exact values.

use std::time::Duration;

use image::metadata::LoopCount;
use image::{AnimationDecoder, DynamicImage, ImageDecoder};

use crate::decoding::{DefaultImageDecoder, ImageFormat, ServoImageDecoder};
use crate::{Repeat, detect_image_format};

/// One decoded frame of a [`StraightAlphaImage`].
pub struct StraightAlphaFrame {
    pub width: u32,
    pub height: u32,
    /// How long this frame is shown, for animated images.
    pub delay: Option<Duration>,
    /// `width * height` RGBA pixels, not premultiplied by alpha.
    pub rgba: Vec<u8>,
}

/// An image decoded by [`decode_straight_alpha`].
pub struct StraightAlphaImage {
    /// The MIME type of the format that the image was decoded as.
    pub mime_type: &'static str,
    /// Whether the image is an animation.
    pub animated: bool,
    /// How often the animation repeats, for animated images.
    pub repeat: Option<Repeat>,
    pub frames: Vec<StraightAlphaFrame>,
}

/// The MIME type of the image format of `buffer`, determined from its signature.
pub fn sniff_image_mime_type(buffer: &[u8]) -> Option<&'static str> {
    Some(mime_type(&detect_image_format(buffer).ok()?))
}

fn mime_type(format: &ImageFormat) -> &'static str {
    match format {
        ImageFormat::Gif => "image/gif",
        ImageFormat::Jpeg => "image/jpeg",
        ImageFormat::Png => "image/png",
        ImageFormat::WebP => "image/webp",
        ImageFormat::Bmp => "image/bmp",
        ImageFormat::Ico | ImageFormat::Cur => "image/x-icon",
    }
}

/// Decodes every frame of the image in `buffer` to RGBA pixels that are not premultiplied.
pub fn decode_straight_alpha(buffer: &[u8]) -> Option<StraightAlphaImage> {
    let format = detect_image_format(buffer).ok()?;
    let mime_type = mime_type(&format);
    let image_decoder = DefaultImageDecoder::make_decoder(format, buffer).ok()?;

    if !image_decoder.is_animated() {
        let mut decoder = image_decoder.decoder();
        let orientation = decoder.orientation();
        let mut dynamic_image = DynamicImage::from_decoder(decoder).ok()?;
        if let Ok(orientation) = orientation {
            dynamic_image.apply_orientation(orientation);
        }
        let rgba = dynamic_image.into_rgba8();
        return Some(StraightAlphaImage {
            mime_type,
            animated: false,
            repeat: None,
            frames: vec![StraightAlphaFrame {
                width: rgba.width(),
                height: rgba.height(),
                delay: None,
                rgba: rgba.into_vec(),
            }],
        });
    }

    let animated_decoder = image_decoder.animated_decoder();
    let repeat = match animated_decoder.loop_count() {
        LoopCount::Finite(count) => Repeat::Finite(count),
        LoopCount::Infinite => Repeat::Infinite,
    };
    // This uses `map_while`, because the first non-decodable frame seems to send the frame
    // iterator into an infinite loop. See <https://github.com/image-rs/image/issues/2442>.
    let frames: Vec<StraightAlphaFrame> = animated_decoder
        .into_frames()
        .map_while(|frame| {
            let frame = frame.ok()?;
            let delay = Duration::from(frame.delay());
            let rgba = frame.into_buffer();
            Some(StraightAlphaFrame {
                width: rgba.width(),
                height: rgba.height(),
                delay: Some(delay),
                rgba: rgba.into_vec(),
            })
        })
        .collect();
    if frames.is_empty() {
        return None;
    }
    Some(StraightAlphaImage {
        mime_type,
        animated: true,
        repeat: Some(repeat),
        frames,
    })
}
