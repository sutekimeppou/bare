use std::path::{Path, PathBuf};
pub fn dropped_file(text: &str, cwd: &Path) -> Option<PathBuf> {
    let text = text.trim();
    if text.contains('\n') {
        return None;
    }

    for path in [
        Some(PathBuf::from(text)),
        shlex::split(text).and_then(|words| (words.len() == 1).then(|| PathBuf::from(&words[0]))),
        url::Url::parse(text)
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
