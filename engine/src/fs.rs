use std::ffi::OsString;
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::AtomicBool;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_DIRECTORY, ERROR_FILE_NOT_FOUND, ERROR_NO_MORE_FILES, ERROR_PATH_NOT_FOUND,
    HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Globalization::{CompareStringOrdinal, CSTR_EQUAL};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FileBasicInfo, FileIdExtdDirectoryInfo, FileIdInfo, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_EXTD_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, VOLUME_NAME_DOS,
    VOLUME_NAME_GUID,
};

use crate::{check_cancel, Entry};

const SEP: u16 = b'\\' as u16;
const DOT: u16 = b'.' as u16;
const DIRECTORY: u32 = FILE_ATTRIBUTE_DIRECTORY;
const REPARSE: u32 = FILE_ATTRIBUTE_REPARSE_POINT;
const DIRECTORY_BUFFER_WORDS: usize = 32_768 / size_of::<u64>();

pub(crate) type Identity = [u8; 32];

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

fn file_error(operation: &str, path: &[u16], error: io::Error) -> String {
    format!("{operation} {}: {error}", String::from_utf16_lossy(path))
}

pub(crate) fn path_wide(path: &Path) -> Result<Vec<u16>, String> {
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    let mut name: Vec<_> = path.as_os_str().encode_wide().collect();
    if name.contains(&0) {
        return Err("The folder path contains a NUL character".into());
    }
    if name.starts_with(&wide(r"\\.\")) {
        return Err("Device paths cannot be scanned".into());
    }
    if !name.starts_with(&wide(r"\\?\")) {
        name = if name.starts_with(&[SEP, SEP]) {
            [wide(r"\\?\UNC\").as_slice(), &name[2..]].concat()
        } else {
            [wide(r"\\?\").as_slice(), &name].concat()
        };
    }
    if path.parent().is_some() && path.file_name().is_some() {
        while name.last() == Some(&SEP) {
            name.pop();
        }
    }
    Ok(name)
}

pub(crate) fn directory_key(wide_path: &[u16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity((wide_path.len() + 1) * size_of::<u16>());
    for word in wide_path {
        bytes.extend(word.to_le_bytes());
    }
    if wide_path.last() != Some(&SEP) {
        bytes.extend(SEP.to_le_bytes());
    }
    bytes
}

pub(crate) fn ancestors(path: &[u16]) -> Vec<PathBuf> {
    let path = PathBuf::from(OsString::from_wide(path));
    path.ancestors()
        .skip(1)
        .take_while(|ancestor| ancestor.has_root())
        .map(Path::to_path_buf)
        .collect()
}

pub(crate) fn ancestor_key(path: &Path) -> Vec<u8> {
    directory_key(&path.as_os_str().encode_wide().collect::<Vec<_>>())
}

pub(crate) fn immediate_parent_key(path: &[u16]) -> Vec<u8> {
    let path_buf = PathBuf::from(OsString::from_wide(path));
    path_buf
        .parent()
        .filter(|parent| parent.has_root())
        .map(ancestor_key)
        .unwrap_or_default()
}

pub(crate) fn key_basename(key: &[u8]) -> Result<OsString, String> {
    if !key.len().is_multiple_of(2) {
        return Err("Invalid path in the SizeShelf database".into());
    }
    let wide: Vec<_> = key
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    let path = PathBuf::from(OsString::from_wide(&wide));
    path.file_name()
        .map(std::ffi::OsStr::to_os_string)
        .ok_or_else(|| "Invalid child path in the SizeShelf database".into())
}

pub(crate) struct Directory {
    handle: HANDLE,
    pub(crate) identity: Identity,
}

impl Directory {
    pub(crate) fn open(path: &[u16], scan: bool) -> Result<Option<Self>, String> {
        let terminated: Vec<_> = path.iter().copied().chain([0]).collect();
        let mut access = FILE_READ_ATTRIBUTES;
        let mut share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        if scan {
            access |= FILE_LIST_DIRECTORY;
        } else {
            share |= FILE_SHARE_DELETE;
        }
        let handle = unsafe {
            CreateFileW(
                terminated.as_ptr(),
                access,
                share,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            match error.raw_os_error().map(|code| code as u32) {
                Some(ERROR_PATH_NOT_FOUND | ERROR_FILE_NOT_FOUND | ERROR_DIRECTORY) => {
                    return Ok(None)
                }
                _ => return Err(file_error("Opening folder", path, error)),
            }
        }

        let mut directory = Self {
            handle,
            identity: [0; 32],
        };
        let mut basic = FILE_BASIC_INFO::default();
        let mut id = FILE_ID_INFO::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut basic as *mut FILE_BASIC_INFO).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(file_error(
                "Reading folder attributes",
                path,
                io::Error::last_os_error(),
            ));
        }
        if basic.FileAttributes & (DIRECTORY | REPARSE) != DIRECTORY {
            return Ok(None);
        }
        let ok = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id as *mut FILE_ID_INFO).cast(),
                size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok == 0 {
            return Err(file_error(
                "Reading folder identity",
                path,
                io::Error::last_os_error(),
            ));
        }
        directory.identity[0..8].copy_from_slice(&id.VolumeSerialNumber.to_le_bytes());
        directory.identity[8..24].copy_from_slice(&id.FileId.Identifier);
        directory.identity[24..32].copy_from_slice(&basic.CreationTime.to_le_bytes());
        Ok(Some(directory))
    }

    pub(crate) fn canonical_path(&self) -> Result<Vec<u16>, String> {
        self.final_path(VOLUME_NAME_GUID)
            .or_else(|_| self.final_path(VOLUME_NAME_DOS))
            .map_err(|error| format!("Resolving the folder path: {error}"))
    }

    fn final_path(&self, flags: u32) -> io::Result<Vec<u16>> {
        let mut buffer = vec![0; 512];
        loop {
            let length = unsafe {
                GetFinalPathNameByHandleW(
                    self.handle,
                    buffer.as_mut_ptr(),
                    buffer.len() as u32,
                    flags,
                )
            } as usize;
            if length == 0 {
                return Err(io::Error::last_os_error());
            }
            if length < buffer.len() {
                buffer.truncate(length);
                return Ok(buffer);
            }
            buffer.resize(length + 1, 0);
        }
    }

    fn read_batch(
        &self,
        path: &[u16],
        buffer: &mut [u64],
        database: &DatabaseFiles,
        contents: &mut Contents,
    ) -> Result<bool, String> {
        let excluded = if self.identity == database.parent {
            &database.names[..]
        } else {
            &[]
        };
        let length = std::mem::size_of_val(buffer);
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle,
                FileIdExtdDirectoryInfo,
                buffer.as_mut_ptr().cast(),
                length as u32,
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                return Ok(false);
            }
            return Err(file_error("Listing folder", path, error));
        }
        // The input buffer is initialized and aligned on a u64 boundary.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length) };
        for record in Records::new(bytes) {
            let record = record?;
            if record.name == [DOT] || record.name == [DOT, DOT] || record.attributes & REPARSE != 0
            {
                continue;
            }
            if record.attributes & DIRECTORY != 0 {
                contents.children.push(Child {
                    name: record.name.to_vec(),
                    file_id: record.file_id,
                    created: record.created,
                });
            } else if !excluded.iter().any(|name| ordinal_equal(name, record.name)) {
                let length =
                    u64::try_from(record.length).map_err(|_| "A file reported a negative size")?;
                contents.entry.bytes = crate::add(contents.entry.bytes, length)?;
                contents.entry.files = crate::add(contents.entry.files, 1)?;
            }
        }
        Ok(true)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.handle) };
    }
}

fn ordinal_equal(first: &[u16], second: &[u16]) -> bool {
    unsafe {
        CompareStringOrdinal(
            first.as_ptr(),
            first.len() as i32,
            second.as_ptr(),
            second.len() as i32,
            1,
        ) == CSTR_EQUAL
    }
}

pub(crate) struct DatabaseFiles {
    parent: Identity,
    names: [Vec<u16>; 4],
}

impl DatabaseFiles {
    pub(crate) fn new(db: &Path) -> Result<Self, String> {
        let parent = path_wide(db.parent().ok_or("The database path has no parent")?)?;
        let terminated: Vec<_> = parent.iter().copied().chain([0]).collect();
        // Resolve links in the database's parent. The scanner still refuses to walk
        // across any reparse point it sees in the directory being measured.
        let handle = unsafe {
            CreateFileW(
                terminated.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(file_error(
                "Opening database folder",
                &parent,
                io::Error::last_os_error(),
            ));
        }
        let parent_handle = Directory {
            handle,
            identity: [0; 32],
        };
        let canonical = parent_handle.canonical_path()?;
        let parent = Directory::open(&canonical, false)?
            .ok_or("The database folder moved")?
            .identity;
        let name: Vec<_> = db
            .file_name()
            .ok_or("The database path has no filename")?
            .encode_wide()
            .collect();
        let names = ["", "-journal", "-wal", "-shm"]
            .map(|suffix| [name.as_slice(), &wide(suffix)].concat());
        Ok(Self { parent, names })
    }
}

struct Child {
    name: Vec<u16>,
    file_id: [u8; 16],
    created: i64,
}

#[derive(Default)]
struct Contents {
    entry: Entry,
    children: Vec<Child>,
}

struct Folder {
    directory: Directory,
    path: Vec<u16>,
    contents: Contents,
    started: bool,
    partial: bool,
}

#[cfg(test)]
pub(crate) fn walk(
    root: Directory,
    path: Vec<u16>,
    database: &DatabaseFiles,
    cancel: &AtomicBool,
    mut completed: impl FnMut(&[u16], &Identity, Entry) -> Result<(), String>,
) -> Result<(Directory, Entry), String> {
    walk_with_mode(
        root,
        path,
        database,
        cancel,
        false,
        |path, identity, entry, _| completed(path, identity, entry),
        |_, _| unreachable!("strict scans do not skip folders"),
    )
    .map(|(root, entry, _)| (root, entry))
}

pub(crate) fn walk_with_mode(
    root: Directory,
    path: Vec<u16>,
    database: &DatabaseFiles,
    cancel: &AtomicBool,
    allow_partial: bool,
    mut completed: impl FnMut(&[u16], &Identity, Entry, bool) -> Result<(), String>,
    mut inaccessible: impl FnMut(&[u16], &Identity) -> Result<Entry, String>,
) -> Result<(Directory, Entry, bool), String> {
    let mut buffer = vec![0; DIRECTORY_BUFFER_WORDS];
    let mut stack = vec![Folder {
        directory: root,
        path,
        contents: Contents::default(),
        started: false,
        partial: false,
    }];
    loop {
        check_cancel(cancel)?;
        let parent = stack.last_mut().expect("root is on the stack");
        if let Some(child) = parent.contents.children.pop() {
            let mut path = parent.path.clone();
            if path.last() != Some(&SEP) {
                path.push(SEP);
            }
            path.extend(child.name);
            let mut identity = parent.directory.identity;
            identity[8..24].copy_from_slice(&child.file_id);
            identity[24..].copy_from_slice(&child.created.to_le_bytes());
            let directory = match Directory::open(&path, true) {
                Ok(Some(directory)) if directory.identity == identity => directory,
                Ok(_) => {
                    return Err(format!(
                        "Folder moved or became a reparse point: {}",
                        String::from_utf16_lossy(&path)
                    ))
                }
                Err(_) if allow_partial => {
                    parent
                        .contents
                        .entry
                        .include(inaccessible(&path, &identity)?)?;
                    parent.partial = true;
                    continue;
                }
                Err(error) => return Err(error),
            };
            stack.push(Folder {
                directory,
                path,
                contents: Contents::default(),
                started: false,
                partial: false,
            });
            continue;
        }
        match parent
            .directory
            .read_batch(&parent.path, &mut buffer, database, &mut parent.contents)
        {
            Ok(true) => {
                parent.started = true;
                continue;
            }
            Ok(false) => {}
            Err(error) if !allow_partial || stack.len() == 1 => return Err(error),
            Err(_) => {
                let folder = stack.pop().expect("current folder is on the stack");
                let parent = stack.last_mut().expect("inaccessible folder has a parent");
                let saved = inaccessible(&folder.path, &folder.directory.identity)?;
                let entry = if folder.started {
                    folder.contents.entry
                } else {
                    saved
                };
                if folder.started {
                    completed(&folder.path, &folder.directory.identity, entry, true)?;
                }
                parent.contents.entry.include(entry)?;
                parent.partial = true;
                continue;
            }
        }
        let folder = stack.pop().expect("current folder is on the stack");
        let entry = folder.contents.entry;
        completed(
            &folder.path,
            &folder.directory.identity,
            entry,
            folder.partial,
        )?;
        let Some(parent) = stack.last_mut() else {
            return Ok((folder.directory, entry, folder.partial));
        };
        parent.contents.entry.include(entry)?;
        parent.partial |= folder.partial;
    }
}

struct Record<'a> {
    name: &'a [u16],
    file_id: [u8; 16],
    created: i64,
    length: i64,
    attributes: u32,
}

struct Records<'a>(Option<&'a [u8]>);

