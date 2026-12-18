use core::slice;
use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::boxed::Box;
use alloc::sync::Arc;

use crate::console::Console;
use crate::fs::{BSIZE, FsError, Inode, Stat};
use crate::log::Operation;
use crate::param::{MAXOPBLOCKS, NDEV, NFILE};
use crate::pipe::Pipe;
use crate::proc;
use crate::sleeplock::SleepLock;
use crate::spinlock::SpinLock;
use crate::syscall::SysError;
use crate::vm::VA;

#[derive(Debug, Clone)]
pub enum FileType {
    None,
    Pipe { pipe: Arc<Pipe> },
    Inode { inode: Inode },
    Device { inode: Inode, major: u16 },
}

/// File metadata protected by table-wide spinlock
#[derive(Debug, Clone)]
pub struct FileMeta {
    pub ref_count: usize,
}

/// Per-file mutable state protected by per-file sleeplock
#[derive(Debug, Clone)]
pub struct FileInner {
    /// Index into the file table.
    pub readable: bool,
    pub writeable: bool,
    pub r#type: FileType,
    pub offset: u32,
}

impl Default for FileInner {
    fn default() -> Self {
        Self {
            readable: false,
            writeable: false,
            r#type: FileType::None,
            offset: 0,
        }
    }
}

pub static FILE_TABLE: FileTable = FileTable::new();
pub static R_LOG_TABLE: RLogTable = RLogTable::new();

static TARGET_COUNT: AtomicUsize = AtomicUsize::new(0);
const UE_TARGET_ID: usize = 1;
const ENABLE_READ_UE: bool = false;
const ENABLE_WRITE_UE: bool = false;

#[derive(Debug)]
pub struct RLogTable {
    pub file_meta: SpinLock<[FileMeta; NFILE]>,
    pub file_inner: [SleepLock<FileInner>; NFILE],
}

impl RLogTable {
    const fn new() -> Self {
        let file_meta = SpinLock::new(
            [const { FileMeta { ref_count: 0 } }; NFILE],
            "rlog-file-meta",
        );
        let file_inner = [const {
            SleepLock::new(
                FileInner {
                    readable: false,
                    writeable: false,
                    r#type: FileType::None,
                    offset: 0,
                },
                "rlog-file-inner",
            )
        }; NFILE];

        Self {
            file_meta,
            file_inner,
        }
    }
}

/// Global file table
#[derive(Debug)]
pub struct FileTable {
    /// Protects allocation and reference counts
    pub meta: SpinLock<[Option<Box<FileMeta>>; NFILE]>,
    /// Protects references to heap-allocated per-file states.
    pub inner: SpinLock<[Option<Arc<SleepLock<FileInner>>>; NFILE]>,
}

impl FileTable {
    const fn new() -> Self {
        let meta = SpinLock::new([const { None }; NFILE], "filetable");
        let inner = SpinLock::new([const { None }; NFILE], "file-inner-table");

        Self { meta, inner }
    }

    pub fn get_inner(&self, id: usize) -> Arc<SleepLock<FileInner>> {
        let inner_table = self.inner.lock();

        Arc::clone(
            inner_table[id]
                .as_ref()
                .expect("FileInner is not allocated"),
        )
    }

    pub fn take_inner(&self, id: usize) -> Arc<SleepLock<FileInner>> {
        let mut inner_table = self.inner.lock();

        inner_table[id].take().expect("FileInner is not allocated")
    }

    pub fn replace_file_meta(
        &self,
        slot: &mut Option<Box<FileMeta>>,
        id: usize,
    ) -> Option<Box<FileMeta>> {
        assert!(id < NFILE);
        assert!(slot.is_some());

        let current = slot.as_mut()?;

        let ref_count = R_LOG_TABLE.file_meta.lock()[id].ref_count;

        let new_meta = Box::new(FileMeta { ref_count });

        let old_meta = core::mem::replace(current, new_meta);

        Some(old_meta)
    }

