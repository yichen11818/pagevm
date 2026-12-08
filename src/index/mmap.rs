//! Minimal zero-dependency read-only memory mapping for `.pvm` segment files.
//!
//! Uses OS virtual memory (`MapViewOfFile` on Windows, `mmap(PROT_READ, MAP_PRIVATE)` on 64-bit
//! Unix) so multi-gigabyte `FmIndex` segments stay demand-paged inside the OS page cache with
//! zero heap copy.
//!
//! # Safety invariant
//! Like SQLite/LMDB/memmap2, concurrent external truncation or in-place mutation of an actively
//! mapped `.pvm` file by another process violates Rust slice immutability. PageVM itself treats
//! `.pvm` segments as strictly immutable once renamed into place from `.tmp`, and drops old
//! `Segment` mappings before calling `fs::remove_file` during `compact()`.

use std::fmt;
use std::fs::File;
use std::io;
use std::mem::{align_of, size_of};
use std::path::Path;
use std::ptr;
use std::sync::Arc;

use crate::error::{PageVmError, Result};

/// Read-only OS-mapped byte region released automatically on drop.
pub struct MmapRegion {
    ptr: *const u8,
    len: usize,
    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    _owned: Box<[u8]>,
}

// SAFETY: The mapped region is strictly read-only (`PAGE_READONLY` / `PROT_READ | MAP_PRIVATE`)
// and remains valid until the final `Arc<MmapRegion>` drops and unmaps it.
unsafe impl Send for MmapRegion {}
unsafe impl Sync for MmapRegion {}

impl fmt::Debug for MmapRegion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MmapRegion")
            .field("len", &self.len)
            .finish()
    }
}

impl MmapRegion {
    /// Open and read-only memory-map `path`.
    pub fn open(path: &Path) -> io::Result<Arc<Self>> {
        let file = File::open(path)?;
        Self::from_file(&file)
    }

    /// Read-only memory-map an open `File`.
    pub fn from_file(file: &File) -> io::Result<Arc<Self>> {
        let file_len = file.metadata()?.len();
        let len = usize::try_from(file_len).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "file too large to map into address space",
            )
        })?;
        if len == 0 {
            return Ok(Arc::new(Self {
                ptr: ptr::NonNull::<u8>::dangling().as_ptr(),
                len: 0,
                #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
                _owned: Box::new([]),
            }));
        }
        Self::map_non_empty(file, len)
    }

    #[cfg(windows)]
    fn map_non_empty(file: &File, len: usize) -> io::Result<Arc<Self>> {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;

        const PAGE_READONLY: u32 = 0x02;
        const FILE_MAP_READ: u32 = 0x04;

        #[link(name = "kernel32")]
        extern "system" {
            fn CreateFileMappingW(
                hfile: *mut c_void,
                lpattributes: *mut c_void,
                flprotect: u32,
                dwmaxhigh: u32,
                dwmaxlow: u32,
                lpname: *const u16,
            ) -> *mut c_void;
            fn MapViewOfFile(
                hmapping: *mut c_void,
                dwdesiredaccess: u32,
                dwoffsethigh: u32,
                dwoffsetlow: u32,
                dwnumberofbytestomap: usize,
            ) -> *mut c_void;
            fn CloseHandle(hobject: *mut c_void) -> i32;
        }

        let handle = file.as_raw_handle();
        // SAFETY: `handle` is a valid open file handle for the duration of this call.
        let mapping = unsafe {
            CreateFileMappingW(handle, ptr::null_mut(), PAGE_READONLY, 0, 0, ptr::null())
        };
        if mapping.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `mapping` is a valid read-only file mapping handle with non-zero length.
        let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, len) };
        let map_err = if view.is_null() {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // Per Win32 documentation, closing the mapping handle after MapViewOfFile keeps the
        // mapped view valid until UnmapViewOfFile is called on drop.
        unsafe {
            CloseHandle(mapping);
        }
        if let Some(err) = map_err {
            return Err(err);
        }
        Ok(Arc::new(Self {
            ptr: view as *const u8,
            len,
        }))
    }

    #[cfg(all(unix, target_pointer_width = "64"))]
    fn map_non_empty(file: &File, len: usize) -> io::Result<Arc<Self>> {
        use std::ffi::c_void;
        use std::os::unix::io::AsRawFd;

        const PROT_READ: i32 = 0x1;
        const MAP_PRIVATE: i32 = 0x2;
        let map_failed = (!0usize) as *mut c_void;

        extern "C" {
            fn mmap(
                addr: *mut c_void,
                length: usize,
                prot: i32,
                flags: i32,
                fd: i32,
                offset: i64,
            ) -> *mut c_void;
        }

        let fd = file.as_raw_fd();
        // SAFETY: `fd` is a valid open descriptor, `len > 0`, `PROT_READ | MAP_PRIVATE`.
        let ptr = unsafe { mmap(ptr::null_mut(), len, PROT_READ, MAP_PRIVATE, fd, 0) };
        if ptr == map_failed {
            return Err(io::Error::last_os_error());
        }
        Ok(Arc::new(Self {
            ptr: ptr as *const u8,
            len,
        }))
    }

    #[cfg(not(any(windows, all(unix, target_pointer_width = "64"))))]
    fn map_non_empty(file: &File, len: usize) -> io::Result<Arc<Self>> {
        use std::io::Read;
        let mut buf = Vec::with_capacity(len);
        let mut f = file.try_clone()?;
        f.read_to_end(&mut buf)?;
        let owned = buf.into_boxed_slice();
        let ptr = owned.as_ptr();
        let actual_len = owned.len();
        Ok(Arc::new(Self {
            ptr,
            len: actual_len,
            _owned: owned,
        }))
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `[self.ptr, self.ptr + self.len)` is valid read-only memory for `&self`.
            unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
        }
    }

    #[inline]
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr
    }
}

