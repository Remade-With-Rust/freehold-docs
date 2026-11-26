//! Decoding and encoding the pictures a document carries, on Remade With Rust codecs: PNG with
//! `rusty_png`, JPEG with `rusty_jpeg`, GIF with `rusty_gif` and WebP with `rusty_webp`. Every
//! crate that reads a picture's size, decodes one (screen, PNG/PDF export, wrap contours, colour
//! emoji, picture edits) or writes a PNG or JPEG comes through here.
//!
//! `image` stays as the pixel container (`DynamicImage`), for picture edits and resizing, and for
//! BMP and TIFF. Decoding returns the same `DynamicImage` variant `image` 0.25's own decoders
//! returned (16-bit PNGs stay 16-bit, a WebP without alpha is RGB, a JPEG is grey or RGB), and
//! honours the same `image::Limits`, so everything downstream is unchanged. JPEG pixels differ
//! from `image`'s (zune-jpeg) by a few levels: the two decoders round the IDCT and the chroma
//! upsampling differently.

use std::io::{Cursor, Write};

use image::{DynamicImage, ExtendedColorType, ImageBuffer, ImageFormat, Limits, Luma, LumaA, Rgb, Rgba};

/// What a picture's header says, read without decoding the pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub width: u32,
    pub height: u32,
    /// The pixel format [`decode`] returns: what `image::ImageDecoder::color_type` gave.
    pub color: image::ColorType,
}

/// A picture's size and pixel format within `limits`. The memory cap covers the header read too,
/// since reading it inflates metadata such as an ICC profile.
pub fn header(data: &[u8], limits: &Limits) -> Result<Header, String> {
    use image::ColorType as C;
    let (width, height, color) = match image::guess_format(data).map_err(|e| e.to_string())? {
        ImageFormat::Png => {
            use rusty_png::{BitDepth, ColorType};
            let max_bytes = usize::try_from(limits.max_alloc.unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
            let mut dec = rusty_png::Decoder::new_with_limits(Cursor::new(data), rusty_png::Limits { bytes: max_bytes });
            skip_metadata(&mut dec);
            dec.set_transformations(rusty_png::Transformations::EXPAND);
            let reader = dec.read_info().map_err(|e| e.to_string())?;
            let (color, depth) = reader.output_color_type();
            let color = match (color, depth) {
                (ColorType::Grayscale, BitDepth::Sixteen) => C::L16,
                (ColorType::GrayscaleAlpha, BitDepth::Sixteen) => C::La16,
                (ColorType::Rgb, BitDepth::Sixteen) => C::Rgb16,
                (ColorType::Rgba, BitDepth::Sixteen) => C::Rgba16,
                (ColorType::Grayscale, _) => C::L8,
                (ColorType::GrayscaleAlpha, _) => C::La8,
                (ColorType::Rgb, _) => C::Rgb8,
                (ColorType::Rgba, _) => C::Rgba8,
                (other, _) => return Err(format!("unsupported PNG colour type {other:?}")),
            };
            (reader.info().width, reader.info().height, color)
        }
        ImageFormat::Gif => {
            let dec = rusty_gif::DecodeOptions::new().read_info(Cursor::new(data)).map_err(|e| e.to_string())?;
            (u32::from(dec.width()), u32::from(dec.height()), C::Rgba8)
        }
        ImageFormat::WebP => {
            let dec = rusty_webp::WebPDecoder::new(Cursor::new(data)).map_err(|e| e.to_string())?;
            let (w, h) = dec.dimensions();
            (w, h, if dec.has_alpha() { C::Rgba8 } else { C::Rgb8 })
        }
        ImageFormat::Jpeg => {
            use rusty_jpeg::decode::PixelFormat;
            let mut dec = rusty_jpeg::decode::Decoder::new(data);
            dec.read_info().map_err(|e| e.to_string())?;
            let info = jpeg_takes(&dec).map_err(|e| e.to_string())?;
            let color = match info.pixel_format {
                PixelFormat::L8 => C::L8,
                PixelFormat::L16 => C::L16,
                PixelFormat::RGB24 | PixelFormat::CMYK32 => C::Rgb8,
            };
            (u32::from(info.width), u32::from(info.height), color)
        }
        _ => {
            use image::ImageDecoder;
            let mut reader = image::ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
            reader.limits(limits.clone());
            let dec = reader.into_decoder().map_err(|e| e.to_string())?;
            let (w, h) = dec.dimensions();
            (w, h, dec.color_type())
        }
    };
    check_limits(limits, width, height, 0)?;
    Ok(Header { width, height, color })
}

/// Width and height from the file's header, without decoding the pixels. `None` for data that
/// is not a picture `image` recognises, or whose header doesn't parse.
pub fn dimensions(data: &[u8]) -> Option<(u32, u32)> {
    match image::guess_format(data).ok()? {
        ImageFormat::Png => png_dimensions(data),
        ImageFormat::Gif => {
            let dec = rusty_gif::DecodeOptions::new().read_info(Cursor::new(data)).ok()?;
            Some((u32::from(dec.width()), u32::from(dec.height())))
        }
        ImageFormat::WebP => rusty_webp::WebPDecoder::new(Cursor::new(data)).ok().map(|d| d.dimensions()),
        ImageFormat::Jpeg => {
            let mut dec = rusty_jpeg::decode::Decoder::new(data);
            dec.read_info().ok()?;
            jpeg_takes(&dec).ok().map(|i| (u32::from(i.width), u32::from(i.height)))
        }
        _ => image::ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?.into_dimensions().ok(),
    }
}

/// Width and height from a PNG's header; `None` for anything that isn't a readable PNG.
pub fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let mut dec = rusty_png::Decoder::new(Cursor::new(data));
    let info = dec.read_header_info().ok()?;
    Some((info.width, info.height))
}