    pub fn replace_file_inner(&self, id: usize) -> Result<Arc<SleepLock<FileInner>>, SysError> {
        assert!(id < NFILE);

        let (readable, writeable, r#type, offset) = {
            let r_log = R_LOG_TABLE.file_inner[id].lock();

            (
                r_log.readable,
                r_log.writeable,
                r_log.r#type.clone(),
                r_log.offset,
            )
        };

        let restored_type = match r#type {
            FileType::None => FileType::None,
            FileType::Pipe { pipe } => FileType::Pipe { pipe },
            FileType::Inode { inode } => {
                let dev = inode.dev;
                let inum = inode.inum;
                let inode = Inode::recovery_inode_get(dev, inum).ok_or(SysError::IoError)?;
                FileType::Inode { inode }
            }
            FileType::Device { inode, major } => {
                let dev = inode.dev;
                let inum = inode.inum;
                let inode = Inode::recovery_inode_get(dev, inum).ok_or(SysError::IoError)?;
                FileType::Device { inode, major }
            }
        };

        let new_inner = FileInner {
            readable,
            writeable,
            r#type: restored_type,
            offset,
        };
        let new_inner = Arc::new(SleepLock::new(new_inner, "file"));

        let mut inner_table = self.inner.lock();

        let slot = inner_table
            .get_mut(id)
            .and_then(|entry| entry.as_mut())
            .ok_or(SysError::IoError)?;

        let old_inner = core::mem::replace(slot, new_inner);

        Ok(old_inner)
    }
}

/// File handle, just an index into the `FileTable`
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub id: usize,
}

impl File {
    /// Allocates a file structure.
    pub fn alloc() -> Result<Self, FsError> {
        let mut meta_table = FILE_TABLE.meta.lock();

        for (i, meta) in meta_table.iter_mut().enumerate() {
            // FAULT: open(open), open(create)
            // FileMeta
            // 空きFileを探索する際にエラーが発生

            if meta.is_some() {
                let before = meta.as_mut().expect("alloc: file meta is none");
                println!("DEBUG: Before: {:p}", Box::as_ptr(before));

                let old_meta = FILE_TABLE
                    .replace_file_meta(meta, i)
                    .expect("FileMeta recovery failed");

                core::mem::forget(old_meta);
            }

            if meta.is_some() {
                let after = meta.as_mut().expect("alloc: file meta is none");
                println!("DEBUG: After : {:p}", Box::as_ptr(after));
            }

            let is_free = match meta.as_deref() {
                None => true,
                Some(file_meta) => file_meta.ref_count == 0,
            };

            if is_free {
                let new_inner = Arc::new(SleepLock::new(FileInner::default(), "file"));

                {
                    let mut inner_table = FILE_TABLE.inner.lock();
                    inner_table[i] = Some(new_inner);
                };

                match meta {
                    Some(file_meta) => {
                        file_meta.ref_count = 1;
                    }
                    None => {
                        *meta = Some(Box::new(FileMeta { ref_count: 1 }));
                    }
                }

                // 実際にテーブルが保持しているFileMetaのアドレス
                if let Some(file_meta) = meta.as_deref() {
                    println!(
                        "slot[{}]: table_slot={:p}, FileMeta={:p}",
                        i, meta as *const Option<Box<FileMeta>>, file_meta
                    );
                }

                // R-Log update
                R_LOG_TABLE.file_meta.lock()[i].ref_count = 1;

                return Ok(Self { id: i });
            }
        }

        err!(FsError::OutOfFile);
    }

    /// Incremets the reference count for the file.
    pub fn dup(&mut self) -> Self {
        let mut meta_table = FILE_TABLE.meta.lock();

        let meta = meta_table[self.id]
            .as_deref_mut()
            .expect("filedup: FileMeta is None");

        assert!(meta.ref_count >= 1, "filedup");

        meta.ref_count += 1;

        // R-Log update
        R_LOG_TABLE.file_meta.lock()[self.id].ref_count = meta.ref_count;

        self.clone()
    }

