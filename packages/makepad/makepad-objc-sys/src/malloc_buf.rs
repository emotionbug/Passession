use std::ffi::c_void;
use std::marker::PhantomData;
use std::ops::Deref;
use std::slice;

struct MallocPtr(*mut c_void);
extern "C" {
    fn free(p: *mut c_void);
}

impl Drop for MallocPtr {
    fn drop(&mut self) {
        unsafe {
            free(self.0);
        }
    }
}

/// A type that represents a `malloc`'d chunk of memory.
pub struct MallocBuffer<T> {
    ptr: MallocPtr,
    len: usize,
    items: PhantomData<[T]>,
}

impl<T: Copy> MallocBuffer<T> {
    /// Constructs a new `MallocBuffer` for a `malloc`'d buffer
    /// with the given length at the given pointer.
    /// Returns `None` if the given pointer is null and the length is not 0.
    ///
    /// When this `MallocBuffer` drops, the buffer will be `free`'d.
    ///
    /// # Safety
    ///
    /// A non-null `ptr` must transfer ownership of a `free`-compatible allocation.
    /// For nonzero `len`, it must also satisfy `slice::from_raw_parts` for `len`
    /// initialized elements of `T` until this buffer is dropped.
    pub unsafe fn new(ptr: *mut T, len: usize) -> Option<MallocBuffer<T>> {
        if len > 0 && ptr.is_null() {
            None
        } else {
            Some(MallocBuffer {
                ptr: MallocPtr(ptr.cast()),
                len,
                items: PhantomData,
            })
        }
    }
}

impl<T> Deref for MallocBuffer<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        if self.len == 0 {
            return &[];
        }
        // A non-empty buffer was checked for null in new; its caller supplies valid Ts.
        unsafe { slice::from_raw_parts(self.ptr.0.cast(), self.len) }
    }
}

#[cfg(test)]
mod tests {
    use super::MallocBuffer;
    use std::{ffi::c_void, ptr};

    extern "C" {
        fn malloc(size: usize) -> *mut c_void;
    }

    #[test]
    fn test_null_buf() {
        let buf = unsafe { MallocBuffer::<u32>::new(ptr::null_mut(), 0).unwrap() };
        assert!(buf.is_empty());
        assert!(buf.as_ptr().is_aligned());
        assert!(unsafe { MallocBuffer::<u32>::new(ptr::null_mut(), 7) }.is_none());
    }

    #[test]
    fn test_buf() {
        let buf = unsafe {
            let ptr = malloc(std::mem::size_of::<[u32; 3]>()).cast::<u32>();
            assert!(!ptr.is_null());
            ptr.copy_from_nonoverlapping([1, 2, 3].as_ptr(), 3);
            MallocBuffer::new(ptr, 3).unwrap()
        };
        assert_eq!(&*buf, &[1, 2, 3]);
    }
}
