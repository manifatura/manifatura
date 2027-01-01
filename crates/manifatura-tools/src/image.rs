//! An image file, as `read` returns it: checked, upright, and within what providers take.

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageError, ImageFormat, ImageReader};
use manifatura_core::Media;

/// The longest side sent. Providers shrink larger ones, or refuse them in a request with many.
const MAX_SIDE: u32 = 2_000;
/// The most base64 sent: under the 5 MB the strictest provider takes.
const MAX_BASE64: usize = 4_500_000;
/// The most pixels opened, for a small file that says it is huge.
const MAX_PIXELS: u64 = 100_000_000;

pub(crate) struct Image {
    pub media: Media,
    /// What it is, for the text that goes with it.
    pub about: String,
}

/// The type of an image `read` shows, from its first bytes; `None` for any other file.
pub(crate) fn kind(bytes: &[u8]) -> Option<ImageFormat> {
    use ImageFormat::{Gif, Jpeg, Png, WebP};
    image::guess_format(bytes)
        .ok()
        .filter(|f| matches!(f, Png | Jpeg | Gif | WebP))
}

pub(crate) fn name(kind: ImageFormat) -> &'static str {
    match kind {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Gif => "GIF",
        _ => "WebP",
    }
}

/// Opens an image of type `kind`. It is always decoded: a session sends it with every later
/// request, and a damaged one would make each of them fail.
pub(crate) fn open(bytes: &[u8], kind: ImageFormat) -> Result<Image, String> {
    let why = |e: ImageError| e.to_string();
    let mut decoder = ImageReader::with_format(Cursor::new(bytes), kind)
        .into_decoder()
        .map_err(why)?;
    let (w, h) = decoder.dimensions();
    if u64::from(w) * u64::from(h) > MAX_PIXELS {
        return Err(format!("{w}x{h} pixels is too large to open"));
    }
    let turn = decoder.orientation().map_err(why)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(why)?;
    image.apply_orientation(turn);
    let (w, h) = (image.width(), image.height());

    let fits = w.max(h) <= MAX_SIDE && base64_len(bytes.len()) <= MAX_BASE64;
    // Not every provider takes a GIF, and none shows more than its first frame.
    let as_is = fits && turn == Orientation::NoTransforms && kind != ImageFormat::Gif;
    let (bytes, sent, side) = if as_is {
        (bytes.to_vec(), kind, (w, h))
    } else {
        encode(image, kind).map_err(why)?
    };
    let mut about = format!("{} image, {w}x{h} pixels", name(kind));
    if side != (w, h) {
        let scale = f64::from(w.max(h)) / f64::from(side.0.max(side.1));
        about.push_str(&format!(
            ", shown at {}x{}: multiply coordinates by {scale:.2} for the file's",
            side.0, side.1
        ));
    }
    Ok(Image {
        media: Media::base64(sent.to_mime_type(), STANDARD.encode(bytes)),
        about,
    })
}

fn base64_len(bytes: usize) -> usize {
    bytes.div_ceil(3) * 4
}

/// An image file's bytes, its type and its size.
type File = (Vec<u8>, ImageFormat, (u32, u32));

