#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![deny(
    future_incompatible,
    nonstandard_style,
    trivial_casts,
    trivial_numeric_casts,
    unused_qualifications,
    clippy::unwrap_used,
    clippy::expect_used
)]

extern crate alloc;

use alloc::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use alloc::borrow::{Cow, ToOwned};
use alloc::string::String;
use core::borrow::Borrow;
use core::error::Error;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::num::NonZeroUsize;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering, fence};
use core::{fmt, slice, str};
#[cfg(feature = "serde")]
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
#[cfg(feature = "std")] // TODO: remove if alloc_io gets stabilized
use std::io;
#[cfg(feature = "std")]
use std::process::abort;

const MAX_REF_COUNTER: usize = isize::MAX as usize;
const OWNED_FLAG: usize = 1 << (usize::BITS - 1);
const INLINE_TAG: usize = OWNED_FLAG | (OWNED_FLAG >> 1);
const MAX_HEAP_LEN: usize = (OWNED_FLAG >> 1) - 1;
const INLINE_CAPACITY: usize = 2 * size_of::<usize>() - 1;
const TAG_SHIFT: u32 = usize::BITS - 8;
const INLINE_OFFSET: usize = cfg!(target_endian = "big") as usize;
// The byte-aligned allocation stores the capacity across the bytes before and after the counter.
// AtomicUsize's alignment equals its size, so the padding fits within the capacity bytes.
const HEADER_SPACE: usize = size_of::<AtomicUsize>() + size_of::<usize>();

/// An [`OxStr`] containing inline, reference-counted or static string data.
///
/// See [`OxStr`] for implementation details.
///
/// ```
/// use oxstr::OxString;
///
/// let value = OxString::new("hello");
/// assert_eq!(value.as_str(), "hello");
/// ```
pub type OxString = OxStr<'static>;

/// Creates an [`OxString`] using the same syntax as [`format!`](alloc::format!).
///
/// Supports positional and named arguments, captured variables, and all standard
/// formatting traits and options. Works with or without the `std` feature.
///
/// Panics if a formatting trait implementation returns an error.
///
/// ```
/// use oxstr::{OxString, oxformat};
///
/// let name = "world";
/// assert_eq!(oxformat!("Hello, world!"), "Hello, world!");
/// assert_eq!(oxformat!("Hello, {name}! {}", 42), "Hello, world! 42");
/// assert_eq!(oxformat!("{value:04x}", value = 42), "002a");
/// ```
#[macro_export]
macro_rules! oxformat {
    ($($arg:tt)*) => {{
        $crate::__oxformat(::core::format_args!($($arg)*))
    }};
}

