//! Where received files go: loose files straight into Downloads/Olink, a
//! shared folder back into a folder of the same name.
//!
//! The phone doesn't always send a folder as one thing. It may list the
//! folder's files one by one, with only their paths on the phone to say they
//! belong together, so [`folder_path`] works that out from the offer. All of
//! these names come from the phone: every part is cleaned, `..` is never
//! followed, and the top folder is always newly created by us, so nothing can
//! land outside it or in a folder that was already there.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::icdf::{clean_name, target_path};

const MAX_DEPTH: usize = 64;

/// Saves the files of one transfer.
pub struct Layout {
    dir: PathBuf,
    /// Folder name as sent → the folder made for it ("Photos (1)" if there
    /// already was a "Photos").
    tops: HashMap<String, PathBuf>,
}

impl Layout {
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.to_path_buf(), tops: HashMap::new() }
    }

    /// The folder for `parts`, created if needed.
    fn folder(&mut self, parts: &[&str]) -> std::io::Result<PathBuf> {
        let Some((first, rest)) = parts.split_first() else { return Ok(self.dir.clone()) };
        let mut at = match self.tops.get(*first) {
            Some(p) => p.clone(),
            None => {
                let p = target_path(&self.dir, first);
                std::fs::create_dir(&p)?;
                self.tops.insert(first.to_string(), p.clone());
                p
            }
        };
        for part in rest {
            at.push(clean_name(part));
        }
        std::fs::create_dir_all(&at)?;
        Ok(at)
    }

    /// A free path for the file `rel` ("a.jpg" or "Photos/2026/a.jpg"), with
    /// its folders created.
    pub fn place(&mut self, rel: &str) -> std::io::Result<PathBuf> {
        let parts = parts(rel);
        let Some((name, folders)) = parts.split_last() else { return Ok(target_path(&self.dir, "")) };
        let dir = self.folder(folders)?;
        Ok(target_path(&dir, name))
    }

    /// Make the (possibly empty) folder `rel`.
    pub fn make_folder(&mut self, rel: &str) -> std::io::Result<()> {
        self.folder(&parts(rel)).map(|_| ())
    }
}

/// `rel` split into names. An absolute path, one with `..` or an absurdly
/// deep one isn't a layout to follow: only its last name counts.
fn parts(rel: &str) -> Vec<&str> {
    let all: Vec<&str> = rel.split(['/', '\\']).filter(|p| !p.is_empty() && *p != ".").collect();
    if rel.starts_with(['/', '\\']) || all.contains(&"..") || all.len() > MAX_DEPTH {
        return all.last().filter(|p| **p != "..").map(|p| vec![*p]).unwrap_or_default();
    }
    all
}

/// One entry of the phone's offer.
pub struct Offered<'a> {
    pub name: &'a str,
    /// Full path on the phone, if given.
    pub path: &'a str,
    pub is_folder: bool,
}

/// The folder (as "Photos" or "Photos/2026") that file `i` was shared in, or
/// "" for a loose file. `title` is the offer's own name.
pub fn folder_path(title: &str, files: &[Offered], i: usize) -> String {
    let f = &files[i];
    // The file's name already says so.
    if let [folders @ .., _] = parts(f.name).as_slice() {
        if !folders.is_empty() {
            return folders.join("/");
        }
    }
    let Some((parent, _)) = f.path.trim_end_matches('/').rsplit_once('/') else { return String::new() };
    // It's inside a folder the phone listed (the outermost one, if nested).
    let listed = files
        .iter()
        .filter(|d| d.is_folder && !d.path.is_empty())
        .map(|d| d.path.trim_end_matches('/'))
        .filter(|d| parent == *d || parent.strip_prefix(*d).is_some_and(|r| r.starts_with('/')))
        .min_by_key(|d| d.len());
    if let Some(d) = listed {
        return parent[d.rfind('/').map_or(0, |n| n + 1)..].to_string();
    }
    // The whole offer is named after a folder that holds all its files.
    let title = title.trim_matches('/');
    if title.is_empty() || files.iter().any(|f| !f.is_folder && f.name == title) {
        return String::new();
    }
    let root = |path: &str| {
        let (parent, _) = path.rsplit_once('/')?;
        let mut at = 0;
        for part in parent.split('/') {
            if part == title {
                return Some(parent[..at + part.len()].to_string());
            }
            at += part.len() + 1;
        }
        None
    };
    match root(f.path) {
        Some(r) if files.iter().filter(|f| !f.is_folder).all(|f| root(f.path).as_ref() == Some(&r)) => {
            parent[r.len() - title.len()..].to_string()
        }
        _ => String::new(),
    }
}

