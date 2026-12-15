//! Content-addressed files. Only a complete, verified blob can be used for paste.

use sha2::{Digest as _, Sha256};
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub type Digest = [u8; 32];

#[derive(Debug)]
pub struct Cache {
    root: PathBuf,
    named: Option<(Digest, PathBuf)>,
}

#[derive(Debug)]
pub struct PartialFile {
    file: File,
    path: PathBuf,
    target: PathBuf,
    key: Digest,
    len: u64,
    offset: u64,
    hasher: Sha256,
}

fn ensure_dir(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "invalid cache directory",
        ));
    }
    Ok(())
}

// Avoid treating links, directories or other special files as stored data.
fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid cache entry",
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn digest(file: &mut File) -> io::Result<Digest> {
    file.rewind()?;
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(hash.finalize().into())
}

impl Cache {
    /// Keep the cache separate from files a user places in the receiving folder.
    pub fn open(dir: impl AsRef<Path>) -> io::Result<Self> {
        let dir = dir.as_ref();
        fs::create_dir_all(dir)?;
        ensure_dir(dir)?;
        let root = dir.canonicalize()?.join(".syncclip-v1");
        fs::create_dir_all(&root)?;
        ensure_dir(&root)?;
        Ok(Self { root, named: None })
    }

    /// The completed object itself is a regular, named file. This also works
    /// on removable drives and in profiles that disallow hard links.
    pub fn named(dir: impl AsRef<Path>, key: Digest, name: &str) -> io::Result<Self> {
        let mut cache = Self::open(dir)?;
        let marker = cache.path(&key).with_extension("name");
        let leaf = if exists(&marker)? {
            fs::read_to_string(marker)?
        } else {
            name.to_owned()
        };
        let path = cache.named_path(&hex::encode(key), &leaf)?;
        cache.named = Some((key, path));
        Ok(cache)
    }

    fn named_path(&self, hex_key: &str, leaf: &str) -> io::Result<PathBuf> {
        if leaf.is_empty()
            || leaf.contains(['/', '\\', ':', '\0'])
            || leaf.ends_with(['.', ' '])
            || Path::new(leaf).file_name().is_none_or(|n| n != leaf)
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid cache name",
            ));
        }
        let folder = self.root.parent().unwrap().join(hex_key);
        if folder.try_exists()? {
            ensure_dir(&folder)?;
        }
        Ok(folder.join(leaf))
    }

    fn destination(&self, key: &Digest) -> PathBuf {
        match &self.named {
            Some((id, path)) if id == key => path.clone(),
            _ => self.path(key),
        }
    }

    fn path(&self, key: &Digest) -> PathBuf {
        let name: String = key.iter().map(|b| format!("{b:02x}")).collect();
        self.root.join(name).with_extension("blob")
    }

    /// A removed or externally modified blob is no longer available offline.
    pub fn cached(&self, key: &Digest) -> io::Result<Option<PathBuf>> {
        ensure_dir(&self.root)?;
        let path = self.destination(key);
        if let Some(parent) = path.parent()
            && parent.try_exists()?
        {
            ensure_dir(parent)?;
        }
        if exists(&path)? && digest(&mut File::open(&path)?)? == *key {
            Ok(Some(path))
        } else {
            Ok(None)
        }
    }

    /// Reopen the same partial file after interruption. At most one writer owns it.
    pub fn begin(&self, key: Digest, len: u64) -> io::Result<PartialFile> {
        if self.cached(&key)?.is_some() {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let path = self.path(&key).with_extension("part");
        let target = self.destination(&key);
        if self.named.as_ref().is_some_and(|(id, _)| *id == key) {
            let folder = target.parent().unwrap();
            fs::create_dir_all(folder)?;
            ensure_dir(folder)?;
            if exists(&target)? {
                return Err(io::Error::new(
                    ErrorKind::AlreadyExists,
                    "同名缓存已被修改，请移走后重试",
                ));
            }
            let mut marker = tempfile::NamedTempFile::new_in(&self.root)?;
            marker.write_all(target.file_name().unwrap().to_string_lossy().as_bytes())?;
            marker
                .persist(path.with_extension("name"))
                .map_err(|e| e.error)?;
        }
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(!exists(&path)?)
            .open(&path)?;
        file.try_lock()?;
        let offset = file.metadata()?.len();
        if offset > len {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "partial file exceeds expected length",
            ));
        }
        let mut hasher = Sha256::new();
        io::copy(&mut file, &mut hasher)?;
        Ok(PartialFile {
            file,
            path,
            target,
            key,
            len,
            offset,
            hasher,
        })
    }

    /// Only remove our own regular files. The caller handles active tasks first.
    pub fn clear(&self) -> io::Result<()> {
        self.remove_entries(true, &[])
    }

    /// Keep both paused and active transfers exactly where they are.
    pub fn clear_completed(&self) -> io::Result<()> {
        self.remove_entries(false, &[])
    }

    pub fn retain(&self, keep: &[Digest]) -> io::Result<()> {
        self.remove_entries(true, keep)
    }

    fn remove_entries(&self, include_partial: bool, keep: &[Digest]) -> io::Result<()> {
        ensure_dir(&self.root)?;
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some((key, ext)) = name.to_str().and_then(|s| s.split_once('.')) else {
                continue;
            };
            if key.len() == 64
                && key
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && entry.file_type()?.is_file()
                && !keep.iter().any(|k| hex::encode(k) == key)
            {
                if ext == "name" {
                    let leaf = fs::read_to_string(entry.path())?;
                    let target = self.named_path(key, &leaf)?;
                    if exists(&target)? {
                        // Retain any file replaced or edited outside SyncClip.
                        if hex::encode(digest(&mut File::open(&target)?)?) == key {
                            fs::remove_file(&target)?;
                        }
                    } else if !include_partial {
                        continue;
                    }
                    let _ = fs::remove_dir(target.parent().unwrap());
                    fs::remove_file(entry.path())?;
                } else if ext == "blob" || (include_partial && ext == "part") {
                    fs::remove_file(entry.path())?;
                }
            }
        }
        Ok(())
    }
}

