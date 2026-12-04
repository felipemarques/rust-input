//! What gets sent when files are copied: every copied file and folder, with
//! the contents of the folders.

use std::{
    collections::HashSet,
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use rustinput_ipc::{
    LEFT_OUT_LINK, LEFT_OUT_LINK_OUTSIDE, LEFT_OUT_SPECIAL, LEFT_OUT_UNREADABLE, LeftOut,
};
use sha2::{Digest, Sha256};

use super::wire::Entry;

/// the entries of a transfer and where their contents come from
#[derive(Debug, Default)]
pub(crate) struct Manifest {
    pub(crate) entries: Vec<Entry>,
    /// local path of every file entry, in the order of `entries`
    pub(crate) sources: Vec<PathBuf>,
    /// what was copied but is not sent, and why
    pub(crate) left_out: Vec<LeftOut>,
}

impl Manifest {
    pub(crate) fn files(&self) -> usize {
        self.sources.len()
    }

    pub(crate) fn bytes(&self) -> u64 {
        self.entries.iter().map(|e| e.size).sum()
    }

    /// notes what is not sent, up to what an offer carries
    fn leave_out(&mut self, item: LeftOut) {
        if self.left_out.len() < super::wire::MAX_LEFT_OUT {
            self.left_out.push(item);
        }
    }

    /// more items than the other side takes in one offer (0.58.0)
    fn too_many(&self) -> bool {
        self.entries.len() > super::wire::MAX_ENTRIES
    }
}

pub(crate) fn modified(metadata: &Metadata) -> Option<u64> {
    metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}

/// a name not used yet among `taken`: "name", then "name (2)", "name (3)"...
fn unique_name(name: &str, taken: &mut HashSet<String>) -> String {
    let mut candidate = name.to_owned();
    let mut n = 2;
    while !taken.insert(candidate.to_lowercase()) {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
            _ => (name, String::new()),
        };
        candidate = format!("{stem} ({n}){ext}");
        n += 1;
    }
    candidate
}

/// Builds the manifest of the copied `paths`. Folders are walked
/// recursively; symbolic links to files are followed, links to folders are
/// skipped (they could loop). Entries that can not be read are skipped with
/// a warning.
pub(crate) fn scan(paths: &[PathBuf]) -> io::Result<Manifest> {
    let mut manifest = Manifest::default();
    let mut taken = HashSet::new();
    for path in paths {
        if manifest.too_many() {
            break;
        }
        let Some(name) = path.file_name() else {
            log::warn!("skipping {path:?}: no file name");
            continue;
        };
        let name = unique_name(&name.to_string_lossy(), &mut taken);
        if let Err(e) = add(&mut manifest, path, name.clone(), None) {
            log::warn!("skipping {path:?}: {e}");
            manifest.leave_out(LeftOut::new(name, LEFT_OUT_UNREADABLE, e.to_string()));
        }
    }
    // what the other side takes in one offer (0.58.0): the walk stops once
    // it is exceeded
    if manifest.too_many() {
        return Err(io::Error::other(format!(
            "{} items, more than the {} sent at once",
            manifest.entries.len(),
            super::wire::MAX_ENTRIES
        )));
    }
    if manifest.entries.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "none of the copied files could be read",
        ));
    }
    manifest.left_out.truncate(super::wire::MAX_LEFT_OUT);
    Ok(manifest)
}

