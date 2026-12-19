use std::fs::File;
use std::io::{Cursor, Read as _};
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::imageops::FilterType;
use image::{
    DynamicImage, GenericImageView as _, ImageDecoder as _, ImageFormat, ImageReader, RgbaImage,
};
use serde_json::{Value, json};
use uuid::Uuid;

// Bound reads before resizing; the model payload keeps its existing smaller cap.
pub const MAX_SOURCE_BYTES: usize = 24 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;
const MAX_SOURCE_PIXELS: u64 = 40_000_000;
const MAX_DIMENSION: u32 = 2048;
const PATCH_SIZE: u32 = 32;
const MAX_PATCHES: u32 = 2500;
use crate::app::{ImageSource, Paste};
use crate::chat::{PROMPT_ID, Prompt};
pub fn message(prompt: &Prompt, text: &str, prompt_id: Uuid) -> Result<Value> {
    let mut message = if prompt.images.is_empty() {
        json!({"role": "user", "content": text})
    } else {
        let mut content = vec![json!({"type": "input_text", "text": text})];
        for image in &prompt.images {
            content.push(json!({"type": "input_image", "image_url": data_url(&image.bytes)?, "detail": "auto"}));
        }
        json!({"role": "user", "content": content})
    };
    message[PROMPT_ID] = json!(prompt_id);
    Ok(message)
}

pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Expected an image file");
    ensure!(
        metadata.len() <= MAX_SOURCE_BYTES as u64,
        "Source images must be 24 MiB or smaller"
    );

    let mut bytes = Vec::new();
    file.take(MAX_SOURCE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= MAX_SOURCE_BYTES,
        "Source images must be 24 MiB or smaller"
    );
    prepare_image(bytes)
}

fn prepare_image(bytes: Vec<u8>) -> Result<Vec<u8>> {
    let format = image_format(&bytes)?;
    let mut decoder = ImageReader::with_format(Cursor::new(&bytes), format)
        .into_decoder()
        .context("Could not read image dimensions")?;
    let (width, height) = decoder.dimensions();
    check_pixels(width.into(), height.into())?;
    let target = target_dimensions(width, height);

    if target == (width, height) {
        drop(decoder);
        check_size(bytes.len())?;
        return Ok(bytes);
    }

    let orientation = decoder
        .orientation()
        .context("Could not read image orientation")?;
    let pixels = DynamicImage::from_decoder(decoder).context("Could not decode image")?;
    let mut pixels = resize(pixels, target);
    pixels.apply_orientation(orientation);
    // Resize only the first frame of a GIF; encode it losslessly as PNG.
    let output_format = if format == ImageFormat::Gif {
        ImageFormat::Png
    } else {
        format
    };
    encode(&pixels, output_format)
}

fn paste_image(clipboard: &mut arboard::Clipboard) -> Result<Option<Vec<u8>>> {
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let width = u32::try_from(image.width)?;
    let height = u32::try_from(image.height)?;
    check_pixels(width.into(), height.into())?;

    let pixels = RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .context("Invalid clipboard image")?;
    let pixels = resize(pixels.into(), target_dimensions(width, height));
    Ok(Some(encode(&pixels, ImageFormat::Png)?))
}

#[expect(
    clippy::cast_sign_loss,
    clippy::cast_possible_truncation,
    reason = "Scaled dimensions are positive and bounded by MAX_DIMENSION"
)]
fn target_dimensions(width: u32, height: u32) -> (u32, u32) {
    let scale = (f64::from(MAX_DIMENSION) / f64::from(width.max(height))).min(1.0);
    let width = ((f64::from(width) * scale).round() as u32).max(1);
    let height = ((f64::from(height) * scale).round() as u32).max(1);
    if width.div_ceil(PATCH_SIZE) * height.div_ceil(PATCH_SIZE) <= MAX_PATCHES {
        return (width, height);
    }

    // Match Codex: scale by area, then align to the patch grid without exceeding the budget.
    let patches_wide = f64::from(width) / f64::from(PATCH_SIZE);
    let patches_high = f64::from(height) / f64::from(PATCH_SIZE);
    let scale = (f64::from(MAX_PATCHES) / patches_wide / patches_high).sqrt();
    let scaled_wide = patches_wide * scale;
    let scaled_high = patches_high * scale;
    let scale = scale * (scaled_wide.floor() / scaled_wide).min(scaled_high.floor() / scaled_high);

    (
        ((f64::from(width) * scale).floor() as u32).max(1),
        ((f64::from(height) * scale).floor() as u32).max(1),
    )
}

fn resize(image: DynamicImage, target: (u32, u32)) -> DynamicImage {
    if target == image.dimensions() {
        return image;
    }
    image.resize_exact(target.0, target.1, FilterType::Triangle)
}

fn encode(image: &DynamicImage, format: ImageFormat) -> Result<Vec<u8>> {
    let mut output = Cursor::new(Vec::new());
    image
        .write_to(&mut output, format)
        .context("Could not encode image")?;
    let bytes = output.into_inner();
    check_size(bytes.len())?;
    Ok(bytes)
}

pub fn data_url(data: &[u8]) -> Result<String> {
    check_size(data.len())?;
    Ok(format!(
        "data:{};base64,{}",
        image_format(data)?.to_mime_type(),
        STANDARD.encode(data)
    ))
}

fn image_format(data: &[u8]) -> Result<ImageFormat> {
    match image::guess_format(data) {
        Ok(
            format @ (ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::WebP | ImageFormat::Gif),
        ) => Ok(format),
        _ => bail!("Expected a PNG, JPEG, WebP, or GIF image"),
    }
}

fn check_size(bytes: usize) -> Result<()> {
    ensure!(
        bytes <= MAX_IMAGE_BYTES,
        "Images must be 5 MiB or smaller after resizing"
    );
    Ok(())
}

fn check_pixels(width: u64, height: u64) -> Result<()> {
    ensure!(
        width > 0 && height > 0 && width * height <= MAX_SOURCE_PIXELS,
        "Image dimensions must be nonzero and no larger than 40 megapixels"
    );
    Ok(())
}

pub fn attach(source: ImageSource) -> Result<Paste> {
    match source {
        ImageSource::File(path) => Ok(Paste::Image(read_file(&path)?)),
        ImageSource::Clipboard => {
            let mut clipboard = arboard::Clipboard::new()?;
            match paste_image(&mut clipboard)? {
                Some(image) => Ok(Paste::Image(image)),
                None => Ok(Paste::Text(clipboard.get_text()?)),
            }
        }
    }
}