/// Decodes a picture of any supported format within `limits` (width, height and allocation caps,
/// as `image::ImageReader::limits` applied them).
pub fn decode(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    match image::guess_format(data).map_err(|e| e.to_string())? {
        ImageFormat::Png => decode_png(data, limits),
        ImageFormat::Gif => decode_gif(data, limits),
        ImageFormat::WebP => decode_webp(data, limits),
        ImageFormat::Jpeg => decode_jpeg(data, limits),
        _ => {
            let mut reader = image::ImageReader::new(Cursor::new(data)).with_guessed_format().map_err(|e| e.to_string())?;
            reader.limits(limits.clone());
            reader.decode().map_err(|e| e.to_string())
        }
    }
}

/// [`decode`] with `image`'s default limits (what `image::load_from_memory` applied).
pub fn load(data: &[u8]) -> Result<DynamicImage, String> {
    decode(data, &Limits::default())
}

fn check_limits(limits: &Limits, width: u32, height: u32, bytes: u64) -> Result<(), String> {
    if limits.max_image_width.is_some_and(|m| width > m) || limits.max_image_height.is_some_and(|m| height > m) {
        return Err(format!("picture is {width}×{height}, over the size limit"));
    }
    if limits.max_alloc.is_some_and(|m| bytes > m) {
        return Err("picture cannot be decoded within the memory limit".into());
    }
    Ok(())
}

fn bad_size() -> String {
    "picture pixel buffer does not match its size".into()
}

/// Nothing here reads a PNG's ICC profile or text, and inflating them is the one thing a header
/// read can spend memory on: a hostile font can claim a tiny glyph and carry a huge profile. So
/// they aren't read at all, which is stricter than holding them to a budget.
fn skip_metadata<R: std::io::BufRead + std::io::Seek>(dec: &mut rusty_png::Decoder<R>) {
    dec.set_ignore_iccp_chunk(true);
    dec.set_ignore_text_chunk(true);
}

