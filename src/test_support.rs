#[must_use]
pub(crate) struct TempSqliteFile(pub(crate) std::path::PathBuf);

impl Drop for TempSqliteFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub(crate) fn temp_sqlite_path(label: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "depwarden-test-{label}-{}.sqlite",
        uuid::Uuid::new_v4().simple()
    ))
}