    /// Decrements the reference count and closes the file if it reaches 0.
    pub fn close(&mut self) {
        let mut meta_table = FILE_TABLE.meta.lock();
        let meta = meta_table[self.id]
            .as_deref_mut()
            .expect("fileclose: FileMeta is None");

        assert!(meta.ref_count >= 1, "fileclose");

        // FAULT: close
        // FileMeta
        // 対象Fileの参照数を減少させる際にエラーが発生

        meta.ref_count -= 1;

        // R-Log update
        R_LOG_TABLE.file_meta.lock()[self.id].ref_count = meta.ref_count;

        if meta.ref_count > 0 {
            return;
        }

        let inner_copy = {
            let file_inner_ref = FILE_TABLE.take_inner(self.id);
            let mut inner = file_inner_ref.lock();
            // copy inner before resetting fields
            let copy = inner.clone();

            meta.ref_count = 0;
            inner.r#type = FileType::None;

            drop(inner);

            // r-log update
            {
                let mut r_log = R_LOG_TABLE.file_inner[self.id].lock();
                *r_log = FileInner::default();
            }

            drop(meta_table);
            copy
        }; // Release locks before closing Pipe or putting Inode.

        match inner_copy.r#type {
            FileType::None => {}
            FileType::Pipe { pipe } => {
                pipe.close(inner_copy.writeable);
            }
            FileType::Inode { inode } | FileType::Device { inode, .. } => {
                let _op = Operation::begin();
                inode.put();
            }
        }
    }

    /// Gets metadata about file.
    pub fn stat(&self, addr: VA) -> Result<(), SysError> {
        let file_inner_ref = FILE_TABLE.get_inner(self.id);
        let file_inner = file_inner_ref.lock();

        match &file_inner.r#type {
            FileType::Inode { inode } | FileType::Device { inode, .. } => {
                let inode_inner = inode.lock();
                let stat = inode.stat(&inode_inner);
                inode.unlock(inode_inner);

                let src = unsafe {
                    slice::from_raw_parts(&stat as *const _ as *const u8, size_of::<Stat>())
                };
                if log!(proc::copy_to_user(src, addr)).is_err() {
                    err!(SysError::BadAddress);
                }

                Ok(())
            }
            _ => Err(SysError::BadDescriptor),
        }
    }

    /// Reads from file.
    pub fn read(&self, addr: VA, n: usize) -> Result<usize, SysError> {
        // prototype: emulate UE detection immediately before readable access
        if ENABLE_READ_UE && should_inject_file_inner_ue(self.id) {
            let _old_inner = FILE_TABLE.replace_file_inner(self.id)?;
        }

        let file_inner_ref = FILE_TABLE.get_inner(self.id);
        let mut file_inner = file_inner_ref.lock();

        if !file_inner.readable {
            err!(SysError::BadDescriptor);
        }

        match &mut file_inner.r#type {
            FileType::None => panic!("fileread"),

            FileType::Pipe { pipe } => pipe.read(addr, n),

            FileType::Inode { inode } => {
                let inode = inode.clone();
                let mut inode_inner = inode.lock();

                let dst = unsafe { slice::from_raw_parts_mut(addr.as_mut_ptr(), n) };
                let read = log!(inode.read(&mut inode_inner, file_inner.offset, dst, true));

                inode.unlock(inode_inner);
                if let Ok(read) = read {
                    file_inner.offset += read;

                    {
                        let r_logs = &R_LOG_TABLE.file_inner;
                        r_logs[self.id].lock().offset = file_inner.offset;
                    }
                }

                if let Ok(read) = read {
                    Ok(read as usize)
                } else {
                    err!(SysError::IoError);
                }
            }

            FileType::Device { inode: _, major } => match &DEVICES[*major as usize] {
                Some(dev) => (dev.read)(addr, n),
                None => err!(SysError::NoEntry),
            },
        }
    }

    /// Writes to a file.
    pub fn write(&mut self, addr: VA, n: usize) -> Result<usize, SysError> {
        if ENABLE_WRITE_UE && should_inject_file_inner_ue(self.id) {
            let _old_inner = FILE_TABLE.replace_file_inner(self.id)?;
        }

        let file_inner_ref = FILE_TABLE.get_inner(self.id);
        let mut file_inner = file_inner_ref.lock();

        if !file_inner.writeable {
            err!(SysError::BadDescriptor);
        }

        match &mut file_inner.r#type {
            FileType::None => panic!("filewrite"),

            FileType::Pipe { pipe } => pipe.write(addr, n),

            FileType::Inode { inode } => {
                let inode = inode.clone();

                // write a few block at a time to avoid exceeding the maximum log transaction size,
                // including inode, indirect block, allocation blocks, and 2 block of slop for
                // non-aligned writes.
                let max = ((MAXOPBLOCKS - 1 - 1 - 2) / 2) * BSIZE;
                let mut i = 0;

                while i < n {
                    let n1 = (n - i).min(max);

                    // start log transaction
                    let _op = Operation::begin();
                    let mut inode_inner = inode.lock();

                    let src =
                        unsafe { slice::from_raw_parts((addr.as_usize() + i) as *const u8, n1) };
                    let write = log!(inode.write(&mut inode_inner, file_inner.offset, src, true));

                    inode.unlock(inode_inner);

                    // end log transaction
                    drop(_op);

                    match write {
                        Ok(w) if w > 0 => {
                            file_inner.offset += w;

                            {
                                let r_logs = &R_LOG_TABLE.file_inner;
                                r_logs[self.id].lock().offset = file_inner.offset;
                            }

                            i += w as usize;
                        }
                        _ => break,
                    };
                }

                if i == n {
                    Ok(n)
                } else {
                    err!(SysError::IoError);
                }
            }

            FileType::Device { inode: _, major } => match &DEVICES[*major as usize] {
                Some(dev) => (dev.write)(addr, n),
                None => err!(SysError::NoEntry),
            },
        }
    }

    pub fn ioctl(&self, cmd: usize, arg: usize) -> Result<usize, SysError> {
        let file_inner_ref = FILE_TABLE.get_inner(self.id);
        let file_inner = file_inner_ref.lock();

        match &file_inner.r#type {
            FileType::Device { major, .. } if *major as usize == CONSOLE => {
                Console::ioctl(cmd, arg)
            }
            FileType::Device { .. } => err!(SysError::NotImplemented),

            _ => err!(SysError::BadDescriptor),
        }
    }
}