/// Decodes a PNG (only) within `limits`.
pub fn decode_png(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    use rusty_png::{BitDepth, ColorType};
    let max_bytes = usize::try_from(limits.max_alloc.unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
    let mut dec = rusty_png::Decoder::new_with_limits(Cursor::new(data), rusty_png::Limits { bytes: max_bytes });
    skip_metadata(&mut dec);
    // EXPAND: palette to RGB(A), low bit depths to 8 and tRNS to alpha; 16-bit samples are kept.
    dec.set_transformations(rusty_png::Transformations::EXPAND);
    let mut reader = dec.read_info().map_err(|e| e.to_string())?;
    let (color, depth) = reader.output_color_type();
    let (width, height) = (reader.info().width, reader.info().height);
    check_limits(limits, width, height, reader.output_buffer_size() as u64)?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let out = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    buf.truncate(out.buffer_size());
    let image = match (color, depth) {
        (ColorType::Grayscale, BitDepth::Eight) => {
            DynamicImage::ImageLuma8(ImageBuffer::<Luma<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?)
        }
        (ColorType::GrayscaleAlpha, BitDepth::Eight) => {
            DynamicImage::ImageLumaA8(ImageBuffer::<LumaA<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?)
        }
        (ColorType::Rgb, BitDepth::Eight) => DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?),
        (ColorType::Rgba, BitDepth::Eight) => {
            DynamicImage::ImageRgba8(ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?)
        }
        (color, BitDepth::Sixteen) => {
            // PNG samples are big-endian; image keeps them as native u16.
            let samples: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|&c| u16::from_be_bytes(c)).collect();
            match color {
                ColorType::Grayscale => {
                    DynamicImage::ImageLuma16(ImageBuffer::<Luma<u16>, _>::from_raw(width, height, samples).ok_or_else(bad_size)?)
                }
                ColorType::GrayscaleAlpha => {
                    DynamicImage::ImageLumaA16(ImageBuffer::<LumaA<u16>, _>::from_raw(width, height, samples).ok_or_else(bad_size)?)
                }
                ColorType::Rgb => DynamicImage::ImageRgb16(ImageBuffer::<Rgb<u16>, _>::from_raw(width, height, samples).ok_or_else(bad_size)?),
                ColorType::Rgba => DynamicImage::ImageRgba16(ImageBuffer::<Rgba<u16>, _>::from_raw(width, height, samples).ok_or_else(bad_size)?),
                other => return Err(format!("unsupported PNG colour type {other:?}")),
            }
        }
        (other, depth) => return Err(format!("unsupported PNG colour type {other:?} at {depth:?}")),
    };
    Ok(image)
}

/// The first frame of a GIF on its full canvas as RGBA (what `image`'s GIF decoder returned):
/// the frame at its offset, transparent black around it, transparent pixels keeping their
/// palette colour with alpha 0.
fn decode_gif(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    let mut opts = rusty_gif::DecodeOptions::new();
    opts.set_color_output(rusty_gif::ColorOutput::RGBA);
    let mut dec = opts.read_info(Cursor::new(data)).map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(dec.width()), u32::from(dec.height()));
    check_limits(limits, width, height, u64::from(width) * u64::from(height) * 4)?;
    let (cw, ch) = (width as usize, height as usize);
    let mut canvas = vec![0u8; cw * ch * 4];
    let frame = dec.read_next_frame().map_err(|e| e.to_string())?.ok_or("GIF without a frame")?;
    let (fl, ft, fw) = (usize::from(frame.left), usize::from(frame.top), usize::from(frame.width));
    if fw > 0 {
        for (y, row) in frame.buffer.chunks_exact(fw * 4).enumerate() {
            let cy = ft + y;
            if cy >= ch {
                break;
            }
            let n = fw.min(cw.saturating_sub(fl));
            let at = (cy * cw + fl) * 4;
            if let (Some(dst), Some(src)) = (canvas.get_mut(at..at + n * 4), row.get(..n * 4)) {
                dst.copy_from_slice(src);
            }
        }
    }
    Ok(DynamicImage::ImageRgba8(ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, canvas).ok_or_else(bad_size)?))
}

