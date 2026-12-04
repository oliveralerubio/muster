//! In-memory filesystem with the `std::fs` interface, for the WebAssembly
//! build (see [`crate::platform`]). One tree per thread; paths are
//! normalized to absolute ones (the working directory is `/`). There are no
//! symbolic links (nothing can create one here) and permissions are kept
//! only as the read-only flag.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

pub use std::fs::TryLockError;

#[derive(Debug, Clone)]
enum Node {
    File {
        data: Vec<u8>,
        modified: SystemTime,
        readonly: bool,
    },
    Dir {
        modified: SystemTime,
    },
}

thread_local! {
    static TREE: RefCell<BTreeMap<PathBuf, Node>> = RefCell::new(root());
}

fn root() -> BTreeMap<PathBuf, Node> {
    let mut tree = BTreeMap::new();
    tree.insert(
        PathBuf::from("/"),
        Node::Dir {
            modified: SystemTime::UNIX_EPOCH,
        },
    );
    tree
}

/// Every file under `dir` (relative path -> bytes), for snapshots.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let dir = normalize(dir);
    TREE.with(|t| {
        t.borrow()
            .iter()
            .filter_map(|(path, node)| match node {
                Node::File { data, .. } => path
                    .strip_prefix(&dir)
                    .ok()
                    .filter(|rel| !rel.as_os_str().is_empty())
                    .map(|rel| (rel.to_path_buf(), data.clone())),
                Node::Dir { .. } => None,
            })
            .collect()
    })
}

/// Forget every file and directory (a fresh, empty machine set).
pub fn reset() {
    TREE.with(|t| *t.borrow_mut() = root());
}

fn now() -> SystemTime {
    super::time::now()
}

fn error(kind: ErrorKind) -> io::Error {
    let text = match kind {
        ErrorKind::NotFound => "No such file or directory (os error 2)",
        ErrorKind::AlreadyExists => "File exists (os error 17)",
        ErrorKind::PermissionDenied => "Permission denied (os error 13)",
        ErrorKind::NotADirectory => "Not a directory (os error 20)",
        ErrorKind::IsADirectory => "Is a directory (os error 21)",
        ErrorKind::DirectoryNotEmpty => "Directory not empty (os error 39)",
        ErrorKind::InvalidInput => "Invalid argument (os error 22)",
        _ => "Input/output error (os error 5)",
    };
    io::Error::new(kind, text)
}

/// Absolute, without `.` and `..`.
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
        }
    }
    out
}

fn with_tree<T>(f: impl FnOnce(&mut BTreeMap<PathBuf, Node>) -> T) -> T {
    TREE.with(|t| f(&mut t.borrow_mut()))
}

fn parent_is_dir(tree: &BTreeMap<PathBuf, Node>, path: &Path) -> io::Result<()> {
    match path.parent() {
        None => Ok(()),
        Some(parent) => match tree.get(parent) {
            Some(Node::Dir { .. }) => Ok(()),
            Some(Node::File { .. }) => Err(error(ErrorKind::NotADirectory)),
            None => Err(error(ErrorKind::NotFound)),
        },
    }
}

fn children<'a>(
    tree: &'a BTreeMap<PathBuf, Node>,
    dir: &'a Path,
) -> impl Iterator<Item = (&'a PathBuf, &'a Node)> + 'a {
    tree.range(dir.to_path_buf()..)
        .skip(1)
        .take_while(move |(p, _)| p.starts_with(dir))
        .filter(move |(p, _)| p.parent() == Some(dir))
}

fn put_file(path: &Path, contents: &[u8]) -> io::Result<()> {
    let path = normalize(path);
    with_tree(|tree| {
        parent_is_dir(tree, &path)?;
        match tree.get_mut(&path) {
            Some(Node::Dir { .. }) => Err(error(ErrorKind::IsADirectory)),
            Some(Node::File { readonly: true, .. }) => Err(error(ErrorKind::PermissionDenied)),
            Some(Node::File { data, modified, .. }) => {
                *data = contents.to_vec();
                *modified = now();
                Ok(())
            }
            None => {
                tree.insert(
                    path,
                    Node::File {
                        data: contents.to_vec(),
                        modified: now(),
                        readonly: false,
                    },
                );
                Ok(())
            }
        }
    })
}

