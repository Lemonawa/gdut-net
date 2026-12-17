//! Stage complete files on their destination volumes. Keep the previous names
//! until setup finishes, so rollback needs no free space for another exe copy.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};

#[derive(Default)]
pub(crate) struct InstallFiles(Vec<Replacement>);

struct Replacement {
    dest: PathBuf,
    staging: tempfile::TempDir,
    original: Option<Original>,
}

enum Original {
    Absent,
    Saved,
}

fn existing_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.is_file(),
                "Not a regular install target: {}",
                path.display()
            );
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn restore_saved(previous: &Path, dest: &Path, staging: &tempfile::TempDir) -> std::io::Result<()> {
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.is_file() => {
            let failed = staging.path().join("failed");
            fs::rename(dest, &failed)?;
            if let Err(e) = fs::rename(previous, dest) {
                let _ = fs::rename(&failed, dest);
                return Err(e);
            }
            Ok(())
        }
        _ => fs::rename(previous, dest),
    }
}

fn remove_or_move(dest: &Path, staging: &tempfile::TempDir) -> std::io::Result<()> {
    match fs::remove_file(dest) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(remove_err) => {
            let failed = staging.path().join("failed");
            if fs::rename(dest, &failed).is_ok() {
                Ok(())
            } else {
                Err(remove_err)
            }
        }
    }
}

impl InstallFiles {
    pub fn stage(&mut self, dest: &Path, bytes: &[u8]) -> Result<()> {
        existing_file(dest)?;
        let dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let staging = tempfile::Builder::new()
            .prefix(".gdut-install-")
            .tempdir_in(dir)?;
        let mut file = fs::File::create_new(staging.path().join("new"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        self.0.push(Replacement {
            dest: dest.to_owned(),
            staging,
            original: None,
        });
        Ok(())
    }

    pub fn publish(&mut self) -> Result<()> {
        for file in &mut self.0 {
            let dest = &file.dest;
            if existing_file(dest)? {
                fs::rename(dest, file.staging.path().join("previous"))
                    .with_context(|| format!("Cannot retain {}", dest.display()))?;
                file.original = Some(Original::Saved);
            }
            fs::rename(file.staging.path().join("new"), dest)
                .with_context(|| format!("Cannot install {}", dest.display()))?;
            file.original.get_or_insert(Original::Absent);
        }
        Ok(())
    }

    pub fn commit(mut self) {
        self.0.clear();
    }

    pub fn rollback(&mut self) -> Result<()> {
        let mut failures = Vec::new();
        for file in self.0.iter_mut().rev() {
            let previous = file.staging.path().join("previous");
            let result = match file.original.take() {
                Some(Original::Saved) => restore_saved(&previous, &file.dest, &file.staging),
                Some(Original::Absent) => remove_or_move(&file.dest, &file.staging),
                None => continue,
            };
            if let Err(e) = result {
                // Never delete a retained original if another process locked the destination.
                file.staging.disable_cleanup(true);
                failures.push(format!(
                    "{}: {e} (staging: {})",
                    file.dest.display(),
                    file.staging.path().display()
                ));
            }
        }
        ensure!(
            failures.is_empty(),
            "File rollback failed: {}",
            failures.join(", ")
        );
        Ok(())
    }
}

impl Drop for InstallFiles {
    fn drop(&mut self) {
        if let Err(e) = self.rollback() {
            log::error!("{e:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_failure_restores_even_the_file_currently_being_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gdut-net.exe");
        let config = dir.path().join("config.toml");
        let added = dir.path().join("new.bat");
        fs::write(&exe, b"old").unwrap();
        fs::write(&config, b"old config").unwrap();
        let mut files = InstallFiles::default();
        for dest in [&exe, &added, &config] {
            files.stage(dest, b"new").unwrap();
        }
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        fs::remove_file(files.0[2].staging.path().join("new")).unwrap();
        assert!(files.publish().is_err());
        files.rollback().unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(fs::read(&config).unwrap(), b"old config");
        assert!(!added.exists());
    }

    #[test]
    fn blocked_rollback_keeps_the_original_and_continues_restoring_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gdut-net.exe");
        let config = dir.path().join("config.toml");
        let mut files = InstallFiles::default();
        for dest in [&exe, &config] {
            fs::write(dest, b"old").unwrap();
            files.stage(dest, b"new").unwrap();
        }
        files.publish().unwrap();
        let retained = files.0[1].staging.path().join("previous");
        fs::remove_file(&config).unwrap();
        fs::create_dir(&config).unwrap();
        let error = files.rollback().unwrap_err();
        drop(files);
        assert!(error
            .to_string()
            .contains(&retained.parent().unwrap().display().to_string()));
        assert_eq!(fs::read(retained).unwrap(), b"old");
        assert_eq!(fs::read(exe).unwrap(), b"old");
    }

    #[test]
    fn only_a_successful_install_discards_the_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gdut-net.exe");
        fs::write(&exe, b"old").unwrap();
        for commit in [false, true] {
            let mut files = InstallFiles::default();
            files.stage(&exe, b"new").unwrap();
            files.publish().unwrap();
            if commit {
                files.commit();
            } else {
                drop(files);
            }
            assert_eq!(
                fs::read(&exe).unwrap(),
                if commit { b"new" } else { b"old" }
            );
            assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn rollback_moves_existing_file_aside_before_restoring_previous() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("gdut-net.exe");
        fs::write(&exe, b"old").unwrap();
        let mut files = InstallFiles::default();
        files.stage(&exe, b"new").unwrap();
        files.publish().unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"new");
        let failed = files.0[0].staging.path().join("failed");
        files.rollback().unwrap();
        assert_eq!(fs::read(&exe).unwrap(), b"old");
        assert_eq!(fs::read(&failed).unwrap(), b"new");
        drop(files);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn rollback_ignores_already_absent_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let added = dir.path().join("added.bat");
        let mut files = InstallFiles::default();
        files.stage(&added, b"new").unwrap();
        files.publish().unwrap();
        fs::remove_file(&added).unwrap();
        files.rollback().unwrap();
        assert!(!added.exists());
    }
}
