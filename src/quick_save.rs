//! Exports selected history items to user-owned folders, separate from saved history.

use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU64, Ordering};

use windows_sys::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
use windows_sys::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows_sys::Win32::UI::Shell::{FOLDERID_Documents, FOLDERID_Pictures, SHGetKnownFolderPath, KF_FLAG_DONT_VERIFY};

use crate::model::{Content, Kind};
use crate::util;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Format {
    Png,
    Markdown,
}

impl Format {
    pub(crate) fn for_content(content: &Content) -> Option<Self> {
        match content.kind() {
            Kind::Image if content.picture.is_some() => Some(Self::Png),
            Kind::Text | Kind::Link | Kind::Rich => Some(Self::Markdown),
            _ => None,
        }
    }

    pub(crate) fn button_label(self) -> &'static str {
        match self {
            Self::Png => "Quick save PNG",
            Self::Markdown => "Quick save .md",
        }
    }

    pub(crate) fn menu_label(self) -> &'static str {
        match self {
            Self::Png => "Quick save PNG to Pictures",
            Self::Markdown => "Quick save .md to Documents",
        }
    }

    pub(crate) fn saved_message(self) -> &'static str {
        match self {
            Self::Png => "Saved to Pictures\\BetterClipboard\\Screenshots",
            Self::Markdown => "Saved to Documents\\BetterClipboard\\Text",
        }
    }

    fn subfolder(self) -> &'static str {
        match self {
            Self::Png => "Screenshots",
            Self::Markdown => "Text",
        }
    }

    fn base_dir(self) -> Result<PathBuf, String> {
        if !util::profile().is_empty() {
            return Ok(util::data_dir().join("exports"));
        }
        let (id, name) = match self {
            Self::Png => (&FOLDERID_Pictures, "Pictures"),
            Self::Markdown => (&FOLDERID_Documents, "Documents"),
        };
        // Shell folder resolution uses COM on the calling thread, including save workers.
        let initialized = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
        if initialized < 0 && initialized != RPC_E_CHANGED_MODE {
            return Err(format!("Could not open the Windows {name} folder (error {initialized:#010x})."));
        }
        let mut path = null_mut();
        let status = unsafe { SHGetKnownFolderPath(id, KF_FLAG_DONT_VERIFY as u32, null_mut(), &mut path) };
        let resolved = if status >= 0 && !path.is_null() {
            let mut len = 0;
            unsafe {
                while *path.add(len) != 0 {
                    len += 1;
                }
                Some(OsString::from_wide(std::slice::from_raw_parts(path, len)))
            }
        } else {
            None
        };
        unsafe {
            CoTaskMemFree(path.cast());
            if initialized >= 0 {
                CoUninitialize();
            }
        }
        resolved
            .filter(|path| !path.is_empty())
            .map(|path| PathBuf::from(path).join("BetterClipboard"))
            .ok_or_else(|| format!("Could not find the Windows {name} folder (error {status:#010x})."))
    }

    fn create_folder(self, root: &Path) -> Result<PathBuf, String> {
        let folder = root.join(self.subfolder());
        fs::create_dir_all(&folder).map_err(|error| {
            format!("Could not create {}. Check that the folder is available and writable. ({error})", folder.display())
        })?;
        Ok(folder)
    }

    pub(crate) fn write(self, content: &Content, stamp: &str) -> Result<PathBuf, String> {
        self.write_to(&self.base_dir()?, content, stamp)
    }

    fn write_to(self, root: &Path, content: &Content, stamp: &str) -> Result<PathBuf, String> {
        let (name, extension, bytes) = match self {
            Self::Png => {
                let picture = content.picture.as_ref().ok_or("This entry has no image to save.")?;
                ("Screenshot", "png", Cow::Borrowed(picture.png.as_slice()))
            }
            Self::Markdown => {
                let text = if let Some(text) = content.text.as_ref().filter(|text| !text.is_empty()) {
                    Cow::Borrowed(text.as_bytes())
                } else {
                    Cow::Owned(content.preview_text().into_bytes())
                };
                ("Clipboard", "md", text)
            }
        };
        let folder = self.create_folder(root)?;
        // The extended path returned by canonicalize also works for long or redirected folders.
        let destination = folder.canonicalize().map_err(|error| folder_error(&folder, &error))?;
        let staged = StagedFile::write(&destination, &bytes).map_err(|error| folder_error(&folder, &error))?;
        let stem = format!("{name} {stamp}");
        let mut number = 1u64;
        loop {
            let filename =
                if number == 1 { format!("{stem}.{extension}") } else { format!("{stem} ({number}).{extension}") };
            match staged.move_to(&destination.join(&filename)) {
                Ok(()) => return Ok(folder.join(filename)),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(folder_error(&folder, &error)),
            }
        }
    }
}

struct StagedFile(PathBuf);