pub fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get(&path) {
        Some(Node::File { data, .. }) => Ok(data.clone()),
        Some(Node::Dir { .. }) => Err(error(ErrorKind::IsADirectory)),
        None => Err(error(ErrorKind::NotFound)),
    })
}

pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {
    String::from_utf8(read(path)?)
        .map_err(|_| io::Error::new(ErrorKind::InvalidData, "stream did not contain valid UTF-8"))
}

pub fn write<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> io::Result<()> {
    put_file(path.as_ref(), contents.as_ref())
}

pub fn exists<P: AsRef<Path>>(path: P) -> io::Result<bool> {
    let path = normalize(path.as_ref());
    Ok(with_tree(|tree| tree.contains_key(&path)))
}

pub fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| {
        if tree.contains_key(&path) {
            return Err(error(ErrorKind::AlreadyExists));
        }
        parent_is_dir(tree, &path)?;
        tree.insert(path, Node::Dir { modified: now() });
        Ok(())
    })
}

pub fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| {
        let mut at = PathBuf::from("/");
        for component in path.components().skip(1) {
            at.push(component);
            match tree.get(&at) {
                Some(Node::Dir { .. }) => {}
                Some(Node::File { .. }) => return Err(error(ErrorKind::AlreadyExists)),
                None => {
                    tree.insert(at.clone(), Node::Dir { modified: now() });
                }
            }
        }
        Ok(())
    })
}

pub fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get(&path) {
        Some(Node::File { .. }) => {
            tree.remove(&path);
            Ok(())
        }
        Some(Node::Dir { .. }) => Err(error(ErrorKind::IsADirectory)),
        None => Err(error(ErrorKind::NotFound)),
    })
}

pub fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get(&path) {
        Some(Node::Dir { .. }) => {
            if children(tree, &path).next().is_some() {
                return Err(error(ErrorKind::DirectoryNotEmpty));
            }
            tree.remove(&path);
            Ok(())
        }
        Some(Node::File { .. }) => Err(error(ErrorKind::NotADirectory)),
        None => Err(error(ErrorKind::NotFound)),
    })
}

pub fn remove_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get(&path) {
        Some(Node::Dir { .. }) => {
            tree.retain(|p, _| !p.starts_with(&path));
            Ok(())
        }
        Some(Node::File { .. }) => Err(error(ErrorKind::NotADirectory)),
        None => Err(error(ErrorKind::NotFound)),
    })
}

pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    let (from, to) = (normalize(from.as_ref()), normalize(to.as_ref()));
    with_tree(|tree| {
        let node = tree
            .get(&from)
            .cloned()
            .ok_or_else(|| error(ErrorKind::NotFound))?;
        parent_is_dir(tree, &to)?;
        if from == to {
            return Ok(());
        }
        match (&node, tree.get(&to)) {
            (Node::File { .. }, Some(Node::Dir { .. })) => {
                return Err(error(ErrorKind::IsADirectory))
            }
            (Node::Dir { .. }, Some(Node::File { .. })) => {
                return Err(error(ErrorKind::NotADirectory))
            }
            (Node::Dir { .. }, Some(Node::Dir { .. })) if children(tree, &to).next().is_some() => {
                return Err(error(ErrorKind::DirectoryNotEmpty))
            }
            _ => {}
        }
        if to.starts_with(&from) {
            return Err(error(ErrorKind::InvalidInput));
        }
        tree.retain(|p, _| !p.starts_with(&to));
        let moved: Vec<(PathBuf, Node)> = tree
            .iter()
            .filter(|(p, _)| p.starts_with(&from))
            .map(|(p, n)| (p.clone(), n.clone()))
            .collect();
        for (path, node) in moved {
            tree.remove(&path);
            let rel = path.strip_prefix(&from).expect("under from");
            let dest = if rel.as_os_str().is_empty() {
                to.clone()
            } else {
                to.join(rel)
            };
            tree.insert(dest, node);
        }
        Ok(())
    })
}

pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<u64> {
    let data = read(from)?;
    put_file(to.as_ref(), &data)?;
    Ok(data.len() as u64)
}

pub fn metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    let path = normalize(path.as_ref());
    with_tree(|tree| {
        tree.get(&path)
            .map(Metadata::of)
            .ok_or_else(|| error(ErrorKind::NotFound))
    })
}

/// Same as [`metadata`]: there are no symbolic links.
pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    metadata(path)
}