/// Adds `path` as `name`; `within`, for what is inside a folder picked, is
/// where that folder really is.
fn add(
    manifest: &mut Manifest,
    path: &Path,
    name: String,
    within: Option<&Path>,
) -> io::Result<()> {
    let link = fs::symlink_metadata(path)?;
    let metadata = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) => {
            log::warn!("skipping {path:?}: {e}");
            manifest.leave_out(LeftOut::new(name, LEFT_OUT_UNREADABLE, e.to_string()));
            return Ok(());
        }
    };
    if metadata.is_dir() {
        if link.file_type().is_symlink() {
            log::warn!("skipping {path:?}: link to a folder");
            manifest.leave_out(LeftOut::new(name, LEFT_OUT_LINK, ""));
            return Ok(());
        }
        manifest.entries.push(Entry {
            path: name.clone(),
            dir: true,
            size: 0,
            modified: modified(&metadata),
        });
        let mut children = match fs::read_dir(path) {
            Ok(dir) => dir.filter_map(Result::ok).collect::<Vec<_>>(),
            Err(e) => {
                log::warn!("can not read the folder {path:?}: {e}");
                manifest.leave_out(LeftOut::new(name, LEFT_OUT_UNREADABLE, e.to_string()));
                return Ok(());
            }
        };
        children.sort_by_key(|c| c.file_name());
        // the folder picked, where it really is (also for one in it)
        let folder = match within {
            Some(folder) => folder.to_owned(),
            None => fs::canonicalize(path)?,
        };
        for child in children {
            if manifest.too_many() {
                break;
            }
            let child_name = format!("{name}/{}", child.file_name().to_string_lossy());
            if let Err(e) = add(manifest, &child.path(), child_name.clone(), Some(&folder)) {
                log::warn!("skipping {:?}: {e}", child.path());
                manifest.leave_out(LeftOut::new(child_name, LEFT_OUT_UNREADABLE, e.to_string()));
            }
        }
    } else if metadata.is_file() {
        // a link inside a folder goes only to a file of that folder
        if let (true, Some(folder)) = (link.file_type().is_symlink(), within) {
            if !fs::canonicalize(path).is_ok_and(|target| target.starts_with(folder)) {
                log::warn!("skipping {path:?}: a link to a file outside the folder");
                manifest.leave_out(LeftOut::new(
                    name,
                    LEFT_OUT_LINK_OUTSIDE,
                    // what an older RustInput shows
                    "a link to a file outside the folder",
                ));
                return Ok(());
            }
        }
        manifest.entries.push(Entry {
            path: name,
            dir: false,
            size: metadata.len(),
            modified: modified(&metadata),
        });
        manifest.sources.push(path.to_owned());
    } else {
        log::warn!("skipping {path:?}: not a regular file");
        manifest.leave_out(LeftOut::new(name, LEFT_OUT_SPECIAL, ""));
    }
    Ok(())
}

