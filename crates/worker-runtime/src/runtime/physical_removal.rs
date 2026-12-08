//! Physical directory-removal boundary; admission and ownership checks stay with callers.

use super::Runtime;
use std::path::Path;

impl Runtime {
    /// Inject one I/O failure at this instance's next removal of the exact path.
    /// Clones share the fault; reopening the store does not. No layout is altered,
    /// and the fault cannot skip preflight, ownership, locking or durable fencing.
    #[cfg(any(test, feature = "test-support"))]
    pub fn fail_next_physical_removal_for_test(&self, path: impl Into<std::path::PathBuf>) {
        let mut fault = self
            .physical_removal_fault
            .lock()
            .expect("physical removal fault lock poisoned");
        assert!(fault.is_none(), "physical removal fault already armed");
        *fault = Some(path.into());
    }

    pub(super) fn remove_erased_directory(&self, path: &Path) -> std::io::Result<()> {
        #[cfg(any(test, feature = "test-support"))]
        {
            let mut fault = self
                .physical_removal_fault
                .lock()
                .map_err(|_| std::io::Error::other("physical removal fault lock poisoned"))?;
            if fault.as_deref() == Some(path) {
                *fault = None;
                return Err(std::io::Error::other(
                    "injected physical directory removal failure",
                ));
            }
        }
        std::fs::remove_dir_all(path)
    }
}