/// A WebP (still, or an animation's first frame): RGBA with alpha, RGB without.
fn decode_webp(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    let mut dec = rusty_webp::WebPDecoder::new(Cursor::new(data)).map_err(|e| e.to_string())?;
    let (width, height) = dec.dimensions();
    let alpha = dec.has_alpha();
    let len = dec.output_buffer_size().ok_or("WebP picture is too large")?;
    check_limits(limits, width, height, len as u64)?;
    let mut buf = vec![0u8; len];
    dec.read_image(&mut buf).map_err(|e| e.to_string())?;
    let image = if alpha {
        DynamicImage::ImageRgba8(ImageBuffer::<Rgba<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?)
    } else {
        DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, buf).ok_or_else(bad_size)?)
    };
    Ok(image)
}

/// The header of a JPEG Docs reads, once `read_info` has succeeded: the layouts rusty_jpeg 0.4.7
/// decoded, plus arithmetic coding at 8 bits. Samples wider than 8 bits stay where 0.4.7 left
/// them: lossless grey is read (`Luma16`, unscaled, as before); 12-bit DCT, wide lossless colour
/// and two-component lossless are refused, as before, by [`header`] and [`dimensions`] too.
fn jpeg_takes(dec: &rusty_jpeg::decode::Decoder<&[u8]>) -> Result<rusty_jpeg::decode::ImageInfo, rusty_jpeg::decode::Error> {
    use rusty_jpeg::decode::{CodingProcess, Error, UnsupportedFeature};
    let frame = dec.frame_header().ok_or_else(|| Error::Format("JPEG without a frame".into()))?;
    if frame.precision > 8 && (frame.coding_process != CodingProcess::Lossless || frame.components != 1) {
        return Err(Error::Unsupported(UnsupportedFeature::SamplePrecision(frame.precision)));
    }
    dec.info().ok_or(Error::Unsupported(UnsupportedFeature::ComponentCount(frame.components)))
}

/// rusty_jpeg 0.4.9 and later recover every damaged stream, as libjpeg-turbo does, and list what
/// they repaired. Docs keeps what it opened with 0.4.7: a file cut short still opens (0.4.7 with
/// the end-of-image retry in [`decode_jpeg`]), and so does a scan that ends early or stray bytes
/// between segments (0.4.7 read past both without a word). Anything else, a bad Huffman or
/// arithmetic code, restart markers out of step or a component with no scan at all, refuses the
/// picture, as 0.4.7 did.
fn jpeg_damage_kept(dec: &rusty_jpeg::decode::Decoder<&[u8]>) -> Result<(), rusty_jpeg::decode::Error> {
    use rusty_jpeg::decode::{Error, Warning};
    match dec.warnings().iter().find(|w| !matches!(w, Warning::Truncated | Warning::SegmentEndedEarly | Warning::ExtraneousBytes)) {
        Some(w) => Err(Error::Format(format!("damaged JPEG: {w}"))),
        None => Ok(()),
    }
}

