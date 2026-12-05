//! File and folder dialogs. The desktop platforms use the system's own dialogs through `rfd`, which has no Android
//! backend; on Android every dialog is cancelled for now, until the app has a picker of its own.

#[cfg(not(target_os = "android"))]
pub use rfd::FileDialog;

#[cfg(target_os = "android")]
pub use android::FileDialog;

#[cfg(target_os = "android")]
mod android {
    use std::path::{Path, PathBuf};

    /// Stands in for `rfd::FileDialog`, with the same builder methods the app uses.
    #[derive(Default)]
    pub struct FileDialog;

    impl FileDialog {
        pub fn new() -> Self {
            Self
        }

        pub fn add_filter(self, _name: &str, _extensions: &[impl ToString]) -> Self {
            self
        }

        pub fn set_directory(self, _dir: impl AsRef<Path>) -> Self {
            self
        }

        pub fn pick_file(self) -> Option<PathBuf> {
            None
        }

        pub fn pick_files(self) -> Option<Vec<PathBuf>> {
            None
        }

        pub fn pick_folder(self) -> Option<PathBuf> {
            None
        }
    }
}