/// The image within the limits: as PNG, or as JPEG when it was one or PNG is too
/// large, smaller each time until it fits.
fn encode(mut image: DynamicImage, kind: ImageFormat) -> Result<File, ImageError> {
    let mut side = MAX_SIDE;
    loop {
        if image.width().max(image.height()) > side {
            image = image.resize(side, side, FilterType::CatmullRom);
        }
        let size = (image.width(), image.height());
        if kind != ImageFormat::Jpeg {
            let mut png = Cursor::new(Vec::new());
            image.write_to(&mut png, ImageFormat::Png)?;
            let png = png.into_inner();
            if base64_len(png.len()) <= MAX_BASE64 {
                return Ok((png, ImageFormat::Png, size));
            }
        }
        let mut jpeg = Vec::new();
        image
            .to_rgb8()
            .write_with_encoder(JpegEncoder::new_with_quality(&mut jpeg, 85))?;
        if base64_len(jpeg.len()) <= MAX_BASE64 {
            return Ok((jpeg, ImageFormat::Jpeg, size));
        }
        side = size.0.max(size.1) * 3 / 4;
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage};
    use manifatura_core::MediaSource;

    use super::*;

    fn file(w: u32, h: u32, kind: ImageFormat) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        let image = RgbImage::from_fn(w, h, |x, _| Rgb([(x % 256) as u8, 90, 200]));
        DynamicImage::from(image).write_to(&mut out, kind).unwrap();
        out.into_inner()
    }

    fn sent(image: &Image) -> Vec<u8> {
        let MediaSource::Base64(data) = &image.media.source else {
            panic!("inline")
        };
        assert!(data.len() <= MAX_BASE64);
        STANDARD.decode(data).unwrap()
    }

    #[test]
    fn an_image_within_the_limits_goes_as_it_is() {
        for kind in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::WebP] {
            let bytes = file(64, 32, kind);
            assert_eq!(super::kind(&bytes), Some(kind));
            let image = open(&bytes, kind).unwrap();
            assert_eq!(sent(&image), bytes);
            assert_eq!(image.media.media_type, kind.to_mime_type());
            assert_eq!(image.about, format!("{} image, 64x32 pixels", name(kind)));
        }
    }

    #[test]
    fn a_large_image_is_shrunk_and_says_by_how_much() {
        let image = open(&file(4_000, 1_000, ImageFormat::Png), ImageFormat::Png).unwrap();
        let shown = image::load_from_memory(&sent(&image)).unwrap();
        assert_eq!((shown.width(), shown.height()), (2_000, 500));
        assert!(
            image
                .about
                .ends_with("shown at 2000x500: multiply coordinates by 2.00 for the file's"),
            "{}",
            image.about
        );
    }

    #[test]
    fn an_image_png_cannot_make_small_goes_as_jpeg() {
        // Noise, which PNG can't compress.
        let mut seed = 1u32;
        let noise = RgbImage::from_fn(1_900, 1_900, |_, _| {
            Rgb([0; 3].map(|_: u8| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed >> 24) as u8
            }))
        });
        let mut png = Cursor::new(Vec::new());
        noise.write_to(&mut png, ImageFormat::Png).unwrap();
        let image = open(&png.into_inner(), ImageFormat::Png).unwrap();
        assert_eq!(image.media.media_type, "image/jpeg");
        sent(&image);
    }

    #[test]
    fn a_gif_goes_as_png() {
        let image = open(&file(8, 8, ImageFormat::Gif), ImageFormat::Gif).unwrap();
        assert_eq!(image.media.media_type, "image/png");
        assert!(image.about.starts_with("GIF image, 8x8"));
    }

    #[test]
    fn a_photo_taken_sideways_is_turned_upright() {
        let jpeg = file(40, 20, ImageFormat::Jpeg);
        // An Exif block that says: turn it 90 degrees.
        let tiff = b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        let mut turned = jpeg[..2].to_vec();
        turned.extend([0xFF, 0xE1]);
        turned.extend((tiff.len() as u16 + 2).to_be_bytes());
        turned.extend(tiff);
        turned.extend(&jpeg[2..]);
        let image = open(&turned, ImageFormat::Jpeg).unwrap();
        assert!(image.about.contains("20x40"), "{}", image.about);
        let shown = image::load_from_memory(&sent(&image)).unwrap();
        assert_eq!((shown.width(), shown.height()), (20, 40));
    }

    #[test]
    fn a_damaged_image_or_one_that_says_it_is_huge_is_refused() {
        let png = file(64, 64, ImageFormat::Png);
        assert!(open(&png[..png.len() / 2], ImageFormat::Png).is_err());
        // A GIF's size is two little-endian numbers after its signature.
        let mut gif = file(8, 8, ImageFormat::Gif);
        gif[6..10].fill(0xFF);
        let e = open(&gif, ImageFormat::Gif).err().unwrap();
        assert!(e.contains("65535x65535"), "{e}");
        assert_eq!(kind(b"%PDF-1.7\0"), None);
    }
}