/// Identifies the files of a resumable transfer to the receiver: the same
/// files, unchanged, get the same key, so that offering them again goes on
/// where an earlier transfer of them stopped. Hex of a SHA-256 of where they
/// are here and of the entries.
pub(crate) fn resume_key(manifest: &Manifest) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"resume");
    for source in &manifest.sources {
        hasher.update(source.to_string_lossy().as_bytes());
        hasher.update([0]);
    }
    for entry in &manifest.entries {
        hasher.update(entry.path.as_bytes());
        hasher.update([0, u8::from(entry.dir)]);
        hasher.update(entry.size.to_be_bytes());
        hasher.update(entry.modified.unwrap_or(0).to_be_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Identifies a list of copied files by their paths, sizes and modification
/// times, without reading them: copying the same files again gives the same
/// key, so they are not sent twice.
pub(crate) fn files_key(paths: &[PathBuf]) -> u64 {
    let mut entries: Vec<String> = paths
        .iter()
        .map(|p| {
            let (size, modified) = fs::metadata(p)
                .map(|m| (m.len(), modified(&m).unwrap_or(0)))
                .unwrap_or((0, 0));
            format!("{}\0{size}\0{modified}", p.to_string_lossy())
        })
        .collect();
    entries.sort();
    let mut hasher = Sha256::new();
    hasher.update(b"files");
    for entry in entries {
        hasher.update(entry.as_bytes());
        hasher.update([0xff]);
    }
    u64::from_be_bytes(hasher.finalize()[..8].try_into().expect("8 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_is_left_out_is_capped_while_walking() {
        let mut manifest = Manifest::default();
        for i in 0..super::super::wire::MAX_LEFT_OUT + 50 {
            manifest.leave_out(LeftOut::new(format!("f{i}"), LEFT_OUT_SPECIAL, ""));
        }
        assert_eq!(manifest.left_out.len(), super::super::wire::MAX_LEFT_OUT);
    }

    #[test]
    fn the_walk_stops_once_there_are_too_many_items() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Pasta");
        fs::create_dir(&folder).unwrap();
        let mut manifest = Manifest::default();
        // as if the walk had got to the limit already
        for i in 0..=super::super::wire::MAX_ENTRIES {
            manifest.entries.push(Entry {
                path: format!("{i}"),
                dir: false,
                size: 0,
                modified: None,
            });
        }
        assert!(manifest.too_many());
        fs::write(folder.join("a.txt"), b"a").unwrap();
        let before = manifest.entries.len();
        add(&mut manifest, &folder, "Pasta".into(), None).unwrap();
        // the folder itself, none of its children
        assert_eq!(manifest.entries.len(), before + 1);
    }

    fn tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        fs::write(root.join("relatório.pdf"), b"pdf").unwrap();
        fs::create_dir_all(root.join("Fotos/2026/vazia")).unwrap();
        fs::write(root.join("Fotos/b.jpg"), vec![1; 1000]).unwrap();
        fs::write(root.join("Fotos/a.jpg"), vec![2; 10]).unwrap();
        fs::write(root.join("Fotos/2026/c.jpg"), b"").unwrap();
        dir
    }

    #[test]
    fn folders_are_walked_in_order() {
        let dir = tree();
        let root = dir.path();
        let manifest = scan(&[root.join("relatório.pdf"), root.join("Fotos")]).expect("scan");
        let paths: Vec<_> = manifest
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.dir, e.size))
            .collect();
        assert_eq!(
            paths,
            [
                ("relatório.pdf", false, 3),
                ("Fotos", true, 0),
                ("Fotos/2026", true, 0),
                ("Fotos/2026/c.jpg", false, 0),
                ("Fotos/2026/vazia", true, 0),
                ("Fotos/a.jpg", false, 10),
                ("Fotos/b.jpg", false, 1000),
            ]
        );
        assert_eq!(manifest.files(), 4);
        assert_eq!(manifest.bytes(), 1013);
        assert_eq!(manifest.sources[1], root.join("Fotos/2026/c.jpg"));
    }

    #[test]
    fn same_names_from_different_folders_are_kept_apart() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["a", "b"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
            fs::write(dir.path().join(sub).join("nota.txt"), sub).unwrap();
        }
        let manifest =
            scan(&[dir.path().join("a/nota.txt"), dir.path().join("b/nota.txt")]).unwrap();
        let names: Vec<_> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["nota.txt", "nota (2).txt"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_to_folders_are_skipped() {
        let dir = tree();
        let root = dir.path();
        std::os::unix::fs::symlink(root.join("Fotos"), root.join("atalho")).unwrap();
        std::os::unix::fs::symlink(root.join("relatório.pdf"), root.join("link.pdf")).unwrap();
        let manifest = scan(&[root.join("atalho"), root.join("link.pdf")]).unwrap();
        let names: Vec<_> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["link.pdf"]);
        assert!(scan(&[root.join("atalho")]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_a_folder_goes_only_inside_it() {
        let dir = tree();
        let root = dir.path();
        // a link to a file elsewhere, one to a file of the folder
        std::os::unix::fs::symlink(root.join("relatório.pdf"), root.join("Fotos/segredo")).unwrap();
        let inside = fs::read_dir(root.join("Fotos"))
            .unwrap()
            .filter_map(Result::ok)
            .find(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .expect("a file in Fotos")
            .path();
        std::os::unix::fs::symlink(&inside, root.join("Fotos/de novo")).unwrap();
        let manifest = scan(&[root.join("Fotos")]).unwrap();
        let names: Vec<_> = manifest.entries.iter().map(|e| e.path.as_str()).collect();
        assert!(!names.contains(&"Fotos/segredo"), "{names:?}");
        assert!(names.contains(&"Fotos/de novo"), "{names:?}");
        assert!(
            manifest
                .left_out
                .iter()
                .any(|l| l.path == "Fotos/segredo" && l.why == LEFT_OUT_LINK_OUTSIDE)
        );
        // picked by itself, a link is sent
        assert!(scan(&[root.join("Fotos/segredo")]).is_ok());
    }

    #[test]
    fn key_changes_with_the_files() {
        let dir = tree();
        let root = dir.path();
        let paths = vec![root.join("relatório.pdf"), root.join("Fotos")];
        let key = files_key(&paths);
        assert_eq!(
            key,
            files_key(&[root.join("Fotos"), root.join("relatório.pdf")])
        );
        fs::write(root.join("relatório.pdf"), b"other content").unwrap();
        assert_ne!(key, files_key(&paths));
        assert_ne!(key, files_key(&paths[..1]));
    }
}
