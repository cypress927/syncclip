//! Persist individual items atomically. The on-wire type deliberately has no
//! source paths, client-supplied peer identifier, or local transfer state.
use bincode::Options;
use image::{ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Cursor, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
    time::SystemTime,
};
use syncclip_core::cache::Digest;
use syncclip_windows::{clipboard::Content, file_group_descriptor};

pub const MAX_MESSAGE: usize = 30 * 1024 * 1024;
fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_owned())
}

#[derive(Serialize, Deserialize, Clone)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub digest: Digest,
    pub preview: Vec<u8>,
}
#[derive(Serialize, Deserialize)]
pub enum Body {
    Text(String),
    Image(Vec<u8>),
    Files(Vec<FileInfo>),
}
#[derive(Serialize, Deserialize)]
pub struct Message {
    pub nonce: [u8; 16],
    pub at: i64,
    pub body: Body,
}
#[derive(Serialize, Deserialize, Clone)]
pub struct Origin {
    pub path: PathBuf,
    pub len: u64,
    pub modified: SystemTime,
}
#[derive(Serialize, Deserialize)]
pub struct Record {
    pub group: String,
    pub source: String,
    pub name: String,
    pub message: Message,
    pub origins: Vec<Origin>,
    pub local: bool,
}

fn reader<R: io::BufRead + Seek>(input: R) -> io::Result<ImageReader<R>> {
    let mut reader = ImageReader::new(input).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(16384);
    limits.max_image_height = Some(16384);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader)
}
fn preview<R: io::BufRead + Seek>(input: R) -> io::Result<Vec<u8>> {
    let img = reader(input)?
        .decode()
        .map_err(|_| invalid("图片格式或大小不受支持"))?;
    let mut out = Cursor::new(Vec::new());
    img.thumbnail(180, 120)
        .write_to(&mut out, ImageFormat::Png)
        .map_err(io::Error::other)?;
    Ok(out.into_inner())
}

impl Origin {
    pub fn valid(&self) -> bool {
        fs::symlink_metadata(&self.path).is_ok_and(|m| {
            m.is_file() && m.len() == self.len && m.modified().ok() == Some(self.modified)
        })
    }
    fn prepare(path: PathBuf) -> io::Result<(Self, FileInfo)> {
        let meta = fs::symlink_metadata(&path)?;
        if !meta.is_file() {
            return Err(invalid("仅支持普通文件，请先将文件夹打包"));
        }
        let name = path
            .file_name()
            .and_then(|x| x.to_str())
            .ok_or_else(|| invalid("文件名无效"))?
            .to_owned();
        file_group_descriptor(&name, meta.len())?;
        let origin = Self {
            path,
            len: meta.len(),
            modified: meta.modified()?,
        };
        let mut f = File::open(&origin.path)?;
        let mut sha = Sha256::new();
        io::copy(&mut f, &mut sha)?;
        let digest = sha.finalize().into();
        f.rewind()?;
        let preview = if ImageFormat::from_path(&origin.path).is_ok() {
            preview(io::BufReader::new(f)).unwrap_or_default()
        } else {
            Vec::new()
        };
        if !origin.valid() {
            return Err(invalid("文件在共享过程中发生变化，请重新复制"));
        }
        Ok((
            origin,
            FileInfo {
                name,
                size: meta.len(),
                digest,
                preview,
            },
        ))
    }
}
impl Message {
    pub fn prepare(content: Content, at: i64) -> io::Result<(Self, Vec<Origin>)> {
        let mut origins = Vec::new();
        let body = match content {
            Content::Text(s) => Body::Text(s),
            Content::Image(png) => Body::Image(png),
            Content::Files(paths) => {
                if paths.len() > 128 {
                    return Err(invalid("一次最多共享 128 个文件"));
                }
                let mut files = Vec::new();
                for path in paths {
                    let (src, info) = Origin::prepare(path)?;
                    files.push(info);
                    origins.push(src);
                }
                Body::Files(files)
            }
        };
        let message = Self {
            nonce: rand::random(),
            at,
            body,
        };
        message.validate()?;
        Ok((message, origins))
    }
    fn validate(&self) -> io::Result<()> {
        match &self.body {
            Body::Text(s) if s.is_empty() || s.contains('\0') => {
                return Err(invalid("文本为空或包含空字符"));
            }
            Body::Files(files) => {
                if files.is_empty() || files.len() > 128 {
                    return Err(invalid("文件数量无效"));
                }
                let mut names = std::collections::HashSet::new();
                for f in files {
                    file_group_descriptor(&f.name, f.size)?;
                    if !names.insert(f.name.to_lowercase()) {
                        return Err(invalid("同一次分享包含同名文件，请分开复制"));
                    }
                    if !f.preview.is_empty() {
                        if f.preview.len() > 128 * 1024 {
                            return Err(invalid("缩略图太大"));
                        }
                        let dims = reader(Cursor::new(&f.preview))?
                            .into_dimensions()
                            .map_err(io::Error::other)?;
                        if dims.0 > 180
                            || dims.1 > 120
                            || !f.preview.starts_with(b"\x89PNG\r\n\x1a\n")
                        {
                            return Err(invalid("缩略图无效"));
                        }
                    }
                }
            }
            Body::Image(bytes) => {
                if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
                    return Err(invalid("截图格式错误"));
                }
                self.image_preview()?;
            }
            _ => (),
        }
        Ok(())
    }
    pub fn image_preview(&self) -> io::Result<Vec<u8>> {
        if let Body::Image(ref data) = self.body {
            preview(Cursor::new(data))
        } else {
            Ok(Vec::new())
        }
    }
    pub fn files(&self) -> &[FileInfo] {
        if let Body::Files(ref files) = self.body {
            files
        } else {
            &[]
        }
    }
    pub fn encode(&self) -> io::Result<Vec<u8>> {
        bincode::DefaultOptions::new()
            .with_limit(MAX_MESSAGE as u64)
            .serialize(self)
            .map_err(|_| invalid("记录超过 30 MiB，请改用文件分享"))
    }
    pub fn decode(data: &[u8]) -> io::Result<Self> {
        if data.len() > MAX_MESSAGE {
            return Err(invalid("记录太大"));
        }
        let msg: Self = bincode::DefaultOptions::new()
            .with_limit(MAX_MESSAGE as u64)
            .deserialize(data)
            .map_err(|_| invalid("无法识别的记录格式"))?;
        msg.validate()?;
        Ok(msg)
    }
}
impl Record {
    pub fn id(&self) -> String {
        let mut h = Sha256::new();
        h.update(&self.group);
        h.update(&self.source);
        h.update(self.message.nonce);
        hex::encode(h.finalize())
    }
}