#[doc(hidden)]
#[inline]
#[track_caller]
pub fn __oxformat(args: fmt::Arguments<'_>) -> OxString {
    if let Some(value) = args.as_str() {
        value.into()
    } else {
        alloc::fmt::format(args).into()
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
union Data {
    ptr: NonNull<u8>,
    inline: [u8; size_of::<usize>()],
}

/// A compact string type that can be either borrowed, inlined or reference-counted owned data.
///
/// `OxStr` is conceptually a fusion of [`Arc<str>`](alloc::sync::Arc) and [`Cow<'a, str>`](alloc::borrow::Cow):
/// it allows storing a string slice ([`&str`](core::str))
/// or a reference-counted fixed-sized string ([`Arc<str>`](alloc::sync::Arc)), enabling cheap clones of owned data.
/// It also stores strings of 15 bytes or fewer inline, avoiding all allocations.
///
/// When owned, cloning is cheap and increments an atomic reference count.
///
/// Conversion from [`String`] only reallocates if the buffer is not large enough
/// to store the reference counter and the capacity.
/// Conversion to [`String`] reuses the buffer when it is uniquely owned.
///
/// ```
/// use oxstr::OxStr;
///
/// let borrowed = OxStr::new("a longer borrowed string");
/// let owned = OxStr::new_owned("a longer borrowed string");
///
/// assert_eq!(borrowed.as_str(), "a longer borrowed string");
/// assert_eq!(owned.as_str(), "a longer borrowed string");
/// ```
// Keep the most significant metadata byte at the outer edge so the other
// bytes form one contiguous inline buffer. The metadata is always nonzero:
// 0... is a long borrowed length, 10... a heap length, 1100LLLL an inline tag.
#[repr(C)]
pub struct OxStr<'a> {
    #[cfg(target_endian = "little")]
    data: Data,
    meta: NonZeroUsize,
    #[cfg(target_endian = "big")]
    data: Data,
    _marker: PhantomData<&'a ()>,
}

impl<'a> OxStr<'a> {
    /// Copies short strings inline and borrows longer strings from `value`.
    ///
    /// This does not allocate and keeps the lifetime of `value`.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::new("abc");
    /// assert_eq!(value.as_str(), "abc");
    /// ```
    #[inline]
    pub const fn new(value: &'a str) -> Self {
        if value.len() <= INLINE_CAPACITY {
            // Specialize each copy size so the compiler can replace memcpy
            // with fixed-width loads and stores, even for runtime inputs.
            macro_rules! copy_inline {
                ($($len:literal),*) => {
                    match value.len() {
                        // SAFETY: the matched length is exact and fits inline.
                        $($len => unsafe { Self::inline(&[value], $len) },)*
                        _ => unreachable!(),
                    }
                };
            }
            return copy_inline!(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        }
        Self {
            // SAFETY: longer slices have nonzero length and a non-null pointer.
            meta: unsafe { NonZeroUsize::new_unchecked(value.len()) },
            data: Data {
                ptr: unsafe { NonNull::new_unchecked(value.as_ptr().cast_mut()) },
            },
            _marker: PhantomData,
        }
    }

    // SAFETY: values must contain exactly len bytes, with len <= INLINE_CAPACITY.
    #[inline]
    const unsafe fn inline(values: &[&str], len: usize) -> Self {
        let mut result = Self {
            // SAFETY: the tag sets the top two bits even for the empty string.
            meta: unsafe { NonZeroUsize::new_unchecked(INLINE_TAG | (len << TAG_SHIFT)) },
            data: Data {
                inline: [0; size_of::<usize>()],
            },
            _marker: PhantomData,
        };
        // SAFETY: repr(C) places the two words adjacent without padding.
        // Copying at most INLINE_CAPACITY bytes skips the tag on either endian.
        unsafe {
            copy_slices((&raw mut result).cast::<u8>().add(INLINE_OFFSET), values);
        }
        result
    }

    // SAFETY: data must point to an initialized OxStr allocation of this length.
    #[inline]
    unsafe fn heap(data: NonNull<u8>, len: usize) -> Self {
        debug_assert!((INLINE_CAPACITY + 1..=MAX_HEAP_LEN).contains(&len));
        Self {
            // SAFETY: the ownership bit is set.
            meta: unsafe { NonZeroUsize::new_unchecked(len | OWNED_FLAG) },
            data: Data { ptr: data },
            _marker: PhantomData,
        }
    }

    /// Creates an owned `OxStr` by copying `value`.
    ///
    /// Panics if allocation fails. Use [`try_new_owned`](Self::try_new_owned) for a fallible variant.
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::new_owned("abc");
    /// assert_eq!(value.as_str(), "abc");
    /// ```
    #[inline]
    #[track_caller]
    pub fn new_owned(value: &str) -> Self {
        Self::try_new_owned(value).unwrap_or_else(|e| e.unwrap())
    }

    /// Creates an owned `OxStr` by copying `value`.
    ///
    /// Returns an error if allocation fails or if the final length exceeds the internal
    /// representable size.
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::try_new_owned("abc").unwrap();
    /// assert_eq!(value.as_str(), "abc");
    /// ```
    #[inline]
    pub fn try_new_owned(value: &str) -> Result<Self, ReserveError> {
        Self::try_concat([value])
    }

    /// Concatenates all `values` into a new owned `OxStr` without intermediate allocations.
    ///
    /// Panics if allocation fails. Use [`try_concat`](Self::try_concat) for a fallible variant.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::concat(["ab", "cd", "ef"]);
    /// assert_eq!(value.as_str(), "abcdef");
    /// ```
    #[inline]
    #[track_caller]
    pub fn concat<'b>(values: impl AsRef<[&'b str]>) -> Self {
        Self::try_concat(values).unwrap_or_else(|e| e.unwrap())
    }

    /// Concatenates all `values` into a new owned `OxStr` without intermediate allocations.
    ///
    /// Returns an error if allocation fails or if the final length exceeds the internal
    /// representable size.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::try_concat(&["ab", "cd", "ef"]).unwrap();
    /// assert_eq!(value.as_str(), "abcdef");
    /// ```
    #[inline]
    pub fn try_concat<'b>(values: impl AsRef<[&'b str]>) -> Result<Self, ReserveError> {
        let values = values.as_ref();
        let len = values
            .iter()
            .try_fold(0usize, |len, value| len.checked_add(value.len()))
            .ok_or(ReserveError::CapacityOverflow)?;
        if len <= INLINE_CAPACITY {
            // SAFETY: len is the checked sum of the slice lengths.
            return Ok(unsafe { Self::inline(values, len) });
        }
        if len > MAX_HEAP_LEN {
            return Err(ReserveError::CapacityOverflow);
        }
        let capacity = len + HEADER_SPACE;
        let layout = Layout::array::<u8>(capacity).map_err(|_| ReserveError::CapacityOverflow)?;

        // SAFETY: the fresh allocation fits the checked sum of the slices plus HEADER_SPACE.
        unsafe {
            let data = NonNull::new(alloc(layout)).ok_or(ReserveError::AllocError {
                layout,
                non_exhaustive: (),
            })?;
            initialize_counter_and_capacity(data, len, capacity);
            copy_slices(data.as_ptr(), values);
            Ok(Self::heap(data, len))
        }
    }

    /// Converts to an owned [`OxStr<'static>`](Self), taking the type ownership.
    ///
    /// If `self` is already owned, this is a no-op.
    /// If `self` is borrowed, data is copied into a new allocation.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let borrowed = OxStr::new("a longer borrowed string");
    /// let owned = borrowed.into_owned();
    /// assert_eq!(owned.as_str(), "a longer borrowed string");
    /// ```
    #[inline]
    pub fn into_owned(self) -> OxStr<'static> {
        if self.is_owned() {
            let this = ManuallyDrop::new(self);
            OxStr {
                meta: this.meta,
                data: this.data,
                _marker: PhantomData,
            }
        } else {
            OxStr::new_owned(self.as_str())
        }
    }

    /// Converts to an owned [`OxStr<'static>`](Self).
    ///
    /// Inline strings are copied. Heap strings share their allocation.
    /// If `self` is borrowed, data is copied into a new allocation.
    ///
    /// Use [`into_owned`](Self::into_owned) if you already have ownership of the string.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let borrowed = OxStr::new("a longer borrowed string");
    /// let owned = borrowed.to_owned();
    /// assert_eq!(owned.as_str(), "a longer borrowed string");
    /// ```
    #[inline]
    pub fn to_owned(&self) -> OxStr<'static> {
        self.clone().into_owned()
    }

    /// Returns the inner string as a slice.
    #[inline]
    pub const fn as_str(&self) -> &str {
        // SAFETY: inline bytes start beside the tag or at the start of self.
        // Both pointer variants reference valid UTF-8 for the lifetime of self.
        unsafe {
            let (ptr, len) = if self.is_inline() {
                (
                    (&raw const *self).cast::<u8>().add(INLINE_OFFSET),
                    self.inline_len(),
                )
            } else {
                (self.data.ptr.as_ptr().cast_const(), self.pointer_len())
            };
            str::from_utf8_unchecked(slice::from_raw_parts(ptr, len))
        }
    }

    /// The string length in bytes
    #[inline]
    pub const fn len(&self) -> usize {
        if self.is_inline() {
            self.inline_len()
        } else {
            self.pointer_len()
        }
    }

    #[inline]
    const fn pointer_len(&self) -> usize {
        self.meta.get() & !OWNED_FLAG
    }

    // Encourage a branch so pointer-backed strings skip inline length decoding.
    #[cold]
    #[inline]
    const fn inline_len(&self) -> usize {
        (self.meta.get() >> TAG_SHIFT) & 0xf
    }

    /// If the string is empty
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.meta.get() >> TAG_SHIFT == INLINE_TAG >> TAG_SHIFT
    }

    /// Returns a mutable view of the string contents if this value is owned and uniquely held.
    ///
    /// Returns `None` for borrowed values and for shared owned values (refcount > 1).
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let mut short = OxStr::new("abc");
    /// assert_eq!(short.get_mut().as_deref(), Some("abc"));
    ///
    /// let mut borrowed = OxStr::new("a longer borrowed string");
    /// assert_eq!(borrowed.get_mut(), None);
    ///
    /// let mut owned = borrowed.into_owned();
    /// let shared = owned.clone();
    /// assert_eq!(owned.get_mut(), None);
    /// drop(shared);
    /// assert_eq!(owned.get_mut().as_deref(), Some("a longer borrowed string"));
    /// ```
    #[inline]
    pub fn get_mut(&mut self) -> Option<&mut str> {
        // SAFETY: inline bytes and uniquely held heap buffers are exclusive to self.
        self.is_owned_and_unique()
            .then(|| unsafe { self.owned_str_mut() })
    }

    /// Ensures unique ownership and returns a mutable view of the string contents.
    ///
    /// If `self` is borrowed or shared, this performs a clone of the string data first
    /// (copy-on-write). If already uniquely owned, no allocation is performed.
    ///
    /// ```
    /// use oxstr::OxStr;
    ///
    /// let value = OxStr::new("abc");
    /// let mut copy = value.clone();
    /// copy.make_mut().make_ascii_uppercase();
    ///
    /// assert_eq!(value.as_str(), "abc");
    /// assert_eq!(copy.as_str(), "ABC");
    /// ```
    #[inline]
    pub fn make_mut(&mut self) -> &mut str {
        if !self.is_owned_and_unique() {
            *self = Self::new_owned(self.as_str());
        }
        // SAFETY: We made sure self is an owned string with a single reference
        unsafe { self.owned_str_mut() }
    }

    #[inline]
    const fn is_owned(&self) -> bool {
        self.meta.get() & OWNED_FLAG != 0
    }

    #[inline]
    const fn is_inline(&self) -> bool {
        self.meta.get() >= INLINE_TAG
    }

    #[inline]
    const fn is_heap(&self) -> bool {
        self.meta.get() & INLINE_TAG == OWNED_FLAG
    }

    #[inline]
    fn is_owned_and_unique(&mut self) -> bool {
        self.is_inline() || self.is_unique_heap()
    }

    #[inline]
    fn is_unique_heap(&mut self) -> bool {
        // SAFETY: only heap strings have a refcount.
        if self.is_heap() && unsafe { self.heap_counter().load(Ordering::Relaxed) == 1 } {
            // Synchronize with prior owners' releases before granting mutable access.
            fence(Ordering::Acquire);
            true
        } else {
            false
        }
    }

    #[inline]
    unsafe fn heap_counter(&self) -> &AtomicUsize {
        // SAFETY: the caller guarantees heap storage.
        // Heap buffers reserve HEADER_SPACE bytes after the string.
        // The u8 pointer can always be aligned with at most align_of::<AtomicUsize> padding bytes.
        unsafe {
            let ptr = self.data.ptr.add(self.pointer_len());
            ptr.add(ptr.align_offset(align_of::<AtomicUsize>()))
                .cast()
                .as_ref()
        }
    }

    #[inline]
    unsafe fn heap_capacity(&self) -> usize {
        let mut capacity = [0; size_of::<usize>()];
        // SAFETY: the caller guarantees heap storage.
        // Heap buffers reserve HEADER_SPACE bytes after the string, including size_of::<usize> spread
        // before and after the counter
        unsafe {
            let ptr = self.data.ptr.add(self.pointer_len());
            let counter_offset = ptr.align_offset(align_of::<AtomicUsize>());
            capacity[..counter_offset]
                .copy_from_slice(slice::from_raw_parts(ptr.as_ptr(), counter_offset));
            let ptr = ptr.add(counter_offset).add(size_of::<AtomicUsize>());
            capacity[counter_offset..].copy_from_slice(slice::from_raw_parts(
                ptr.as_ptr(),
                size_of::<usize>() - counter_offset,
            ));
        }
        usize::from_ne_bytes(capacity)
    }

    #[inline]
    const unsafe fn owned_str_mut(&mut self) -> &mut str {
        // SAFETY: the caller guarantees unique ownership. The mutable slice
        // excludes the tag, so modifying the bytes preserves the representation.
        let len = self.len();
        unsafe {
            let ptr = if self.is_inline() {
                (&raw mut *self).cast::<u8>().add(INLINE_OFFSET)
            } else {
                self.data.ptr.as_ptr()
            };
            str::from_utf8_unchecked_mut(slice::from_raw_parts_mut(ptr, len))
        }
    }

    #[inline]
    const unsafe fn borrowed_str(&self) -> &'a str {
        // SAFETY: the caller ensured the pointer references a borrowed string and 'a is the borrowed string lifetime
        unsafe {
            str::from_utf8_unchecked(
                NonNull::slice_from_raw_parts(self.data.ptr, self.meta.get()).as_ref(),
            )
        }
    }
}

