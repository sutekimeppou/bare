use std::fs::File;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

const MAX_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_IMAGES: usize = 3;
pub const PROMPT_ID: &str = "_bare_prompt_id";

#[derive(Clone)]
pub struct Image {
    pub number: usize,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SavedImage {
    pub number: usize,
    pub id: Uuid,
}

impl SavedImage {
    pub fn path(&self, session: &Path) -> PathBuf {
        session.join("images").join(self.id.to_string())
    }
}

#[derive(Clone, Default)]
pub struct Prompt {
    pub text: String,
    pub images: Vec<Image>,
}

impl Prompt {
    pub fn message(&self, text: &str, prompt_id: Option<Uuid>) -> Result<Value> {
        let mut message = if self.images.is_empty() {
            json!({"role": "user", "content": text})
        } else {
            let mut content = vec![json!({"type": "input_text", "text": text})];
            for image in &self.images {
                content.push(json!({"type": "input_image", "image_url": data_url(&image.bytes)?, "detail": "auto"}));
            }
            json!({"role": "user", "content": content})
        };
        if let Some(id) = prompt_id {
            message[PROMPT_ID] = json!(id);
        }
        Ok(message)
    }
}

pub fn marker(number: usize) -> String {
    format!("[Image #{number}]")
}

pub fn dropped_file(text: &str, cwd: &Path) -> Option<PathBuf> {
    let text = text.trim();
    if text.contains('\n') {
        return None;
    }

    for path in [
        Some(PathBuf::from(text)),
        shlex::split(text).and_then(|words| (words.len() == 1).then(|| PathBuf::from(&words[0]))),
        reqwest::Url::parse(text)
            .ok()
            .and_then(|url| url.to_file_path().ok()),
    ]
    .into_iter()
    .flatten()
    {
        let path = cwd.join(path);
        if path.is_file()
            && path
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "png" | "jpeg" | "jpg" | "webp" | "gif"
                    )
                })
        {
            return Some(path);
        }
    }
    None
}

pub fn read_file(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("Could not open {}", path.display()))?;
    ensure!(file.metadata()?.is_file(), "Expected an image file");
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    mime(&bytes)?;
    Ok(bytes)
}

pub fn paste_image(clipboard: &mut arboard::Clipboard) -> Result<Option<Vec<u8>>> {
    let image = match clipboard.get_image() {
        Ok(image) => image,
        Err(arboard::Error::ContentNotAvailable) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        image.width <= 4096 && image.height <= 4096,
        "Clipboard image exceeds 4096 × 4096 pixels"
    );

    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, image.width as u32, image.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.write_header()?.write_image_data(&image.bytes)?;
    }
    mime(&bytes)?;
    Ok(Some(bytes))
}

pub fn data_url(data: &[u8]) -> Result<String> {
    Ok(format!(
        "data:{};base64,{}",
        mime(data)?,
        STANDARD.encode(data)
    ))
}

fn mime(data: &[u8]) -> Result<&'static str> {
    ensure!(data.len() <= MAX_BYTES, "Images must be 5 MiB or smaller");
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Ok("image/png")
    } else if data.starts_with(b"\xff\xd8\xff") {
        Ok("image/jpeg")
    } else if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        Ok("image/webp")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Ok("image/gif")
    } else {
        bail!("Expected a PNG, JPEG, WebP, or GIF image")
    }
}
