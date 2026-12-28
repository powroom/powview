//! The scratch folder of a test.

use std::path::{Path, PathBuf};

use powview_core::config::DataSettings;
use powview_core::connections::pool::PoolRegistry;
use powview_core::connections::store::ConnectionStore;

/// A folder for one test, which goes away with this value. The name carries the process id, so
/// the folders of two test runs do not meet.
pub struct Folder(PathBuf);

impl Folder {
    /// A new, empty folder under the system temporary folder. `name` tells the test apart from the
    /// others of the same run.
    ///
    /// # Panics
    /// When an old folder of the same name cannot be removed or the new one cannot be created.
    pub fn new(name: &str) -> Self {
        let path = std::env::temp_dir().join(format!("powview-{}-{name}", std::process::id()));
        if path.exists() {
            std::fs::remove_dir_all(&path).expect("an old scratch folder is removed");
        }
        std::fs::create_dir_all(&path).expect("a scratch folder is created");
        Self(path)
    }

    /// The path of the folder.
    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Settings that keep their data in the folder, with a secret.
    pub fn settings(&self) -> DataSettings {
        DataSettings::in_dir(self.0.clone())
            .with_secret(Some("a secret for these tests".to_owned()))
    }

    /// A registry of pools whose saved connections live in this folder.
    pub fn registry(&self) -> PoolRegistry {
        PoolRegistry::new(ConnectionStore::new(self.settings()))
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        // A test that failed may already have removed a file of the folder, so a folder that is
        // gone is not an error here.
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
