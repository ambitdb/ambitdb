//! A column of fixed-size values that lives either in an ordinary `Vec` (while building a graph
//! from CSV) or inside a memory-mapped `.ambit` file (after opening one).
//!
//! Either way it reads as a plain slice, so the walk does not care where the data came from.
//! Opening a file therefore costs no parsing: the operating system pages in only the parts a
//! query touches.

use std::marker::PhantomData;
use std::mem::{align_of, size_of};
use std::ops::Deref;
use std::sync::Arc;

use memmap2::Mmap;

#[cfg(target_endian = "big")]
compile_error!("AmbitDB files are little-endian, and big-endian machines are not supported yet.");

/// Plain values that can be read straight from file bytes: any bit pattern is valid.
///
/// # Safety
/// Implement only for types with no padding and no invalid bit patterns.
pub unsafe trait Pod: Copy + Send + Sync + 'static {}
unsafe impl Pod for u8 {}
unsafe impl Pod for u16 {}
unsafe impl Pod for u32 {}
unsafe impl Pod for u64 {}
unsafe impl Pod for i32 {}

pub struct Col<T: Pod>(Inner<T>);

enum Inner<T: Pod> {
    Owned(Vec<T>),
    Mapped {
        map: Arc<Mmap>,
        offset: usize,
        len: usize,
        _t: PhantomData<T>,
    },
}

impl<T: Pod> Col<T> {
    /// A column of `len` values starting `offset` bytes into the mapped file.
    pub fn mapped(map: &Arc<Mmap>, offset: usize, len: usize) -> Result<Col<T>, String> {
        let bytes = len
            .checked_mul(size_of::<T>())
            .ok_or("section size overflows")?;
        let end = offset.checked_add(bytes).ok_or("section end overflows")?;
        if end > map.len() {
            return Err(format!(
                "section at byte {offset} runs past the end of the file"
            ));
        }
        if !(map.as_ptr() as usize + offset).is_multiple_of(align_of::<T>()) {
            return Err(format!("section at byte {offset} is not aligned"));
        }
        Ok(Col(Inner::Mapped {
            map: Arc::clone(map),
            offset,
            len,
            _t: PhantomData,
        }))
    }

    /// The raw bytes, for writing to a file.
    pub fn as_bytes(&self) -> &[u8] {
        let s: &[T] = self;
        // SAFETY: Pod values have no padding, so every byte is initialised.
        unsafe { std::slice::from_raw_parts(s.as_ptr() as *const u8, std::mem::size_of_val(s)) }
    }
}

impl<T: Pod> From<Vec<T>> for Col<T> {
    fn from(v: Vec<T>) -> Self {
        Col(Inner::Owned(v))
    }
}

impl<T: Pod> Default for Col<T> {
    fn default() -> Self {
        Col(Inner::Owned(Vec::new()))
    }
}

impl<T: Pod> Deref for Col<T> {
    type Target = [T];

    #[inline]
    fn deref(&self) -> &[T] {
        match &self.0 {
            Inner::Owned(v) => v,
            // SAFETY: `mapped` checked bounds and alignment, the map lives as long as `self`
            // (the Arc), and Pod means any bytes are valid values. The file must not be changed
            // by another program while it is open.
            Inner::Mapped {
                map, offset, len, ..
            } => unsafe { std::slice::from_raw_parts(map.as_ptr().add(*offset) as *const T, *len) },
        }
    }
}
