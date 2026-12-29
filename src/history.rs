//! What was copied: texts and file paths live in eframe's storage, pictures in a folder next to it.

use std::error::Error;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};

use arboard::ImageData;
use eframe::Storage;
use image::{RgbaImage, imageops};
use serde::{Deserialize, Serialize};

const KEY: &str = "history";
const MAX_ENTRIES: usize = 500;
/// Pictures take megabytes each, so fewer are kept.
const MAX_IMAGES: usize = 50;
// shortcut: larger texts are not recorded because all history is one file, move to SQLite if they matter
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// The longer side of the picture shown in the panel.
const PREVIEW_SIZE: f32 = 480.0;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Entry {
    Text(String),
    /// Only the paths: copying a video should not fill the disk with a second one.
    Files(Vec<PathBuf>),
    /// `id` is a hash of the pixels and names the PNG in the pictures folder.
    Image {
        id: u64,
        width: usize,
        height: usize,
    },
}

impl Entry {
    pub fn of_image(image: &ImageData) -> Self {
        let mut hasher = DefaultHasher::new();
        (image.width, image.height, &image.bytes).hash(&mut hasher);
        Self::Image {
            id: hasher.finish(),
            width: image.width,
            height: image.height,
        }
    }

    /// The entry in words: shown in the list and searched in.
    pub fn title(&self) -> String {
        match self {
            Self::Text(text) => text.clone(),
            Self::Files(paths) => {
                let names = paths.iter().map(|p| p.file_name().unwrap_or(p.as_os_str()));
                let names: Vec<_> = names.map(|name| name.to_string_lossy()).collect();
                names.join(", ")
            }
            Self::Image { width, height, .. } => format!("Картинка {width}×{height}"),
        }
    }

    /// Everything about the entry, for the tooltip.
    pub fn details(&self) -> String {
        match self {
            Self::Files(paths) => {
                let paths: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
                paths.join("\n")
            }
            _ => self.title(),
        }
    }
}

/// Puts `entry` on top of the history, moving it there if it is already known.
pub fn push(history: &mut Vec<Entry>, entry: Entry) {
    if let Entry::Text(text) = &entry
        && (text.trim().is_empty() || text.len() > MAX_TEXT_BYTES)
    {
        return;
    }
    history.retain(|known| *known != entry);
    history.insert(0, entry);
    history.truncate(MAX_ENTRIES);
    let mut images = 0;
    history.retain(|entry| {
        images += usize::from(matches!(entry, Entry::Image { .. }));
        images <= MAX_IMAGES || !matches!(entry, Entry::Image { .. })
    });
}

/// Indices of the entries containing `query`, ignoring case.
pub fn search(history: &[Entry], query: &str) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    (0..history.len())
        .filter(|&i| history[i].title().to_lowercase().contains(&query))
        .collect()
}

pub fn load(storage: &dyn Storage) -> Vec<Entry> {
    eframe::get_value(storage, KEY)
        // Up to version 1.2 the history was a list of texts.
        .or_else(|| {
            let texts: Vec<String> = eframe::get_value(storage, KEY)?;
            Some(texts.into_iter().map(Entry::Text).collect())
        })
        .unwrap_or_default()
}

/// Saves the history and deletes the pictures that are no longer in it.
pub fn save(storage: &mut dyn Storage, history: &Vec<Entry>, images: &Path) {
    eframe::set_value(storage, KEY, history);
    storage.flush();

    let used: Vec<PathBuf> = history
        .iter()
        .filter_map(|entry| match entry {
            Entry::Image { id, .. } => Some([image_path(images, *id), preview_path(images, *id)]),
            _ => None,
        })
        .flatten()
        .collect();
    for file in std::fs::read_dir(images).into_iter().flatten().flatten() {
        if !used.contains(&file.path()) {
            let _ = std::fs::remove_file(file.path()); // tried again on the next save
        }
    }
}

fn image_path(images: &Path, id: u64) -> PathBuf {
    images.join(format!("{id:016x}.png"))
}

fn preview_path(images: &Path, id: u64) -> PathBuf {
    images.join(format!("{id:016x}-preview.png"))
}