impl<'a> Records<'a> {
    fn new(buffer: &'a [u8]) -> Self {
        Self(Some(buffer))
    }
}

impl<'a> Iterator for Records<'a> {
    type Item = Result<Record<'a>, String>;

    fn next(&mut self) -> Option<Self::Item> {
        use FILE_ID_EXTD_DIR_INFO as Info;
        const NAME: usize = offset_of!(Info, FileName);
        let bytes = self.0.take()?;
        if bytes.len() < NAME {
            return Some(Err("Windows returned a truncated directory record".into()));
        }
        let field =
            |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
        let offset = field(offset_of!(Info, NextEntryOffset)) as usize;
        let name_length = field(offset_of!(Info, FileNameLength)) as usize;
        let end = NAME + name_length;
        if name_length == 0
            || !name_length.is_multiple_of(2)
            || end > bytes.len()
            || (offset != 0 && (offset < end || !offset.is_multiple_of(8) || offset >= bytes.len()))
        {
            return Some(Err("Windows returned an invalid directory record".into()));
        }
        // The aligned buffer and validated offsets above make this UTF-16 view aligned.
        let name = unsafe {
            std::slice::from_raw_parts(bytes[NAME..end].as_ptr().cast::<u16>(), name_length / 2)
        };
        if name
            .iter()
            .any(|&character| character == 0 || character == SEP || character == b'/' as u16)
        {
            return Some(Err("Windows returned an invalid filename".into()));
        }
        let field_i64 =
            |offset: usize| i64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap());
        let id = offset_of!(Info, FileId);
        if offset != 0 {
            self.0 = Some(&bytes[offset..]);
        }
        Some(Ok(Record {
            name,
            file_id: bytes[id..id + 16].try_into().unwrap(),
            created: field_i64(offset_of!(Info, CreationTime)),
            length: field_i64(offset_of!(Info, EndOfFile)),
            attributes: field(offset_of!(Info, FileAttributes)),
        }))
    }
}
