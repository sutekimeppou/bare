use anyhow::{Context, Result};
use serde::Serialize;
use std::io::{BufWriter, Write as _};
use std::{fs::File, path::Path};

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let file = File::open(path).with_context(|| format!("Could not read {}", path.display()))?;
    serde_json::from_reader(std::io::BufReader::new(file))
        .with_context(|| format!("Invalid JSON in {}", path.display()))
}

pub fn write_json(path: &Path, value: &impl Serialize) -> Result<()> {
    stage_json(path, value)?.persist(path)?;
    Ok(())
}

pub fn stage_json(path: &Path, value: &impl Serialize) -> Result<tempfile::NamedTempFile> {
    let dir = path.parent().context("File has no parent directory")?;
    // NamedTempFile creates the replacement with mode 0600 on Unix.
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    let mut writer = BufWriter::new(file.as_file_mut());
    serde_json::to_writer_pretty(&mut writer, value)?;
    writeln!(writer)?;
    writer.flush()?;
    drop(writer);
    Ok(file)
}