/// A JPEG as `image` 0.25 returned it: grey stays grey, colour (YCbCr, RGB, CMYK, YCCK) is RGB.
/// Like `image`, a file cut short (often only its end-of-image marker is missing) still opens;
/// other damage is judged by [`jpeg_damage_kept`].
fn decode_jpeg(data: &[u8], limits: &Limits) -> Result<DynamicImage, String> {
    use rusty_jpeg::decode::{Decoder, Error, ImageInfo, PixelFormat};
    let run = |bytes: &[u8]| -> Result<(Vec<u8>, ImageInfo), Error> {
        // Not strict: damage is decoded and then judged by `jpeg_damage_kept`.
        let mut dec = Decoder::new(bytes);
        dec.read_info()?;
        let info = jpeg_takes(&dec)?;
        let bytes_per_pixel = match info.pixel_format {
            PixelFormat::L8 => 1,
            PixelFormat::L16 => 2,
            PixelFormat::RGB24 => 3,
            PixelFormat::CMYK32 => 4,
        };
        let bytes = u64::from(info.width) * u64::from(info.height) * bytes_per_pixel;
        check_limits(limits, u32::from(info.width), u32::from(info.height), bytes).map_err(Error::Format)?;
        if let Some(max) = limits.max_alloc {
            dec.set_max_decoding_buffer_size(usize::try_from(max).unwrap_or(usize::MAX));
        }
        let pixels = dec.decode()?;
        jpeg_damage_kept(&dec)?;
        let info = dec.info().ok_or_else(|| Error::Format("JPEG without a frame".into()))?;
        Ok((pixels, info))
    };
    let (pixels, info) = match run(data) {
        Err(Error::UnexpectedEof) => {
            let mut padded = Vec::with_capacity(data.len() + 2);
            padded.extend_from_slice(data);
            padded.extend_from_slice(&[0xFF, 0xD9]);
            run(&padded)
        }
        other => other,
    }
    .map_err(|e| e.to_string())?;
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    let image = match info.pixel_format {
        PixelFormat::L8 => DynamicImage::ImageLuma8(ImageBuffer::<Luma<u8>, _>::from_raw(width, height, pixels).ok_or_else(bad_size)?),
        PixelFormat::L16 => {
            let samples: Vec<u16> = pixels.as_chunks::<2>().0.iter().map(|&c| u16::from_ne_bytes(c)).collect();
            DynamicImage::ImageLuma16(ImageBuffer::<Luma<u16>, _>::from_raw(width, height, samples).ok_or_else(bad_size)?)
        }
        PixelFormat::RGB24 => DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, pixels).ok_or_else(bad_size)?),
        PixelFormat::CMYK32 => {
            // rusty_jpeg returns ink amounts (0 = no ink); convert naively to RGB, without ICC.
            let rgb = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|&[c, m, y, k]| {
                    let k = 255 - u32::from(k);
                    let f = |ink: u8| ((255 - u32::from(ink)) * k / 255) as u8;
                    [f(c), f(m), f(y)]
                })
                .collect();
            DynamicImage::ImageRgb8(ImageBuffer::<Rgb<u8>, _>::from_raw(width, height, rgb).ok_or_else(bad_size)?)
        }
    };
    Ok(image)
}

/// Writes `pixels` (laid out as `image` lays out `color`: 16-bit samples native-endian) as a PNG
/// with the settings `image` 0.25 used by default (fast deflate, adaptive filter). 8- and 16-bit
/// grey, grey+alpha, RGB and RGBA, as `image`'s PNG encoder accepted.
pub fn write_png<W: Write>(w: W, width: u32, height: u32, color: ExtendedColorType, pixels: &[u8]) -> Result<(), String> {
    use rusty_png::{BitDepth, ColorType};
    let (ct, depth) = match color {
        ExtendedColorType::L8 => (ColorType::Grayscale, BitDepth::Eight),
        ExtendedColorType::La8 => (ColorType::GrayscaleAlpha, BitDepth::Eight),
        ExtendedColorType::Rgb8 => (ColorType::Rgb, BitDepth::Eight),
        ExtendedColorType::Rgba8 => (ColorType::Rgba, BitDepth::Eight),
        ExtendedColorType::L16 => (ColorType::Grayscale, BitDepth::Sixteen),
        ExtendedColorType::La16 => (ColorType::GrayscaleAlpha, BitDepth::Sixteen),
        ExtendedColorType::Rgb16 => (ColorType::Rgb, BitDepth::Sixteen),
        ExtendedColorType::Rgba16 => (ColorType::Rgba, BitDepth::Sixteen),
        other => return Err(format!("a {other:?} picture can't be written as PNG")),
    };
    let expected = u64::from(width) * u64::from(height) * u64::from(color.bits_per_pixel()) / 8;
    if pixels.len() as u64 != expected {
        return Err(bad_size());
    }
    let mut enc = rusty_png::Encoder::new(w, width, height);
    enc.set_color(ct);
    enc.set_depth(depth);
    enc.set_compression(rusty_png::Compression::Fast);
    enc.set_adaptive_filter(rusty_png::AdaptiveFilterType::Adaptive);
    let mut writer = enc.write_header().map_err(|e| e.to_string())?;
    if depth == BitDepth::Sixteen {
        // PNG samples are big-endian.
        let be: Vec<u8> = pixels.as_chunks::<2>().0.iter().flat_map(|&c| u16::from_ne_bytes(c).to_be_bytes()).collect();
        writer.write_image_data(&be).map_err(|e| e.to_string())?;
    } else {
        writer.write_image_data(pixels).map_err(|e| e.to_string())?;
    }
    writer.finish().map_err(|e| e.to_string())
}

