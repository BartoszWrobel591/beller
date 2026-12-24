use std::fs;
use std::io::{ErrorKind, Write};
use std::ops::Deref;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde::de::DeserializeOwned;

pub struct Saved<T> {
    value: T,
    file: Option<PathBuf>,
    text_on_disk: String,
}

impl<T: Serialize + DeserializeOwned> Saved<T> {
    pub fn load(file: PathBuf) -> Result<Option<Self>> {
        let Some(text_on_disk) = read_if_present(&file)? else {
            return Ok(None);
        };
        let value = serde_json::from_str(&text_on_disk)
            .map_err(|_| anyhow!("{} is damaged", file.display()))?;
        Ok(Some(Self {
            value,
            file: Some(file),
            text_on_disk,
        }))
    }

    pub fn not_yet_on_disk(value: T, file: PathBuf) -> Self {
        Self {
            value,
            file: Some(file),
            text_on_disk: String::new(),
        }
    }

    pub fn only_in_memory(value: T) -> Self {
        Self {
            value,
            file: None,
            text_on_disk: String::new(),
        }
    }

    pub fn change<R>(&mut self, change: impl FnOnce(&mut T) -> R) -> Result<R> {
        let result = change(&mut self.value);
        self.write_if_different()?;
        Ok(result)
    }

    pub fn write_if_different(&mut self) -> Result<()> {
        let Some(file) = &self.file else {
            return Ok(());
        };
        let text = serde_json::to_string_pretty(&self.value)?;
        if text != self.text_on_disk {
            write_private_file(file, &text)?;
            self.text_on_disk = text;
        }
        Ok(())
    }
}

impl<T> Deref for Saved<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

pub fn read_if_present(file: &Path) -> Result<Option<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("cannot read {}", file.display())),
    }
}

pub fn write_private_file(path: &Path, contents: &str) -> Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))?;
    let mut draft_name = path.file_name().unwrap_or_default().to_owned();
    draft_name.push(".draft");
    let draft = path.with_file_name(draft_name);
    let _left_by_a_crash = fs::remove_file(&draft);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&draft)
        .with_context(|| format!("cannot write {}", draft.display()))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()?;
    fs::rename(&draft, path).with_context(|| format!("cannot replace {}", path.display()))
}
