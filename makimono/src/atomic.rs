use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::sync::{self, Guarantee};

const TMP_INFIX: &str = ".tmp.";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Publish {
    Rename,
    RenameAndFlushDir,
}

pub fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

pub fn write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    write_with(path, bytes, Publish::Rename)
}

pub fn write_with(path: &Path, bytes: &[u8], publish: Publish) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    write_existing_dir(path, bytes, publish)
}

pub fn write_existing_dir(path: &Path, bytes: &[u8], publish: Publish) -> io::Result<()> {
    let tmp = tmp_path(path);
    let written = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut f| {
            f.write_all(bytes)?;
            sync::flush(&f, Guarantee::Persisted)
        });
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    match (publish, path.parent()) {
        (Publish::RenameAndFlushDir, Some(parent)) => sync::flush_dir(parent, Guarantee::Persisted),
        _ => Ok(()),
    }
}

pub fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_json_with(path, value, Publish::Rename)
}

pub fn write_json_with<T: Serialize>(path: &Path, value: &T, publish: Publish) -> io::Result<()> {
    let json = serde_json::to_vec_pretty(value)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    write_with(path, &json, publish)
}

pub fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn tmp_path(path: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(format!(
        "{TMP_INFIX}{}.{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    path.with_file_name(name)
}

#[must_use]
pub fn temps_of(path: &Path) -> Vec<PathBuf> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Vec::new();
    };
    let mut prefix = name.to_os_string();
    prefix.push(TMP_INFIX);
    let prefix = prefix.to_string_lossy().into_owned();
    fs::read_dir(parent)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with(&prefix))
                .map(|e| e.path())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testdir::TempDir;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn write_lands_whole_file_private_and_leaves_no_temp() {
        let t = TempDir::new("atomic");
        let p = t.path().join("nested/doc.json");
        write_json(&p, &vec![1, 2, 3]).unwrap();
        let back: Option<Vec<i32>> = read_json(&p).unwrap();
        assert_eq!(back, Some(vec![1, 2, 3]));
        assert!(temps_of(&p).is_empty());
        let mode = fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = fs::metadata(p.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dmode, 0o700);
    }

    #[test]
    fn read_of_absent_file_is_none_and_garbage_is_an_error() {
        let t = TempDir::new("atomic-read");
        let p = t.path().join("x.json");
        assert!(read_json::<u32>(&p).unwrap().is_none());
        fs::write(&p, b"{not json").unwrap();
        assert!(read_json::<u32>(&p).is_err());
    }

    #[test]
    fn every_write_gets_its_own_temp_so_two_threads_never_share_one() {
        let p = Path::new("/x/doc.json");
        assert_ne!(tmp_path(p), tmp_path(p));
        let t = TempDir::new("atomic-race");
        let p = t.path().join("doc.json");
        std::thread::scope(|s| {
            for i in 0..8u8 {
                let p = &p;
                s.spawn(move || {
                    for _ in 0..20 {
                        write_with(p, &[i; 4096], Publish::RenameAndFlushDir).unwrap();
                    }
                });
            }
        });
        let body = fs::read(&p).unwrap();
        assert_eq!(body.len(), 4096);
        assert!(body.iter().all(|b| *b == body[0]), "a torn document");
        assert!(temps_of(&p).is_empty());
    }

    #[test]
    fn a_write_into_a_missing_directory_is_refused_without_creating_it() {
        let t = TempDir::new("atomic-existing");
        let p = t.path().join("gone/doc.json");
        let e = write_existing_dir(&p, b"x", Publish::RenameAndFlushDir).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(!p.parent().unwrap().exists());
    }
}