impl StagedFile {
    fn write(folder: &Path, bytes: &[u8]) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let now = util::now_ms();
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = folder.join(format!(".betterclipboard-{pid}-{now}-{id}.tmp"));
            match File::options().write(true).create_new(true).open(&path) {
                Ok(mut file) => {
                    let staged = Self(path);
                    let result = file.write_all(bytes).and_then(|_| file.sync_all());
                    drop(file);
                    result?;
                    return Ok(staged);
                }
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }
    }

    fn move_to(&self, destination: &Path) -> io::Result<()> {
        let from: Vec<u16> = self.0.as_os_str().encode_wide().chain([0]).collect();
        let to: Vec<u16> = destination.as_os_str().encode_wide().chain([0]).collect();
        // A same-folder rename publishes the completed file. Leave existing files untouched.
        if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn prepare_folders() -> Option<String> {
    prepare_folders_with(|format| format.create_folder(&format.base_dir()?))
}

fn prepare_folders_with(mut create_folder: impl FnMut(Format) -> Result<PathBuf, String>) -> Option<String> {
    let errors: Vec<String> =
        [Format::Png, Format::Markdown].into_iter().filter_map(|format| create_folder(format).err()).collect();
    (!errors.is_empty()).then(|| {
        format!(
            "Setup could not create every Quick save folder. BetterClipboard will try again when you use Quick save.\n\n{}",
            errors.join("\n")
        )
    })
}

fn folder_error(path: &Path, error: &std::io::Error) -> String {
    format!("Could not save to {}. Check that the folder is available and writable. ({error})", path.display())
}

#[cfg(test)]
mod tests {
    use crate::image::Bgra;
    use crate::model::{Content, Picture};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::{prepare_folders_with, Format, StagedFile};

    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("bcb-quick-save-{}-{id}", std::process::id()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn exports_original_png_and_full_utf8_text_to_separate_folders() {
        let scratch = Scratch::new();
        let text = "# Grüße 🌍\r\n\r\n    code\t  \r\n";
        let png = Bgra::new(3, 2).to_png().unwrap();
        let picture = Content {
            picture: Some(Picture { png: Arc::new(png.clone()), ..Picture::default() }),
            ..Content::default()
        };
        let markdown = Content { text: Some(text.into()), ..Content::default() };
        let stamp = "2026-12-03 121314";
        let saved_image = Format::for_content(&picture).unwrap().write_to(&scratch.0, &picture, stamp).unwrap();
        let saved_text = Format::for_content(&markdown).unwrap().write_to(&scratch.0, &markdown, stamp).unwrap();

        assert_eq!(saved_image, scratch.0.join("Screenshots").join("Screenshot 2026-12-03 121314.png"));
        assert_eq!(saved_text, scratch.0.join("Text").join("Clipboard 2026-12-03 121314.md"));
        assert_eq!(std::fs::read(saved_image).unwrap(), png);
        assert_eq!(std::fs::read(saved_text).unwrap(), text.as_bytes());
    }

    #[test]
    fn exports_rich_text_and_excludes_file_entries() {
        let scratch = Scratch::new();
        let rich = Content { html: Some(b"<p>A &amp; B</p>".to_vec()), ..Content::default() };
        let saved = Format::for_content(&rich).unwrap().write_to(&scratch.0, &rich, "same-time").unwrap();
        assert_eq!(std::fs::read_to_string(saved).unwrap().trim(), "A & B");
        let files = Content { text: Some("some path".into()), files: vec!["some path".into()], ..Content::default() };
        assert!(Format::for_content(&files).is_none());
    }

    #[test]
    fn never_overwrites_and_recovers_when_the_destination_becomes_available() {
        let scratch = Scratch::new();
        let folder = scratch.0.join("Text");
        std::fs::write(&folder, b"blocks directory creation").unwrap();
        let content = Content { text: Some("second".into()), ..Content::default() };
        let error = Format::Markdown.write_to(&scratch.0, &content, "same-time").unwrap_err();
        assert!(error.contains(&folder.display().to_string()));
        std::fs::remove_file(&folder).unwrap();
        std::fs::create_dir(&folder).unwrap();
        let original = folder.join("Clipboard same-time.md");
        std::fs::write(&original, b"keep me").unwrap();
        let left = std::thread::spawn({
            let root = scratch.0.clone();
            let content = content.clone();
            move || Format::Markdown.write_to(&root, &content, "same-time").unwrap()
        });
        let right = Format::Markdown.write_to(&scratch.0, &content, "same-time").unwrap();
        let left = left.join().unwrap();
        assert_ne!(left, right);
        assert_eq!(std::fs::read(left).unwrap(), b"second");
        assert_eq!(std::fs::read(right).unwrap(), b"second");
        assert_eq!(std::fs::read(original).unwrap(), b"keep me");
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 3);
    }

    #[test]
    fn failed_move_cleans_the_staging_file() {
        let scratch = Scratch::new();
        let staged = StagedFile::write(&scratch.0, b"complete bytes").unwrap();
        let unreachable = scratch.0.join("missing").join("Clipboard.md");
        assert!(staged.move_to(&unreachable).is_err());
        assert!(!unreachable.exists());
        assert_eq!(std::fs::read(&staged.0).unwrap(), b"complete bytes");
        drop(staged);
        assert_eq!(std::fs::read_dir(&scratch.0).unwrap().count(), 0);
    }

    #[test]
    fn setup_creates_each_available_folder_and_reports_the_one_that_failed() {
        let scratch = Scratch::new();
        let blocked = scratch.0.join("Screenshots");
        std::fs::write(&blocked, b"blocks directory creation").unwrap();
        let warning = prepare_folders_with(|format| format.create_folder(&scratch.0)).unwrap();
        assert!(warning.contains(&blocked.display().to_string()));
        assert!(warning.contains("will try again"));
        assert!(scratch.0.join("Text").is_dir());
        assert_eq!(std::fs::read(&blocked).unwrap(), b"blocks directory creation");

        std::fs::remove_file(&blocked).unwrap();
        assert!(prepare_folders_with(|format| format.create_folder(&scratch.0)).is_none());
        assert!(blocked.is_dir());
    }
}