// SAFETY: dst must have room for all slices and must not overlap any of them.
#[inline]
const unsafe fn copy_slices(mut dst: *mut u8, mut values: &[&str]) {
    while let Some((value, rest)) = values.split_first() {
        // SAFETY: each copy consumes the next value.len() bytes of the destination.
        unsafe {
            dst.copy_from_nonoverlapping(value.as_ptr(), value.len());
            dst = dst.add(value.len());
        }
        values = rest;
    }
}

#[inline]
unsafe fn initialize_counter_and_capacity(data: NonNull<u8>, len: usize, capacity: usize) {
    // SAFETY: the caller reserves HEADER_SPACE writable bytes after the string.
    // Split the capacity bytes around the aligned counter. Use raw copies because
    // the destination bytes may be uninitialized.
    unsafe {
        let ptr = data.as_ptr().add(len);
        let counter_offset = ptr.align_offset(align_of::<AtomicUsize>());
        let capacity = capacity.to_ne_bytes();
        let (before, after) = capacity.split_at(counter_offset);
        ptr.copy_from_nonoverlapping(before.as_ptr(), before.len());
        let counter = ptr.add(counter_offset).cast::<AtomicUsize>();
        counter.write(AtomicUsize::new(1));
        counter
            .add(1)
            .cast::<u8>()
            .copy_from_nonoverlapping(after.as_ptr(), after.len());
    }
}