/// `img` as PNG bytes (what `DynamicImage::write_to(.., ImageFormat::Png)` produced).
pub fn encode_png(img: &DynamicImage) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_png(&mut out, img.width(), img.height(), img.color().into(), img.as_bytes())?;
    Ok(out)
}

/// Straight 8-bit RGBA as PNG bytes.
pub fn encode_png_rgba8(width: u32, height: u32, pixels: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    write_png(&mut out, width, height, ExtendedColorType::Rgba8, pixels)?;
    Ok(out)
}

/// 8-bit RGB as a baseline JPEG at `quality` (1-100), with rusty_jpeg's default chroma
/// subsampling (4:2:0 below quality 90, 4:4:4 from 90).
pub fn encode_jpeg_rgb8(width: u32, height: u32, rgb: &[u8], quality: u8) -> Result<Vec<u8>, String> {
    let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
        return Err(format!("a {width}×{height} picture is too large for JPEG"));
    };
    if rgb.len() as u64 != u64::from(width) * u64::from(height) * 3 {
        return Err(bad_size());
    }
    let mut out = Vec::new();
    rusty_jpeg::encode::Encoder::new(&mut out, quality.clamp(1, 100))
        .encode(rgb, w, h, rusty_jpeg::encode::ColorType::Rgb)
        .map_err(|e| e.to_string())?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgba(w: u32, h: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(w, h, |x, y| Rgba([(x * 13) as u8, (y * 29) as u8, (x * y) as u8, (255 - x) as u8]))
    }

    #[test]
    fn png_round_trips_every_colour_type() {
        let base = DynamicImage::ImageRgba8(rgba(37, 21));
        for img in [
            DynamicImage::ImageLuma8(base.to_luma8()),
            DynamicImage::ImageLumaA8(base.to_luma_alpha8()),
            DynamicImage::ImageRgb8(base.to_rgb8()),
            base.clone(),
            DynamicImage::ImageLuma16(base.to_luma16()),
            DynamicImage::ImageLumaA16(base.to_luma_alpha16()),
            DynamicImage::ImageRgb16(base.to_rgb16()),
            DynamicImage::ImageRgba16(base.to_rgba16()),
        ] {
            let png = encode_png(&img).unwrap();
            assert_eq!(dimensions(&png), Some((37, 21)));
            let back = load(&png).unwrap();
            assert_eq!(back, img, "{:?}", img.color());
        }
    }

    #[test]
    fn png_limits_are_honoured() {
        let png = encode_png_rgba8(40, 30, rgba(40, 30).as_raw()).unwrap();
        let mut limits = Limits::default();
        limits.max_image_width = Some(39);
        assert!(decode(&png, &limits).is_err());
        let mut limits = Limits::default();
        limits.max_alloc = Some(40 * 30 * 4 - 1);
        assert!(decode(&png, &limits).is_err());
        assert!(decode(&png, &Limits::default()).is_ok());
    }

    #[test]
    fn wrong_sizes_and_float_pictures_are_errors_not_panics() {
        assert!(encode_png_rgba8(4, 4, &[0; 15]).is_err());
        assert!(encode_png(&DynamicImage::ImageRgb32F(image::Rgb32FImage::new(2, 2))).is_err());
        assert!(load(b"\x89PNG\r\n\x1a\n garbage").is_err());
        assert!(load(b"GIF89a garbage").is_err());
        assert!(load(b"RIFF\0\0\0\0WEBPVP8 garbage").is_err());
        assert_eq!(dimensions(b"not a picture"), None);
    }

    #[test]
    fn gif_first_frame_lands_on_its_canvas() {
        // A 4×3 canvas with one 2×2 frame at (1, 1), palette red/green, index 1 transparent.
        let mut gif = Vec::new();
        {
            let mut enc = rusty_gif::Encoder::new(&mut gif, 4, 3, &[]).unwrap();
            let frame = rusty_gif::Frame {
                left: 1,
                top: 1,
                width: 2,
                height: 2,
                buffer: std::borrow::Cow::Borrowed(&[0, 1, 1, 0]),
                palette: Some(vec![255, 0, 0, 0, 255, 0]),
                transparent: Some(1),
                ..rusty_gif::Frame::default()
            };
            enc.write_frame(&frame).unwrap();
        }
        assert_eq!(dimensions(&gif), Some((4, 3)));
        let img = load(&gif).unwrap().into_rgba8();
        assert_eq!(img.dimensions(), (4, 3));
        assert_eq!(img.get_pixel(0, 0).0, [0, 0, 0, 0]);
        assert_eq!(img.get_pixel(1, 1).0, [255, 0, 0, 255]);
        assert_eq!(img.get_pixel(2, 1).0, [0, 255, 0, 0]);
        assert_eq!(img.get_pixel(2, 2).0, [255, 0, 0, 255]);
    }

    #[test]
    fn webp_lossless_round_trips() {
        let src = rgba(19, 7);
        let mut webp = Vec::new();
        rusty_webp::WebPEncoder::new(&mut webp).encode(src.as_raw(), 19, 7, rusty_webp::ColorType::Rgba8).unwrap();
        assert_eq!(dimensions(&webp), Some((19, 7)));
        assert_eq!(load(&webp).unwrap(), DynamicImage::ImageRgba8(src.clone()));
        let rgb = DynamicImage::ImageRgba8(src).to_rgb8();
        let mut webp = Vec::new();
        rusty_webp::WebPEncoder::new(&mut webp).encode(rgb.as_raw(), 19, 7, rusty_webp::ColorType::Rgb8).unwrap();
        assert_eq!(load(&webp).unwrap(), DynamicImage::ImageRgb8(rgb));
    }

    #[test]
    fn jpeg_round_trips_and_a_missing_end_marker_still_opens() {
        let rgb = image::RgbImage::from_fn(40, 24, |x, y| Rgb([(x * 6) as u8, (y * 10) as u8, 128]));
        let jpeg = encode_jpeg_rgb8(40, 24, rgb.as_raw(), 92).unwrap();
        assert_eq!(dimensions(&jpeg), Some((40, 24)));
        let back = load(&jpeg).unwrap();
        assert_eq!((back.color(), back.width(), back.height()), (image::ColorType::Rgb8, 40, 24));
        let worst = back.as_bytes().iter().zip(rgb.as_raw()).map(|(&a, &b)| a.abs_diff(b)).max().unwrap();
        assert!(worst <= 12, "{worst}");
        // Without its end-of-image marker the picture decodes to the same pixels.
        assert_eq!(load(&jpeg[..jpeg.len() - 2]).unwrap(), back);
        let mut limits = Limits::default();
        limits.max_image_width = Some(39);
        assert!(decode(&jpeg, &limits).is_err());
        assert!(encode_jpeg_rgb8(70_000, 1, &[0; 210_000], 80).is_err());
        assert!(encode_jpeg_rgb8(4, 4, &[0; 47], 80).is_err());
    }

    /// A 64×64 colour gradient as JPEG, with a restart marker after every MCU when `restart`.
    fn gradient_jpeg(restart: bool) -> Vec<u8> {
        let rgb = image::RgbImage::from_fn(64, 64, |x, y| Rgb([(x * 4) as u8, (y * 4) as u8, ((x + y) * 2) as u8]));
        let mut out = Vec::new();
        let mut enc = rusty_jpeg::encode::Encoder::new(&mut out, 90);
        if restart {
            enc.set_restart_interval(1);
        }
        enc.encode(rgb.as_raw(), 64, 64, rusty_jpeg::encode::ColorType::Rgb).unwrap();
        out
    }

    /// Offsets of the first SOS marker and of the first byte of its entropy-coded data.
    fn first_scan(j: &[u8]) -> (usize, usize) {
        let sos = j.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
        (sos, sos + 2 + usize::from(u16::from_be_bytes([j[sos + 2], j[sos + 3]])))
    }

    /// What rusty_jpeg says about `data` on its own (it recovers by default).
    fn rusty_warnings(data: &[u8]) -> Vec<rusty_jpeg::decode::Warning> {
        let mut dec = rusty_jpeg::decode::Decoder::new(data);
        dec.decode().expect("rusty_jpeg recovers it");
        dec.warnings().to_vec()
    }

    #[test]
    fn a_jpeg_cut_short_or_with_stray_bytes_still_opens_as_with_rusty_jpeg_0_4_7() {
        use rusty_jpeg::decode::Warning;
        let whole = gradient_jpeg(false);
        let image = load(&whole).unwrap();
        assert!(whole.ends_with(&[0xFF, 0xD9]));
        // Only the end-of-image marker missing: the same picture.
        let no_eoi = &whole[..whole.len() - 2];
        assert!(rusty_warnings(no_eoi).contains(&Warning::Truncated));
        assert_eq!(load(no_eoi).unwrap().as_bytes(), image.as_bytes());
        // Cut in the middle of the scan: opens at full size, and its header still reads.
        let (sos, data) = first_scan(&whole);
        let cut = &whole[..data + (whole.len() - data) / 2];
        assert!(rusty_warnings(cut).contains(&Warning::Truncated));
        let picture = load(cut).unwrap();
        assert_eq!((picture.width(), picture.height()), (64, 64));
        assert_eq!(dimensions(cut), Some((64, 64)));
        assert_eq!(header(cut, &Limits::default()).map(|h| (h.width, h.height, h.color)), Ok((64, 64, image::ColorType::Rgb8)));
        // Bytes between two segments: skipped, the same picture.
        let stray = [&whole[..sos], &[0x5A; 16][..], &whole[sos..]].concat();
        assert!(rusty_warnings(&stray).contains(&Warning::ExtraneousBytes));
        assert_eq!(load(&stray).unwrap().as_bytes(), image.as_bytes());
    }

    #[test]
    fn a_corrupt_jpeg_is_refused_as_with_rusty_jpeg_0_4_7_though_rusty_jpeg_recovers_it() {
        use rusty_jpeg::decode::Warning;
        // Entropy data of all one bits: no Huffman code is all ones.
        let whole = gradient_jpeg(false);
        let (_, data) = first_scan(&whole);
        let mut bad_code = whole.clone();
        for i in (data + 8..data + 40).step_by(2) {
            bad_code[i] = 0xFF;
            bad_code[i + 1] = 0x00;
        }
        assert!(rusty_warnings(&bad_code).contains(&Warning::BadHuffmanCode));
        assert!(load(&bad_code).is_err());
        assert!(decode(&bad_code, &Limits::default()).is_err());
        // The first two restart markers swapped.
        let mut swapped = gradient_jpeg(true);
        let (_, data) = first_scan(&swapped);
        let rst: Vec<usize> =
            (data..swapped.len() - 1).filter(|&i| swapped[i] == 0xFF && (0xD0..=0xD7).contains(&swapped[i + 1])).take(2).collect();
        assert_eq!(rst.len(), 2);
        swapped.swap(rst[0] + 1, rst[1] + 1);
        assert!(rusty_warnings(&swapped).contains(&Warning::RestartMarkerMismatch));
        assert!(load(&swapped).is_err());
    }

    #[test]
    fn a_12_bit_jpeg_is_refused_as_with_rusty_jpeg_0_4_7_though_rusty_jpeg_reads_its_header() {
        // The frame header of a baseline JPEG relabelled as 12-bit extended DCT (SOF1).
        let mut twelve = gradient_jpeg(false);
        let sof = twelve.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
        twelve[sof + 1] = 0xC1;
        twelve[sof + 4] = 12;
        let mut dec = rusty_jpeg::decode::Decoder::new(twelve.as_slice());
        dec.read_info().expect("rusty_jpeg reads a 12-bit header");
        assert_eq!(dec.frame_header().map(|f| f.precision), Some(12));
        assert!(header(&twelve, &Limits::default()).is_err());
        assert_eq!(dimensions(&twelve), None);
        assert!(load(&twelve).is_err());
    }
}