pub fn atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or_else(|| invalid("缺少目录"))?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

pub struct History(PathBuf);
impl History {
    pub fn open(dir: &Path) -> io::Result<Self> {
        let root = dir.join("history");
        fs::create_dir_all(&root)?;
        if !fs::symlink_metadata(&root)?.is_dir() {
            return Err(invalid("记录目录无效"));
        }
        Ok(Self(root))
    }
    fn path(&self, id: &str) -> PathBuf {
        self.0.join(format!("{id}.clip"))
    }
    pub fn save(&self, record: &Record) -> io::Result<()> {
        atomic(
            &self.path(&record.id()),
            &bincode::serialize(record).map_err(io::Error::other)?,
        )
    }
    pub fn forget(&self, r: &Record) -> io::Result<()> {
        let file = self.path(&r.id());
        if file.try_exists()? {
            fs::remove_file(file)?;
        }
        Ok(())
    }
    pub fn load(&self) -> io::Result<(Vec<Record>, usize)> {
        let mut records = Vec::new();
        let mut rejected = 0;
        for file in fs::read_dir(&self.0)? {
            let entry = file?;
            let path = entry.path();
            if !entry.file_type()?.is_file() || path.extension().is_none_or(|ext| ext != "clip") {
                continue;
            }
            let decode = || -> io::Result<Record> {
                let mut bytes = Vec::new();
                File::open(&path)?.take(40 << 20).read_to_end(&mut bytes)?;
                let r: Record = bincode::DefaultOptions::new()
                    .with_fixint_encoding()
                    .with_limit(40 << 20)
                    .deserialize(&bytes)
                    .map_err(io::Error::other)?;
                if self.path(&r.id()) != path
                    || (r.local && r.message.files().len() != r.origins.len())
                    || (!r.local && !r.origins.is_empty())
                {
                    return Err(invalid("记录来源无效"));
                }
                r.message.validate()?;
                Ok(r)
            };
            match decode() {
                Ok(r) => records.push(r),
                Err(_) => rejected += 1,
            }
        }
        records.sort_by_key(|r| std::cmp::Reverse(r.message.at));
        Ok((records, rejected))
    }
}

type Catalog = HashMap<(String, Digest), Vec<Origin>>;
#[derive(Clone, Default)]
pub struct Sources(Arc<RwLock<Catalog>>);
impl Sources {
    pub fn add(&self, record: &Record) {
        if !record.local {
            return;
        }
        let mut map = self.0.write().unwrap();
        for (info, path) in record.message.files().iter().zip(&record.origins) {
            map.entry((record.group.clone(), info.digest))
                .or_default()
                .push(path.clone());
        }
    }
    pub fn clear(&self) {
        self.0.write().unwrap().clear();
    }
    pub fn read(&self, group: &str, key: Digest, offset: u64, out: &mut [u8]) -> io::Result<()> {
        let map = self.0.read().unwrap();
        let info = map
            .get(&(group.to_owned(), key))
            .and_then(|xs| xs.iter().find(|src| src.valid()))
            .ok_or(io::ErrorKind::NotFound)?;
        if offset
            .checked_add(out.len() as u64)
            .is_none_or(|end| end > info.len)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        let mut file = File::open(&info.path)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(out)?;
        if !info.valid() {
            return Err(io::ErrorKind::NotFound.into());
        }
        Ok(())
    }
}