// SAFETY: We are using atomic operations for reference conting and using uniqueness checks for mutable access
unsafe impl Send for OxStr<'_> {}
// SAFETY: We are using atomic operations for reference conting and using uniqueness checks for mutable access
unsafe impl Sync for OxStr<'_> {}

impl Drop for OxStr<'_> {
    #[inline]
    #[track_caller]
    fn drop(&mut self) {
        if self.is_heap() {
            // SAFETY: we just checked it's the heap variant, we can call heap_counter
            // and then after doing proper ordering checks taken from Arc we can deallocate
            // using the same layout as alloc
            unsafe {
                // Load and fence from Arc implementation
                if self.heap_counter().fetch_sub(1, Ordering::Release) != 1 {
                    return;
                }
                fence(Ordering::Acquire);
                // SAFETY: we have checked this is an owned buffer and use the same layout as allocation
                dealloc(
                    self.data.ptr.as_ptr(),
                    Layout::array::<u8>(self.heap_capacity()).unwrap_unchecked(),
                );
            }
        }
    }
}

impl Clone for OxStr<'_> {
    #[inline]
    fn clone(&self) -> Self {
        if self.is_heap() {
            // SAFETY: we just checked it's the heap variant, we can call heap_counter
            let count = unsafe {
                self.heap_counter().fetch_add(1, Ordering::Relaxed) // Arc is also using relaxed, I guess it's fine
            };

            // We guard against massive ref count in case of forgetting strings
            if count > MAX_REF_COUNTER {
                #[cfg(feature = "std")]
                abort();
                #[cfg(not(feature = "std"))]
                panic!("OxStr reference count overflow");
            }
        }
        Self {
            meta: self.meta,
            data: self.data,
            _marker: PhantomData,
        }
    }
}