/// Whether any offered file lies in the listed folder `i`, so that it doesn't
/// have to be downloaded as a whole. A folder without a path is one the phone
/// packs up itself: its files are only in the download, and any listed next to
/// it were shared separately.
pub fn has_listed_files(files: &[Offered], i: usize) -> bool {
    let dir = files[i].path.trim_end_matches('/');
    !dir.is_empty()
        && files
            .iter()
            .filter(|f| !f.is_folder)
            .any(|f| f.path.is_empty() || f.path.strip_prefix(dir).is_some_and(|r| r.starts_with('/')))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("olink-layout-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file<'a>(name: &'a str, path: &'a str) -> Offered<'a> {
        Offered { name, path, is_folder: false }
    }

    #[test]
    fn a_folder_arrives_as_a_folder() {
        let d = scratch("folder");
        let mut l = Layout::new(&d);
        for rel in ["Photos/a.jpg", "Photos/2026/b.jpg", "loose.txt"] {
            std::fs::write(l.place(rel).unwrap(), rel).unwrap();
        }
        l.make_folder("Photos/empty").unwrap();
        assert!(d.join("Photos/a.jpg").is_file() && d.join("Photos/2026/b.jpg").is_file());
        assert!(d.join("Photos/empty").is_dir() && d.join("loose.txt").is_file());
        // Sent again: a second folder, not mixed into the first.
        let again = Layout::new(&d).place("Photos/a.jpg").unwrap();
        assert_eq!(again, d.join("Photos (1)/a.jpg"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn nothing_lands_outside() {
        let d = scratch("outside");
        let mut l = Layout::new(&d);
        assert_eq!(l.place("../../etc/passwd").unwrap(), d.join("passwd"));
        assert_eq!(l.place("/etc/cron.d/x").unwrap(), d.join("x"));
        assert_eq!(l.place("Photos/../../x").unwrap(), d.join("x"));
        assert_eq!(l.place("..").unwrap(), d.join("received-file"));
        // An existing link of the same name is stepped around, not followed.
        std::os::unix::fs::symlink("/tmp", d.join("Link")).unwrap();
        assert_eq!(l.place("Link/x").unwrap(), d.join("Link (1)/x"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn folder_is_found_from_the_offer() {
        let folder = Offered { name: "Trip", path: "/storage/emulated/0/Trip", is_folder: true };
        let o = [folder, file("a.jpg", "/storage/emulated/0/Trip/a.jpg"), file("b.jpg", "/storage/emulated/0/Trip/day 1/b.jpg"), file("c.jpg", "/storage/emulated/0/Trip 2/c.jpg")];
        assert_eq!(folder_path("", &o, 1), "Trip");
        assert_eq!(folder_path("", &o, 2), "Trip/day 1");
        assert_eq!(folder_path("", &o, 3), "");
        assert!(has_listed_files(&o, 0));
        // Only named by the offer's title.
        let o = [file("a.jpg", "/sdcard/Trip/a.jpg"), file("b.jpg", "/sdcard/Trip/day 1/b.jpg")];
        assert_eq!(folder_path("Trip", &o, 0), "Trip");
        assert_eq!(folder_path("Trip", &o, 1), "Trip/day 1");
        // By the names themselves.
        assert_eq!(folder_path("", &[file("Trip/a.jpg", "")], 0), "Trip");
    }

    /// What OPPO Share offers for a folder and a loose file picked together in
    /// the phone's Files app (ColorOS 17): no paths at all.
    #[test]
    fn a_packed_folder_next_to_a_loose_file_is_downloaded() {
        let folder = Offered { name: "Trip", path: "", is_folder: true };
        assert!(!has_listed_files(&[folder], 0));
        let o = [Offered { name: "Trip", path: "", is_folder: true }, file("loose.txt", "")];
        assert!(!has_listed_files(&o, 0));
        assert_eq!(folder_path("Trip", &o, 1), "");
    }

    #[test]
    fn photos_picked_from_the_gallery_stay_loose() {
        let o = [file("a.jpg", "/sdcard/DCIM/Camera/a.jpg"), file("b.jpg", "/sdcard/DCIM/Camera/b.jpg")];
        assert_eq!(folder_path("a.jpg", &o, 0), "");
        assert_eq!(folder_path("", &o, 1), "");
    }
}