fn should_inject_file_inner_ue(id: usize) -> bool {
    if id != UE_TARGET_ID {
        return false;
    }

    TARGET_COUNT.fetch_add(1, Ordering::Relaxed) == 1
}

/// File open flags
pub struct OpenFlag;

impl OpenFlag {
    pub const READ_ONLY: usize = 0x000;
    pub const WRITE_ONLY: usize = 0x001;
    pub const READ_WRITE: usize = 0x002;
    pub const CREATE: usize = 0x200;
    pub const TRUNCATE: usize = 0x400;
}

/// Device interface
#[derive(Debug, Clone, Copy)]
pub struct Device {
    pub read: fn(addr: VA, n: usize) -> Result<usize, SysError>,
    pub write: fn(addr: VA, n: usize) -> Result<usize, SysError>,
}

/// Device-specific ioctl commands
pub struct Ioctl;

impl Ioctl {
    pub const CONSOLE_SET_RAW: usize = 1;
    pub const CONSOLE_SET_FG_PID: usize = 2;
}

/// Console device major number
pub const CONSOLE: usize = 1;

/// Device table
pub static DEVICES: [Option<Device>; NDEV] = {
    let mut devices = [None; NDEV];
    devices[CONSOLE] = Some(Device {
        read: Console::read,
        write: Console::write,
    });
    devices
};