pub fn save_image(images: &Path, id: u64, image: ImageData) -> Result<(), Box<dyn Error>> {
    let (width, height) = (u32::try_from(image.width)?, u32::try_from(image.height)?);
    let image = RgbaImage::from_raw(width, height, image.bytes.into_owned())
        .ok_or("the size does not match the pixels")?;
    let scale = (PREVIEW_SIZE / width.max(height) as f32).min(1.0);
    let side = |pixels: u32| ((pixels as f32 * scale) as u32).max(1);
    let preview = imageops::thumbnail(&image, side(width), side(height));
    std::fs::create_dir_all(images)?;
    image.save(image_path(images, id))?;
    preview.save(preview_path(images, id))?;
    Ok(())
}

pub fn load_image(images: &Path, id: u64) -> Option<ImageData<'static>> {
    let image = image::open(image_path(images, id)).ok()?.into_rgba8();
    Some(ImageData {
        width: image.width() as usize,
        height: image.height() as usize,
        bytes: image.into_raw().into(),
    })
}

pub fn load_preview(images: &Path, id: u64) -> Option<RgbaImage> {
    Some(image::open(preview_path(images, id)).ok()?.into_rgba8())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn text(text: &str) -> Entry {
        Entry::Text(text.into())
    }

    fn picture(id: u64) -> Entry {
        Entry::Image {
            id,
            width: 1,
            height: 1,
        }
    }

    #[derive(Default)]
    struct Memory(HashMap<String, String>);

    impl Storage for Memory {
        fn get_string(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
        fn set_string(&mut self, key: &str, value: String) {
            self.0.insert(key.into(), value);
        }
        fn remove_string(&mut self, key: &str) {
            self.0.remove(key);
        }
        fn flush(&mut self) {}
    }

    #[test]
    fn push_moves_duplicates_up_and_enforces_limits() {
        let mut history = Vec::new();
        for entry in ["a", "b", "a", " \n"] {
            push(&mut history, text(entry));
        }
        push(&mut history, text(&"x".repeat(MAX_TEXT_BYTES + 1)));
        assert_eq!(history, [text("a"), text("b")]);

        for id in 0..=MAX_IMAGES as u64 {
            push(&mut history, picture(id));
        }
        assert_eq!(history.len(), MAX_IMAGES + 2); // the texts stay
        assert!(!history.contains(&picture(0)));

        for i in 0..=MAX_ENTRIES {
            push(&mut history, text(&i.to_string()));
        }
        assert_eq!(history.len(), MAX_ENTRIES);
        assert_eq!(history[0], text(&MAX_ENTRIES.to_string()));
    }

    #[test]
    fn search_ignores_case_and_finds_file_names() {
        let video = Entry::Files(vec!["/папка/Отпуск.MP4".into()]);
        let history = [text("Привет, мир"), video, text("ПРИВЕТ")];
        assert_eq!(search(&history, " привет "), [0, 2]);
        assert_eq!(search(&history, "отпуск.mp4"), [1]);
        assert_eq!(search(&history, ""), [0, 1, 2]);
        assert!(search(&history, "нет").is_empty());
    }

    #[test]
    fn old_history_is_kept_and_unused_pictures_are_deleted() {
        let mut storage = Memory::default();
        eframe::set_value(&mut storage, KEY, &vec!["Text(\"a\")", "b"]);
        let mut history = load(&storage);
        assert_eq!(history, [text("Text(\"a\")"), text("b")]);

        let images = std::env::temp_dir().join(format!("clipboard-test-{}", std::process::id()));
        for id in [1, 2] {
            let image = ImageData {
                width: 2,
                height: 1,
                bytes: vec![id as u8; 8].into(),
            };
            save_image(&images, id, image).unwrap();
        }
        history.extend([picture(2), Entry::Files(vec!["/a b.mp4".into()])]);
        save(&mut storage, &history, &images);
        assert_eq!(load(&storage), history);
        assert!(load_image(&images, 1).is_none());
        assert_eq!(load_image(&images, 2).unwrap().bytes[..], [2; 8]);
        assert!(load_preview(&images, 2).is_some());
        std::fs::remove_dir_all(images).unwrap();
    }
}