pub fn canonicalize<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    let path = normalize(path.as_ref());
    if exists(&path)? {
        Ok(path)
    } else {
        Err(error(ErrorKind::NotFound))
    }
}

/// Always fails: there are no symbolic links.
pub fn read_link<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    metadata(path)?;
    Err(error(ErrorKind::InvalidInput))
}

pub fn set_permissions<P: AsRef<Path>>(path: P, perm: Permissions) -> io::Result<()> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get_mut(&path) {
        Some(Node::File { readonly, .. }) => {
            *readonly = perm.readonly;
            Ok(())
        }
        Some(Node::Dir { .. }) => Ok(()),
        None => Err(error(ErrorKind::NotFound)),
    })
}

pub fn read_dir<P: AsRef<Path>>(path: P) -> io::Result<ReadDir> {
    let path = normalize(path.as_ref());
    with_tree(|tree| match tree.get(&path) {
        Some(Node::Dir { .. }) => Ok(ReadDir {
            entries: children(tree, &path)
                .map(|(p, n)| DirEntry {
                    path: p.clone(),
                    meta: Metadata::of(n),
                })
                .collect::<Vec<_>>()
                .into_iter(),
        }),
        Some(Node::File { .. }) => Err(error(ErrorKind::NotADirectory)),
        None => Err(error(ErrorKind::NotFound)),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileType {
    dir: bool,
}

impl FileType {
    pub fn is_dir(&self) -> bool {
        self.dir
    }
    pub fn is_file(&self) -> bool {
        !self.dir
    }
    pub fn is_symlink(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permissions {
    readonly: bool,
}

impl Permissions {
    pub fn readonly(&self) -> bool {
        self.readonly
    }
    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }
}

#[derive(Debug, Clone)]
pub struct Metadata {
    file_type: FileType,
    len: u64,
    modified: SystemTime,
    readonly: bool,
}

impl Metadata {
    fn of(node: &Node) -> Self {
        match node {
            Node::File {
                data,
                modified,
                readonly,
            } => Self {
                file_type: FileType { dir: false },
                len: data.len() as u64,
                modified: *modified,
                readonly: *readonly,
            },
            Node::Dir { modified } => Self {
                file_type: FileType { dir: true },
                len: 0,
                modified: *modified,
                readonly: false,
            },
        }
    }
    pub fn file_type(&self) -> FileType {
        self.file_type
    }
    pub fn is_dir(&self) -> bool {
        self.file_type.dir
    }
    pub fn is_file(&self) -> bool {
        !self.file_type.dir
    }
    pub fn is_symlink(&self) -> bool {
        false
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn permissions(&self) -> Permissions {
        Permissions {
            readonly: self.readonly,
        }
    }
    pub fn modified(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
    pub fn accessed(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
    pub fn created(&self) -> io::Result<SystemTime> {
        Ok(self.modified)
    }
}

pub struct ReadDir {
    entries: std::vec::IntoIter<DirEntry>,
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;
    fn next(&mut self) -> Option<Self::Item> {
        self.entries.next().map(Ok)
    }
}

#[derive(Debug)]
pub struct DirEntry {
    path: PathBuf,
    meta: Metadata,
}

impl DirEntry {
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }
    pub fn file_name(&self) -> OsString {
        self.path
            .file_name()
            .map(OsString::from)
            .unwrap_or_default()
    }
    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(self.meta.file_type)
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        Ok(self.meta.clone())
    }
}

#[derive(Debug, Default)]
pub struct DirBuilder {
    recursive: bool,
}

impl DirBuilder {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn recursive(&mut self, recursive: bool) -> &mut Self {
        self.recursive = recursive;
        self
    }
    pub fn create<P: AsRef<Path>>(&self, path: P) -> io::Result<()> {
        if self.recursive {
            create_dir_all(path)
        } else {
            create_dir(path)
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

impl OpenOptions {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn read(&mut self, v: bool) -> &mut Self {
        self.read = v;
        self
    }
    pub fn write(&mut self, v: bool) -> &mut Self {
        self.write = v;
        self
    }
    pub fn append(&mut self, v: bool) -> &mut Self {
        self.append = v;
        self
    }
    pub fn truncate(&mut self, v: bool) -> &mut Self {
        self.truncate = v;
        self
    }
    pub fn create(&mut self, v: bool) -> &mut Self {
        self.create = v;
        self
    }
    pub fn create_new(&mut self, v: bool) -> &mut Self {
        self.create_new = v;
        self
    }
    pub fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        let path = normalize(path.as_ref());
        let writable = self.write || self.append;
        with_tree(|tree| {
            match tree.get_mut(&path) {
                Some(_) if self.create_new => return Err(error(ErrorKind::AlreadyExists)),
                Some(Node::Dir { .. }) if writable => return Err(error(ErrorKind::IsADirectory)),
                Some(Node::File { readonly: true, .. }) if writable => {
                    return Err(error(ErrorKind::PermissionDenied))
                }
                Some(Node::File { data, modified, .. }) => {
                    if self.truncate && writable {
                        data.clear();
                        *modified = now();
                    }
                }
                Some(Node::Dir { .. }) => {}
                None if (self.create || self.create_new) && writable => {
                    parent_is_dir(tree, &path)?;
                    tree.insert(
                        path.clone(),
                        Node::File {
                            data: Vec::new(),
                            modified: now(),
                            readonly: false,
                        },
                    );
                }
                None => return Err(error(ErrorKind::NotFound)),
            }
            Ok(())
        })?;
        Ok(File {
            path,
            pos: 0,
            append: self.append,
            writable,
        })
    }
}

/// An open file: reads and writes go straight to the shared tree.
#[derive(Debug)]
pub struct File {
    path: PathBuf,
    pos: u64,
    append: bool,
    writable: bool,
}

impl File {
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().read(true).open(path)
    }
    pub fn create<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    }
    pub fn create_new<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    }
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }
    pub fn metadata(&self) -> io::Result<Metadata> {
        metadata(&self.path)
    }
    pub fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }
    /// Locks are trivially free: one thread runs every simulated command.
    pub fn lock(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn lock_shared(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn try_lock(&self) -> Result<(), TryLockError> {
        Ok(())
    }
    pub fn try_lock_shared(&self) -> Result<(), TryLockError> {
        Ok(())
    }
    pub fn unlock(&self) -> io::Result<()> {
        Ok(())
    }
    pub fn set_len(&self, size: u64) -> io::Result<()> {
        self.with_data(|data| data.resize(size as usize, 0))
    }
    pub fn set_permissions(&self, perm: Permissions) -> io::Result<()> {
        set_permissions(&self.path, perm)
    }
    pub fn set_modified(&self, time: SystemTime) -> io::Result<()> {
        with_tree(|tree| match tree.get_mut(&self.path) {
            Some(Node::File { modified, .. }) | Some(Node::Dir { modified }) => {
                *modified = time;
                Ok(())
            }
            None => Err(error(ErrorKind::NotFound)),
        })
    }
    fn with_data<T>(&self, f: impl FnOnce(&mut Vec<u8>) -> T) -> io::Result<T> {
        with_tree(|tree| match tree.get_mut(&self.path) {
            Some(Node::File { data, .. }) => Ok(f(data)),
            Some(Node::Dir { .. }) => Err(error(ErrorKind::IsADirectory)),
            None => Err(error(ErrorKind::NotFound)),
        })
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pos = self.pos as usize;
        let n = self.with_data(|data| {
            let available = data.len().saturating_sub(pos);
            let n = available.min(buf.len());
            buf[..n].copy_from_slice(&data[pos..pos + n]);
            n
        })?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Shared handles read from the start: enough for the callers here.
        let n = self.with_data(|data| {
            let n = data.len().min(buf.len());
            buf[..n].copy_from_slice(&data[..n]);
            n
        })?;
        Ok(n)
    }
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if !self.writable {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "Bad file descriptor (os error 9)",
            ));
        }
        let (append, pos) = (self.append, self.pos as usize);
        let end = self.with_data(|data| {
            let start = if append { data.len() } else { pos };
            if data.len() < start + buf.len() {
                data.resize(start + buf.len(), 0);
            }
            data[start..start + buf.len()].copy_from_slice(buf);
            start + buf.len()
        })?;
        self.pos = end as u64;
        let _ = self.set_modified(now());
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let len = self.with_data(|data| data.len() as u64)?;
        let next = match pos {
            SeekFrom::Start(n) => n as i64,
            SeekFrom::End(n) => len as i64 + n,
            SeekFrom::Current(n) => self.pos as i64 + n,
        };
        if next < 0 {
            return Err(error(ErrorKind::InvalidInput));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}