impl Drop for MmapRegion {
    fn drop(&mut self) {
        if self.len == 0 {
            return;
        }
        #[cfg(windows)]
        {
            use std::ffi::c_void;
            #[link(name = "kernel32")]
            extern "system" {
                fn UnmapViewOfFile(lpbaseaddress: *const c_void) -> i32;
            }
            // SAFETY: `self.ptr` was returned by `MapViewOfFile` and is unmapped exactly once.
            unsafe {
                UnmapViewOfFile(self.ptr as *const c_void);
            }
        }
        #[cfg(all(unix, target_pointer_width = "64"))]
        {
            use std::ffi::c_void;
            extern "C" {
                fn munmap(addr: *mut c_void, length: usize) -> i32;
            }
            // SAFETY: `(self.ptr, self.len)` was returned by `mmap` and is unmapped exactly once.
            unsafe {
                munmap(self.ptr as *mut c_void, self.len);
            }
        }
    }
}

enum Backing<T: Copy + 'static> {
    Empty,
    Owned(Box<[T]>),
    Mapped(Arc<MmapRegion>),
}

/// Branchless read-only aligned buffer backed by either a heap `Box<[T]>` or a shared `MmapRegion`.
/// Storing `(ptr, len)` directly eliminates any enum tag branch on the hot `as_slice()` path,
/// and `Box<[T]>` guarantees the heap pointer stays stable across moves while shedding `capacity`.
pub(crate) struct AlignedBuf<T: Copy + 'static> {
    ptr: *const T,
    len: usize,
    backing: Backing<T>,
}

// SAFETY: Both `Owned(Box<[T]>)` and `Mapped(Arc<MmapRegion>)` are immutable and stay valid
// for the entire lifetime of `AlignedBuf<T>`.
unsafe impl<T: Copy + Sync + 'static> Send for AlignedBuf<T> {}
unsafe impl<T: Copy + Sync + 'static> Sync for AlignedBuf<T> {}

impl<T: Copy + fmt::Debug + 'static> fmt::Debug for AlignedBuf<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.backing {
            Backing::Empty => "Empty",
            Backing::Owned(_) => "Owned",
            Backing::Mapped(_) => "Mapped",
        };
        f.debug_struct("AlignedBuf")
            .field("kind", &kind)
            .field("len", &self.len)
            .finish()
    }
}

impl<T: Copy + 'static> Clone for AlignedBuf<T> {
    fn clone(&self) -> Self {
        match &self.backing {
            Backing::Empty => Self::empty(),
            Backing::Owned(b) => Self::from_boxed(b.clone()),
            Backing::Mapped(region) => Self {
                ptr: self.ptr,
                len: self.len,
                backing: Backing::Mapped(Arc::clone(region)),
            },
        }
    }
}

impl<T: Copy + 'static> AlignedBuf<T> {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            ptr: ptr::NonNull::<T>::dangling().as_ptr(),
            len: 0,
            backing: Backing::Empty,
        }
    }

    #[inline]
    fn from_boxed(b: Box<[T]>) -> Self {
        if b.is_empty() {
            return Self::empty();
        }
        let ptr = b.as_ptr();
        let len = b.len();
        Self {
            ptr,
            len,
            backing: Backing::Owned(b),
        }
    }

    #[inline]
    pub(crate) fn from_vec(v: Vec<T>) -> Self {
        if v.is_empty() {
            Self::empty()
        } else {
            Self::from_boxed(v.into_boxed_slice())
        }
    }

    /// Borrow `count` contiguous `T` elements starting at byte `offset` inside `region`.
    /// Returns `Ok(None)` if the pointer is not properly aligned for `T` (so callers can fall back
    /// cleanly to unaligned little-endian copy for legacy `PVM1` v3 files) or `Err` on bounds overflow.
    ///
    /// # Safety
    /// Every bit pattern within `region[offset .. offset + count * size_of::<T>()]` must be a
    /// valid little-endian representation of `T` with no padding invariants (`u64`, `#[repr(C)]`
    /// plain-old-data structs).
    #[cfg(target_endian = "little")]
    pub(crate) unsafe fn try_from_mmap(
        region: &Arc<MmapRegion>,
        offset: usize,
        count: usize,
    ) -> Result<Option<Self>> {
        if count == 0 {
            return Ok(Some(Self::empty()));
        }
        let byte_len = count
            .checked_mul(size_of::<T>())
            .ok_or_else(|| PageVmError::Format("mmap slice byte length overflow".into()))?;
        let end = offset
            .checked_add(byte_len)
            .ok_or_else(|| PageVmError::Format("mmap slice offset overflow".into()))?;
        if end > region.len() {
            return Err(PageVmError::Format("truncated mmap .pvm payload".into()));
        }
        let raw = region.as_ptr().add(offset);
        if (raw as usize) & (align_of::<T>() - 1) != 0 {
            return Ok(None);
        }
        Ok(Some(Self {
            ptr: raw as *const T,
            len: count,
            backing: Backing::Mapped(Arc::clone(region)),
        }))
    }

    #[inline(always)]
    pub(crate) fn as_slice(&self) -> &[T] {
        // SAFETY: `self.ptr` is always non-null and aligned (dangling when `self.len == 0`),
        // and points to `self.len` immutable `T` elements kept alive by `self.backing`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    #[inline(always)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn is_mapped(&self) -> bool {
        matches!(self.backing, Backing::Mapped(_))
    }
}

/// Round `offset` up to the next multiple of `8`.
#[inline]
pub(crate) fn align_up_8(offset: usize) -> usize {
    (offset + 7) & !7
}