impl Default for OxStr<'_> {
    #[inline]
    fn default() -> Self {
        Self::new("")
    }
}

impl AsRef<str> for OxStr<'_> {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Deref for OxStr<'_> {
    type Target = str;

    #[inline]
    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for OxStr<'_> {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl PartialEq for OxStr<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.as_str().eq(other)
    }
}

impl PartialEq<str> for OxStr<'_> {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_str().eq(other)
    }
}

impl PartialEq<&str> for OxStr<'_> {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_str().eq(*other)
    }
}

impl PartialEq<String> for OxStr<'_> {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_str().eq(other)
    }
}

impl PartialEq<Cow<'_, str>> for OxStr<'_> {
    #[inline]
    fn eq(&self, other: &Cow<'_, str>) -> bool {
        self.as_str().eq(other)
    }
}

impl PartialEq<OxStr<'_>> for str {
    #[inline]
    fn eq(&self, other: &OxStr<'_>) -> bool {
        self.eq(other.as_str())
    }
}

impl PartialEq<OxStr<'_>> for &str {
    #[inline]
    fn eq(&self, other: &OxStr<'_>) -> bool {
        (*self).eq(other.as_str())
    }
}

impl PartialEq<OxStr<'_>> for String {
    #[inline]
    fn eq(&self, other: &OxStr<'_>) -> bool {
        self.eq(other.as_str())
    }
}

impl PartialEq<OxStr<'_>> for Cow<'_, str> {
    #[inline]
    fn eq(&self, other: &OxStr<'_>) -> bool {
        self.eq(other.as_str())
    }
}