impl PartialFile {
    pub(crate) fn read_prefix(&mut self, pos: u64, out: &mut [u8]) -> io::Result<()> {
        if pos > self.offset || out.len() as u64 > self.offset - pos {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.file.seek(SeekFrom::Start(pos))?;
        self.file.read_exact(out)
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn append(&mut self, data: &[u8]) -> io::Result<()> {
        if data.len() as u64 > self.len - self.offset {
            return Err(ErrorKind::InvalidInput.into());
        }
        // A failed write may have persisted only a prefix. Retry from our last
        // acknowledged offset, never from the OS cursor left by a partial write.
        self.file.seek(SeekFrom::Start(self.offset))?;
        self.file.write_all(data)?;
        self.hasher.update(data);
        self.offset += data.len() as u64;
        Ok(())
    }

    pub fn finish(self) -> io::Result<PathBuf> {
        if self.offset != self.len {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.file.sync_all()?;
        if self.file.metadata()?.len() != self.len || self.hasher.clone().finalize()[..] != self.key
        {
            self.cancel()?;
            return Err(io::Error::new(ErrorKind::InvalidData, "SHA-256 mismatch"));
        }
        let target = self.target;
        ensure_dir(target.parent().unwrap())?;
        if exists(&target)? && target != self.path.with_extension("blob") {
            return Err(ErrorKind::AlreadyExists.into());
        }
        fs::rename(&self.path, &target)?;
        Ok(target)
    }

    pub fn cancel(self) -> io::Result<()> {
        fs::remove_file(self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn named_cache_reuses_verified_files_and_retains_only_selected_jobs() -> io::Result<()> {
        let dir = tempdir()?;
        let a = Sha256::digest(b"first").into();
        let b = Sha256::digest(b"second").into();
        let first = Cache::named(&dir, a, "原文件.txt")?;
        let second = Cache::named(&dir, b, "原文件.txt")?;
        let mut one = first.begin(a, 5)?;
        let mut two = second.begin(b, 6)?;
        one.append(b"first")?;
        two.append(b"sec")?;
        let file = one.finish()?;
        let alias = Cache::named(&dir, a, "另一个文件名.txt")?;
        assert_eq!(alias.cached(&a)?, Some(file.clone()));
        let user = file.with_file_name("我的文件.txt");
        fs::write(&user, b"personal")?;
        Cache::open(&dir)?.retain(&[b])?;
        assert!(!file.exists());
        assert_eq!(two.offset(), 3);
        two.append(b"ond")?;
        let output = two.finish()?;
        fs::write(&output, b"edited")?;
        assert_eq!(second.cached(&b)?, None);
        Cache::open(&dir)?.clear()?;
        assert_eq!(fs::read(user)?, b"personal");
        assert_eq!(fs::read(output)?, b"edited");
        assert!(Cache::named(&dir, b, "../escape").is_err());
        Ok(())
    }

    #[test]
    fn resumes_after_restart_and_only_publishes_verified_files() -> io::Result<()> {
        let dir = tempdir()?;
        let key = Sha256::digest(b"hello").into();
        let cache = Cache::open(&dir)?;
        let mut part = cache.begin(key, 5)?;
        part.append(b"hel")?;
        assert!(cache.begin(key, 5).is_err());
        assert_eq!(cache.cached(&key)?, None);
        drop(part);
        let cache = Cache::open(&dir)?;
        let mut part = cache.begin(key, 5)?;
        assert_eq!(part.offset(), 3);
        assert!(part.append(b"loo").is_err());
        part.append(b"lo")?;
        let ready = part.finish()?;
        assert_eq!(fs::read(&ready)?, b"hello");
        assert_eq!(cache.cached(&key)?.as_ref(), Some(&ready));
        assert_eq!(
            cache.begin(key, 5).unwrap_err().kind(),
            ErrorKind::AlreadyExists
        );
        fs::write(&ready, b"other")?;
        assert!(cache.cached(&key)?.is_none());
        let mut repair = cache.begin(key, 5)?;
        repair.append(b"hello")?;
        assert_eq!(repair.finish()?, ready);
        assert_eq!(cache.cached(&key)?, Some(ready));
        Ok(())
    }

    #[test]
    fn rejects_bad_content_and_cancels_partial_data() -> io::Result<()> {
        let dir = tempdir()?;
        let cache = Cache::open(&dir)?;
        let key = Sha256::digest(b"abc").into();
        let mut part = cache.begin(key, 3)?;
        part.append(b"x")?;
        assert_eq!(part.finish().unwrap_err().kind(), ErrorKind::UnexpectedEof);
        let mut part = cache.begin(key, 3)?;
        part.append(b"yz")?;
        assert_eq!(part.finish().unwrap_err().kind(), ErrorKind::InvalidData);
        let part = cache.begin(key, 3)?;
        assert_eq!(part.offset(), 0);
        part.cancel()?;
        assert_eq!(fs::read_dir(&cache.root)?.count(), 0);
        Ok(())
    }

    #[test]
    fn clearing_keeps_user_files_and_paste_destinations() -> io::Result<()> {
        let dir = tempdir()?;
        let cache = Cache::open(&dir)?;
        let empty = Sha256::digest([]).into();
        let blob = cache.begin(empty, 0)?.finish()?;
        let pasted = dir.path().join("pasted.txt");
        fs::copy(&blob, &pasted)?;
        let other = cache.root.join("other.part");
        fs::write(&other, b"untouched")?;
        let mut pending = cache.begin([7; 32], 2)?;
        pending.append(b"a")?;
        cache.clear_completed()?;
        assert!(!blob.exists());
        drop(pending);
        assert_eq!(cache.begin([7; 32], 2)?.offset(), 1);
        cache.clear()?;
        assert!(pasted.exists());
        assert_eq!(fs::read(&other)?, b"untouched");
        assert_eq!(fs::read_dir(&cache.root)?.count(), 1);
        Ok(())
    }
}