impl Eq for OxStr<'_> {}

impl PartialOrd for OxStr<'_> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for OxStr<'_> {
    #[inline]
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for OxStr<'_> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state)
    }
}

impl fmt::Debug for OxStr<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl fmt::Display for OxStr<'_> {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl<'a> From<&'a str> for OxStr<'a> {
    #[inline]
    fn from(value: &'a str) -> Self {
        Self::new(value)
    }
}

impl<'a> From<&'a OxStr<'a>> for &'a str {
    #[inline]
    fn from(value: &'a OxStr<'a>) -> Self {
        value.as_str()
    }
}

impl From<String> for OxStr<'_> {
    #[inline]
    fn from(value: String) -> Self {
        let len = value.len();
        if len <= INLINE_CAPACITY {
            return Self::new_owned(&value);
        }
        if len > MAX_HEAP_LEN {
            ReserveError::CapacityOverflow.unwrap();
        }
        let mut value = value.into_bytes();
        value.reserve_exact(HEADER_SPACE);
        // SAFETY: Vec pointers are non-null, and the buffer now has room for an
        // aligned header after the string bytes. The length remains unchanged.
        let data = unsafe {
            let data = NonNull::new_unchecked(value.as_mut_ptr());
            initialize_counter_and_capacity(data, len, value.capacity());
            data
        };
        let _value = ManuallyDrop::new(value); // Ensure we don't deallocate the Vec
        // SAFETY: the allocation and its header are initialized above.
        unsafe { Self::heap(data, len) }
    }
}

impl From<OxStr<'_>> for String {
    #[inline]
    fn from(mut value: OxStr<'_>) -> Self {
        if !value.is_unique_heap() {
            return value.as_str().to_owned();
        }
        let value = ManuallyDrop::new(value);
        // SAFETY: unique ownership transfers the entire allocation to String.
        // All buffers use byte alignment.
        unsafe {
            String::from_raw_parts(value.data.ptr.as_ptr(), value.len(), value.heap_capacity())
        }
    }
}

impl<'a> From<Cow<'a, str>> for OxStr<'a> {
    #[inline]
    fn from(value: Cow<'a, str>) -> Self {
        match value {
            Cow::Borrowed(value) => value.into(),
            Cow::Owned(value) => value.into(),
        }
    }
}

impl<'a> From<OxStr<'a>> for Cow<'a, str> {
    #[inline]
    fn from(value: OxStr<'a>) -> Self {
        if value.is_owned() {
            Cow::Owned(value.into())
        } else {
            // SAFETY: The borrowed string has lifetime 'a.
            unsafe { Cow::Borrowed(value.borrowed_str()) }
        }
    }
}

#[cfg(feature = "serde")]
impl Serialize for OxStr<'_> {
    #[inline]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_str().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for OxStr<'_> {
    #[inline]
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StrVisitor;

        impl de::Visitor<'_> for StrVisitor {
            type Value = OxStr<'static>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(OxStr::new_owned(v))
            }

            fn visit_bytes<E: de::Error>(self, v: &[u8]) -> Result<Self::Value, E> {
                let str = str::from_utf8(v)
                    .map_err(|_| de::Error::invalid_value(de::Unexpected::Bytes(v), &self))?;
                self.visit_str(str)
            }
        }

        deserializer.deserialize_str(StrVisitor)
    }
}

/// Error raised when an allocation fails
#[derive(PartialEq, Eq, Debug, Clone)]
pub enum ReserveError {
    /// Error due to the computed capacity exceeding the data structure maximum
    CapacityOverflow,
    /// The memory allocator returned an error
    AllocError {
        /// The layout of allocation request that failed
        layout: Layout,
        #[doc(hidden)]
        non_exhaustive: (),
    },
}

impl ReserveError {
    #[track_caller]
    fn unwrap(self) -> ! {
        match self {
            Self::CapacityOverflow => panic!("OxStr capacity overflow"),
            Self::AllocError { layout, .. } => handle_alloc_error(layout),
        }
    }
}

impl fmt::Display for ReserveError {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        f.write_str(match self {
            ReserveError::CapacityOverflow => {
                "memory allocation failed because the computed capacity exceeded the collection's maximum"
            }
            ReserveError::AllocError { .. } => "memory allocation failed because the memory allocator returned an error",
        })
    }
}

impl Error for ReserveError {}

#[cfg(feature = "std")]
impl From<ReserveError> for io::Error {
    #[inline]
    fn from(error: ReserveError) -> Self {
        io::Error::new(io::ErrorKind::OutOfMemory, error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_clone() {
        let str = OxStr::new_owned("a");
        let copy = str.clone();
        drop(str);
        assert_eq!(copy.as_str(), "a");
    }

    #[test]
    fn owned_ref_clone() {
        let str = OxStr::new_owned("a");
        let copy = str.to_owned();
        drop(str);
        assert_eq!(copy.as_str(), "a");
    }

    #[test]
    fn inline_boundaries() {
        static SHORT: OxStr<'static> = OxStr::new("a\0🦀");
        static SLICE: &str = SHORT.as_str();
        assert_eq!(SLICE, "a\0🦀");
        for len in 0..=INLINE_CAPACITY + 1 {
            let content = "a".repeat(len);
            let uppercase = content.to_ascii_uppercase();
            let mut input = String::with_capacity(128);
            input.push_str(&content);
            for value in [
                OxStr::new(&content),
                OxStr::new_owned(&content),
                OxStr::from(input),
                OxStr::concat([&content[..len / 2], "", &content[len / 2..]]),
            ] {
                assert_eq!(value.is_inline(), len <= INLINE_CAPACITY);
                assert_eq!(value.len(), len);
                assert_eq!(value.is_empty(), content.is_empty());
                let mut copy = value.clone();
                assert_eq!(copy.get_mut().is_some(), len <= INLINE_CAPACITY);
                copy.make_mut().make_ascii_uppercase();
                assert_eq!(copy.as_str(), uppercase);
                assert_eq!(value.as_str(), content);
                assert_eq!(String::from(value.into_owned()), content);
            }
        }
    }

    #[test]
    fn inline_utf8() {
        let prefix = "x".repeat(INLINE_CAPACITY - 4);
        let mut value = OxStr::concat([prefix.as_str(), "🦀"]);
        assert!(value.is_inline());
        value.make_mut().make_ascii_uppercase();
        assert_eq!(value.len(), INLINE_CAPACITY);
        assert_eq!(value.as_str(), prefix.to_ascii_uppercase() + "🦀");
        assert!(matches!(Cow::from(value), Cow::Owned(_)));
    }

    #[test]
    fn as_mut() {
        let content = "a long enough string";
        let mut borrowed = OxStr::new(content);
        assert_eq!(borrowed.get_mut(), None);
        assert!(matches!(Cow::from(borrowed), Cow::Borrowed(_)));
        let mut v = OxStr::new_owned(content);
        assert_eq!(v.get_mut().as_deref(), Some(content));
        assert_eq!(v.clone().get_mut(), None);
    }

    #[test]
    fn make_mut() {
        let slice = OxStr::new("a");
        let mut slice_clone = slice.clone();
        slice_clone.make_mut().make_ascii_uppercase();
        assert_eq!(slice.as_str(), "a");
        assert_eq!(slice_clone.as_str(), "A");

        let mut owned = OxStr::new_owned("a");
        owned.make_mut().make_ascii_uppercase();
        assert_eq!(owned.as_str(), "A");

        let mut owned_clone = owned.clone();
        owned_clone.make_mut().make_ascii_lowercase();
        assert_eq!(owned.as_str(), "A");
        assert_eq!(owned_clone.as_str(), "a");
    }

    #[test]
    fn size() {
        assert_eq!(
            size_of::<OxStr<'_>>(),
            size_of::<usize>() + size_of::<*const u8>()
        );
    }

    #[test]
    fn niche() {
        assert_eq!(size_of::<Option<OxStr<'_>>>(), size_of::<OxStr<'_>>());
    }

    #[test]
    fn default() {
        assert_eq!(OxStr::default(), "");
    }

    #[test]
    fn from_string() {
        assert_eq!(OxStr::from("".to_owned()).as_str(), "");
        assert_eq!(OxStr::from("a".to_owned()).as_str(), "a");
        assert_eq!(
            OxStr::from("a string that starts to get a bit long".to_owned()).as_str(),
            "a string that starts to get a bit long"
        );
        assert_eq!(OxStr::from(String::with_capacity(128)).as_str(), "");
    }

    #[test]
    fn from_string_reuses_spare_capacity() {
        for content in ["a long enough string", "héllo 🦀 héllo 🦀"] {
            for capacity in [0, 128] {
                let mut input = String::with_capacity(capacity);
                input.push_str(content);
                let ptr = input.as_ptr();
                let original_capacity = input.capacity();
                let input = OxStr::from(input);
                if capacity == 128 {
                    assert_eq!(input.as_str().as_ptr(), ptr);
                }
                let input2 = input.clone(); // We exercise the clone()
                assert_eq!(input, input2);
                assert_eq!(input2.as_str(), content);
                drop(input2);
                let output = String::from(input);
                assert_eq!(output, content);
                if capacity == 128 {
                    assert_eq!(output.as_ptr(), ptr);
                    assert_eq!(output.capacity(), original_capacity);
                }
            }
        }
    }

    #[test]
    fn owned_buffers_at_each_alignment() {
        for len in INLINE_CAPACITY + 1..=INLINE_CAPACITY + 2 * align_of::<AtomicUsize>() {
            let content = "a".repeat(len);
            let value = OxStr::new_owned(&content);
            let mut copy = value.clone();
            copy.make_mut().make_ascii_uppercase();
            assert_eq!(copy.as_str(), content.to_ascii_uppercase());
            assert_eq!(value.as_str(), content);

            let from_string = OxStr::from(content);
            assert_eq!(from_string, value);
        }
    }

    #[test]
    fn to_string() {
        let value = OxStr::new_owned("héllo 🦀");
        let output = String::from(value.clone());
        assert_eq!(output, "héllo 🦀");
        assert_eq!(String::from(value), "héllo 🦀");
    }

    #[test]
    fn to_owned() {
        assert_eq!(String::from(OxStr::new("")), String::new());
        assert_eq!(String::from(OxStr::new_owned("")), String::new());
        assert_eq!(String::from(OxStr::new("a")), "a".to_owned());
        assert_eq!(String::from(OxStr::new_owned("a")), "a".to_owned());
        assert_eq!(
            String::from(OxStr::new("a string that starts to get a bit long")),
            "a string that starts to get a bit long".to_owned()
        );
        assert_eq!(
            String::from(OxStr::new_owned("a string that starts to get a bit long")),
            "a string that starts to get a bit long".to_owned()
        );
    }

    #[test]
    fn from_str() {
        assert_eq!(OxStr::from("").as_str(), "");
        assert_eq!(OxStr::from("a").as_str(), "a");
        assert_eq!(
            OxStr::from("a string that starts to get a bit long").as_str(),
            "a string that starts to get a bit long"
        );
    }

    #[test]
    fn to_str() {
        assert_eq!(<&str>::from(&OxStr::new("")), "");
        assert_eq!(<&str>::from(&OxStr::new_owned("")), "");
        assert_eq!(<&str>::from(&OxStr::new("a")), "a");
        assert_eq!(<&str>::from(&OxStr::new_owned("a")), "a");
        assert_eq!(
            <&str>::from(&OxStr::new("a string that starts to get a bit long")),
            "a string that starts to get a bit long"
        );
        assert_eq!(
            <&str>::from(&OxStr::new_owned("a string that starts to get a bit long")),
            "a string that starts to get a bit long"
        );
    }

    #[test]
    fn from_str_cow() {
        assert_eq!(OxStr::from(Cow::Borrowed("")).as_str(), "");
        assert_eq!(OxStr::from(Cow::Owned(String::new())).as_str(), "");
        assert_eq!(OxStr::from(Cow::Borrowed("a")).as_str(), "a");
        assert_eq!(OxStr::from(Cow::Owned("a".to_owned())).as_str(), "a");
        assert_eq!(
            OxStr::from(Cow::Borrowed("a string that starts to get a bit long")).as_str(),
            "a string that starts to get a bit long"
        );
        assert_eq!(
            OxStr::from(Cow::Owned(
                "a string that starts to get a bit long".to_owned()
            ))
            .as_str(),
            "a string that starts to get a bit long"
        );
        assert_eq!(
            OxStr::from(Cow::Owned(String::with_capacity(128))).as_str(),
            ""
        );
    }

    #[test]
    fn to_str_cow() {
        assert_eq!(Cow::from(OxStr::new("")), String::new());
        assert_eq!(Cow::from(OxStr::new_owned("")), String::new());
        assert_eq!(Cow::from(OxStr::new("a")), "a".to_owned());
        assert_eq!(Cow::from(OxStr::new_owned("a")), "a".to_owned());
        assert_eq!(
            Cow::from(OxStr::new("a string that starts to get a bit long")),
            "a string that starts to get a bit long".to_owned()
        );
        assert_eq!(
            Cow::from(OxStr::new_owned("a string that starts to get a bit long")),
            "a string that starts to get a bit long".to_owned()
        );
    }
}
