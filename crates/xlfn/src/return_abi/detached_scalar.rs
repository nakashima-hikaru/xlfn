//! Primitive and scalar-string worksheet returns with no DLL-owned cleanup.
//!
//! Excel reads a synchronous worksheet return before calling another outer
//! worksheet function on the same thread. Process-owned per-thread buffers
//! therefore require no `xlAutoFree12` callback and no `ReturnTracker`
//! obligation: physical unload cannot invalidate a late Excel read, and a
//! user-supplied Rust allocator does not own this ABI memory.
//!
//! Primitive scalars reuse one 32-byte root per thread. Scalar strings reuse a
//! single bounded counted UTF-16 buffer per thread (up to `EXCEL_STRING_LIMIT`
//! code units plus its length prefix) reclaimed on the next outer worksheet
//! entry, while nested reentrant calls spill to separate process-heap blocks
//! reclaimed together at the outer boundary.

use crate::error::InputError;
use crate::text::XlStr;
use crate::utf16::EXCEL_STRING_LIMIT;
use crate::{XllError, XllResult};
use std::alloc::Layout;
use std::cell::Cell;
use std::mem::{ManuallyDrop, MaybeUninit};
use std::ptr::NonNull;
use xlfn_sys::{XLOPER12, XLOPER12Value, XLTYPE_STR};

const INITIAL_STRING_CAPACITY: usize = 256;
const MAX_STRING_UNITS: usize = EXCEL_STRING_LIMIT + 1;

#[repr(C)]
pub(super) struct DetachedStringBlock {
    // Offset 0: Excel receives `*mut XLOPER12` pointing directly to this field.
    oper: XLOPER12,
    next: *mut DetachedStringBlock,
    // Total `u16` slots available in the tail (count unit + payload units).
    capacity: usize,
}

const _: () = assert!(std::mem::offset_of!(DetachedStringBlock, oper) == 0);

const STRING_BLOCK_ALIGN: usize = {
    let header_align = std::mem::align_of::<DetachedStringBlock>();
    let unit_align = std::mem::align_of::<u16>();
    if header_align >= unit_align {
        header_align
    } else {
        unit_align
    }
};

const STRING_TAIL_OFFSET: usize = {
    let size = std::mem::size_of::<DetachedStringBlock>();
    let align = std::mem::align_of::<u16>();
    let rem = size % align;
    if rem == 0 { size } else { size + (align - rem) }
};

const fn string_block_size(capacity: usize) -> usize {
    let raw = STRING_TAIL_OFFSET + capacity * std::mem::size_of::<u16>();
    let mask = STRING_BLOCK_ALIGN - 1;
    (raw + mask) & !mask
}

// Compile-time proof that every valid Excel counted string (1..=32_768 u16
// units) produces a valid allocation layout without overflow on this target.
const _: () = {
    assert!(STRING_BLOCK_ALIGN.is_power_of_two());
    let max_size = string_block_size(MAX_STRING_UNITS);
    assert!(Layout::from_size_align(max_size, STRING_BLOCK_ALIGN).is_ok());
};

#[cfg(not(target_os = "windows"))]
#[inline]
fn string_block_layout(capacity: usize) -> Layout {
    debug_assert!(capacity <= MAX_STRING_UNITS);
    let size = string_block_size(capacity);
    // SAFETY: `STRING_BLOCK_ALIGN` is a power of two and `size <= max_size`,
    // where `Layout::from_size_align(max_size, STRING_BLOCK_ALIGN)` is proven
    // valid at compile time above; `size` is already aligned.
    unsafe { Layout::from_size_align_unchecked(size, STRING_BLOCK_ALIGN) }
}

#[inline]
fn grow_string_capacity(needed_units: usize) -> usize {
    debug_assert!(needed_units <= MAX_STRING_UNITS);
    needed_units
        .max(INITIAL_STRING_CAPACITY)
        .next_power_of_two()
        .min(MAX_STRING_UNITS)
}

#[inline]
#[allow(
    clippy::cast_ptr_alignment,
    reason = "DetachedStringBlock alignment >= align_of::<u16>() and STRING_TAIL_OFFSET is aligned to u16"
)]
fn tail_pointer(block: NonNull<DetachedStringBlock>) -> *mut u16 {
    // Derive from the block allocation rather than a field reference so the
    // pointer retains provenance over the entire flexible UTF-16 tail.
    block
        .as_ptr()
        .cast::<u8>()
        .wrapping_add(STRING_TAIL_OFFSET)
        .cast::<u16>()
}

#[inline]
unsafe fn write_next(block: *mut DetachedStringBlock, next: *mut DetachedStringBlock) {
    // SAFETY: caller owns `block` exclusively; project only the `next` field.
    let slot = unsafe { &raw mut (*block).next };
    // SAFETY: `slot` points to the exclusively owned `next` field.
    unsafe { slot.write(next) };
}

#[inline]
unsafe fn read_capacity(block: *mut DetachedStringBlock) -> usize {
    // SAFETY: caller holds exclusive access to the initialized `DetachedStringBlock`.
    unsafe { (*block).capacity }
}

/// Packed hot-path TLS state for synchronous worksheet execution.
///
/// Keeping nesting depth, FP12/string epoch heads, scalar root, and warm string
/// cache in one `!needs_drop` TLS slot collapses four independent TLS lookups
/// into one and guarantees no TLS destructor can run after physical unload.
#[repr(C)]
pub(super) struct SyncThreadState {
    pub(super) depth: Cell<usize>,
    pub(super) fp12_head: Cell<*mut super::numeric::NumericBlock>,
    pub(super) string_head: Cell<*mut DetachedStringBlock>,
    pub(super) scalar_root: Cell<*mut XLOPER12>,
    pub(super) idle_string: Cell<*mut DetachedStringBlock>,
}

impl SyncThreadState {
    const fn new() -> Self {
        Self {
            depth: Cell::new(0),
            fp12_head: Cell::new(std::ptr::null_mut()),
            string_head: Cell::new(std::ptr::null_mut()),
            scalar_root: Cell::new(std::ptr::null_mut()),
            idle_string: Cell::new(std::ptr::null_mut()),
        }
    }
}

thread_local! {
    // Only raw pointers and counters live in TLS. Pointees survive thread exit
    // and physical module unload; no TLS destructor can enter unloaded code.
    pub(super) static SYNC_THREAD: SyncThreadState = const { SyncThreadState::new() };
    #[cfg(test)]
    pub(super) static FAIL_SCALAR_ALLOCATION: Cell<bool> = const { Cell::new(false) };
}

const _: () = assert!(!std::mem::needs_drop::<SyncThreadState>());

#[inline]
pub(super) fn publish(value: XLOPER12) -> *mut XLOPER12 {
    debug_assert!(matches!(
        value.base_type(),
        xlfn_sys::XLTYPE_NUM | xlfn_sys::XLTYPE_BOOL | xlfn_sys::XLTYPE_ERR
    ));
    debug_assert_eq!(value.xltype & xlfn_sys::XLBIT_DLL_FREE, 0);
    SYNC_THREAD.with(|state| {
        let mut pointer = state.scalar_root.get();
        if pointer.is_null() {
            pointer = allocate_root();
            state.scalar_root.set(pointer);
        }
        // SAFETY: Each thread owns its own process-lifetime root. Excel has
        // consumed the previous result before its next call on this thread,
        // and publication happens only after all nested UDF work, layer exits,
        // tracing, and potentially reentrant call teardown have returned.
        unsafe { pointer.write(value) };
        pointer
    })
}

/// Reclaims scalar-string buffers published by the preceding outer worksheet
/// call on this thread, retaining at most one warm buffer for immediate reuse.
pub(super) fn reclaim_string_epoch_head(state: &SyncThreadState, head: *mut DetachedStringBlock) {
    debug_assert!(!head.is_null());
    // SAFETY: `head` was published on this thread and the next outer worksheet
    // call proves Excel has finished reading the preceding outer epoch.
    let next = unsafe { (*head).next };
    if next.is_null() {
        let previous = state.idle_string.get();
        if previous.is_null() {
            // SAFETY: `head` is exclusively reclaimed above.
            unsafe { write_next(head, std::ptr::null_mut()) };
            state.idle_string.set(head);
            return;
        }
        // SAFETY: `head` is exclusively owned on this thread.
        let head_cap = unsafe { read_capacity(head) };
        // SAFETY: `previous` is exclusively owned in `idle_string`.
        let prev_cap = unsafe { read_capacity(previous) };
        let (keep, discard) = if head_cap >= prev_cap {
            (head, previous)
        } else {
            (previous, head)
        };
        // SAFETY: `keep` is exclusively owned.
        unsafe { write_next(keep, std::ptr::null_mut()) };
        state.idle_string.set(keep);
        let discard = NonNull::new(discard).expect("discarded block is non-null");
        // SAFETY: `discard` is exclusively owned and no longer referenced.
        unsafe { release_string_block(discard) };
        return;
    }
    reclaim_string_list(state, head);
}

#[cold]
fn reclaim_string_list(state: &SyncThreadState, mut cursor: *mut DetachedStringBlock) {
    let mut best = state.idle_string.take();
    while !cursor.is_null() {
        // SAFETY: every node in the published epoch list is exclusively owned
        // once the next outer worksheet call begins.
        let next = unsafe { (*cursor).next };
        if best.is_null() {
            best = cursor;
        } else {
            // SAFETY: `cursor` is exclusively owned.
            let cursor_cap = unsafe { read_capacity(cursor) };
            // SAFETY: `best` is exclusively owned.
            let best_cap = unsafe { read_capacity(best) };
            if cursor_cap > best_cap {
                let old = NonNull::new(best).expect("previous best block is non-null");
                best = cursor;
                // SAFETY: `old` is exclusively owned and detached from TLS.
                unsafe { release_string_block(old) };
            } else {
                let discard = NonNull::new(cursor).expect("cursor block is non-null");
                // SAFETY: `discard` is exclusively owned and detached from TLS.
                unsafe { release_string_block(discard) };
            }
        }
        cursor = next;
    }
    if !best.is_null() {
        // SAFETY: `best` is exclusively owned.
        unsafe { write_next(best, std::ptr::null_mut()) };
        state.idle_string.set(best);
    }
}

/// An exclusively owned counted UTF-16 scalar string in process-heap storage.
///
/// While owned in Rust (before synchronous publication, or during async
/// `xlAsyncReturn` delivery), the block is exclusive and may move across
/// threads. Synchronous publication transfers it to the current thread's
/// detached epoch without `XLBIT_DLL_FREE`.
#[derive(Debug)]
pub(crate) struct DetachedString {
    block: NonNull<DetachedStringBlock>,
    len: u16,
}

// SAFETY: an unpublished `DetachedString` exclusively owns its process-heap
// block with no aliases; moving it transfers exclusive ownership.
unsafe impl Send for DetachedString {}
// SAFETY: shared access exposes only immutable UTF-16 code units.
unsafe impl Sync for DetachedString {}

impl DetachedString {
    /// Acquires a warm or freshly allocated process-heap block with room for at
    /// least `min_payload_units` UTF-16 code units (excluding the count prefix).
    pub(crate) fn acquire(min_payload_units: usize) -> XllResult<Self> {
        if min_payload_units > EXCEL_STRING_LIMIT {
            return Err(XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: min_payload_units,
                },
            ));
        }
        #[cfg(test)]
        if FAIL_SCALAR_ALLOCATION.with(|fail| fail.replace(false)) {
            return Err(XllError::OVERLOADED);
        }
        let needed_units = min_payload_units + 1;
        let idle = SYNC_THREAD
            .try_with(|state| state.idle_string.take())
            .ok()
            .unwrap_or(std::ptr::null_mut());
        let block = if let Some(existing) = NonNull::new(idle) {
            // SAFETY: `existing` was exclusively detached from `IDLE_STRING`.
            let capacity = unsafe { (*existing.as_ptr()).capacity };
            if capacity >= needed_units {
                existing
            } else {
                // SAFETY: `existing` is exclusively owned and too small.
                unsafe { release_string_block(existing) };
                allocate_string_block(grow_string_capacity(needed_units))?
            }
        } else {
            allocate_string_block(grow_string_capacity(needed_units))?
        };
        let mut owned = Self { block, len: 0 };
        owned.finalize_oper();
        Ok(owned)
    }

    /// Encodes a borrowed WTF-16 string directly into a reusable detached block.
    #[inline]
    pub(crate) fn from_xl_str(text: &XlStr) -> XllResult<Self> {
        let source = text.as_utf16();
        let len = source.len();
        let mut owned = Self::acquire(len)?;
        if len > 0 {
            let destination = owned.payload_mut_ptr();
            // SAFETY: `owned` has capacity for at least `len + 1` units and
            // does not overlap `source`.
            unsafe { std::ptr::copy_nonoverlapping(source.as_ptr(), destination, len) };
        }
        owned.set_len(len as u16);
        Ok(owned)
    }

    /// Encodes a UTF-8 string directly into a reusable detached block without
    /// allocating an intermediate `XlString`.
    pub(crate) fn from_str_utf8(text: &str) -> XllResult<Self> {
        let (reserve_payload, ascii, fixed_bmp) = if text.len() < INITIAL_STRING_CAPACITY {
            (text.len(), text.is_ascii(), false)
        } else {
            let length = xlfn_common::utf16_code_units(text);
            if length > EXCEL_STRING_LIMIT {
                return Err(XllError::input(
                    "<return>",
                    InputError::TooLarge {
                        limit: EXCEL_STRING_LIMIT,
                        actual: length,
                    },
                ));
            }
            (length, text.len() == length, text.len() == length * 3)
        };
        let mut owned = Self::acquire(reserve_payload)?;
        let destination = owned.payload_mut_ptr();
        let written = if ascii {
            let bytes = text.as_bytes();
            // SAFETY: `owned` has capacity for at least `bytes.len()` payload units.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(destination.cast::<MaybeUninit<u16>>(), bytes.len())
            };
            for (slot, &byte) in slots.iter_mut().zip(bytes) {
                slot.write(u16::from(byte));
            }
            bytes.len()
        } else if fixed_bmp {
            // SAFETY: `owned` has capacity for `reserve_payload` payload units,
            // matching `fixed_bmp_units(text).len()`.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(
                    destination.cast::<MaybeUninit<u16>>(),
                    reserve_payload,
                )
            };
            for (slot, unit) in slots.iter_mut().zip(xlfn_common::fixed_bmp_units(text)) {
                slot.write(unit);
            }
            reserve_payload
        } else {
            let mut index = 0usize;
            for unit in text.encode_utf16() {
                // SAFETY: `reserve_payload` is either the exact UTF-16 length
                // or a UTF-8 byte upper bound, so `index < capacity - 1`.
                unsafe { destination.wrapping_add(index).write(unit) };
                index += 1;
            }
            index
        };
        owned.set_len(written as u16);
        Ok(owned)
    }

    /// Fills a reusable detached block with `count` copies of `unit` directly.
    #[inline]
    pub(crate) fn repeat_unit(unit: u16, count: usize) -> XllResult<Self> {
        let mut owned = Self::acquire(count)?;
        if count > 0 {
            // SAFETY: `owned` has capacity for at least `count` payload units.
            let slice = unsafe {
                std::slice::from_raw_parts_mut(
                    owned.payload_mut_ptr().cast::<MaybeUninit<u16>>(),
                    count,
                )
            };
            slice.fill(MaybeUninit::new(unit));
        }
        owned.set_len(count as u16);
        Ok(owned)
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        usize::from(self.len)
    }

    #[inline]
    pub(crate) fn payload_capacity(&self) -> usize {
        // SAFETY: `self` exclusively owns its block.
        unsafe { (*self.block.as_ptr()).capacity - 1 }
    }

    #[inline]
    fn payload_mut_ptr(&self) -> *mut u16 {
        // SAFETY: the tail always has at least 1 count slot followed by payload.
        unsafe { tail_pointer(self.block).add(1) }
    }

    /// Writes `len` into the leading count slot and refreshes the root `XLOPER12`.
    #[inline]
    pub(crate) fn set_len(&mut self, len: u16) {
        debug_assert!(usize::from(len) <= self.payload_capacity());
        self.len = len;
        self.finalize_oper();
    }

    #[inline]
    fn finalize_oper(&mut self) {
        let tail = tail_pointer(self.block);
        // SAFETY: the tail has at least 1 unit and is exclusively owned.
        unsafe { tail.write(self.len) };
        let oper = XLOPER12 {
            value: XLOPER12Value { string: tail },
            xltype: XLTYPE_STR,
        };
        // SAFETY: project only the `oper` field via raw pointer without
        // creating a whole-block `&mut` that would invalidate `tail`'s provenance.
        let oper_slot = unsafe { &raw mut (*self.block.as_ptr()).oper };
        // SAFETY: `oper_slot` points to the exclusively owned `oper` field.
        unsafe { oper_slot.write(oper) };
    }

    /// Ensures the block can hold at least `total_payload_units` code units,
    /// preserving the currently initialized prefix `0..self.len`.
    pub(crate) fn reserve_total(&mut self, total_payload_units: usize) -> XllResult<()> {
        if total_payload_units > EXCEL_STRING_LIMIT {
            return Err(XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: total_payload_units,
                },
            ));
        }
        if total_payload_units <= self.payload_capacity() {
            return Ok(());
        }
        let mut replacement = Self::acquire(total_payload_units)?;
        let current = usize::from(self.len);
        if current > 0 {
            // SAFETY: `replacement` is a distinct exclusive block with room
            // for `total_payload_units >= current`, and `self`'s prefix is initialized.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.payload_mut_ptr(),
                    replacement.payload_mut_ptr(),
                    current,
                );
            }
        }
        replacement.set_len(self.len);
        *self = replacement;
        Ok(())
    }

    /// Appends `units` at `self.len`, growing if needed and rejecting lengths
    /// above `EXCEL_STRING_LIMIT`.
    pub(crate) fn extend_from_slice(&mut self, units: &[u16]) -> XllResult<()> {
        let current = usize::from(self.len);
        let next = current.checked_add(units.len()).ok_or_else(|| {
            XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: usize::MAX,
                },
            )
        })?;
        self.reserve_total(next)?;
        if !units.is_empty() {
            let destination = self.payload_mut_ptr().wrapping_add(current);
            // SAFETY: `reserve_total(next)` guaranteed `current + units.len() <= payload_capacity`.
            unsafe {
                std::ptr::copy_nonoverlapping(units.as_ptr(), destination, units.len());
            }
        }
        self.set_len(next as u16);
        Ok(())
    }

    /// Appends `count` copies of `unit` at `self.len`.
    pub(crate) fn extend_repeat_unit(&mut self, unit: u16, count: usize) -> XllResult<()> {
        let current = usize::from(self.len);
        let next = current.checked_add(count).ok_or_else(|| {
            XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: usize::MAX,
                },
            )
        })?;
        self.reserve_total(next)?;
        if count > 0 {
            let destination = self
                .payload_mut_ptr()
                .wrapping_add(current)
                .cast::<MaybeUninit<u16>>();
            // SAFETY: `reserve_total(next)` guaranteed space for `count` units at `current`.
            let slice = unsafe { std::slice::from_raw_parts_mut(destination, count) };
            slice.fill(MaybeUninit::new(unit));
        }
        self.set_len(next as u16);
        Ok(())
    }

    /// Appends a UTF-8 `&str` directly into the UTF-16 payload buffer.
    pub(crate) fn extend_from_str(&mut self, text: &str) -> XllResult<()> {
        if text.is_empty() {
            return Ok(());
        }
        let current = usize::from(self.len);
        let added = xlfn_common::utf16_code_units(text);
        let next = current.checked_add(added).ok_or_else(|| {
            XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: usize::MAX,
                },
            )
        })?;
        self.reserve_total(next)?;
        // SAFETY: `reserve_total(next)` guaranteed `added` slots starting at `current`.
        let destination = unsafe { self.payload_mut_ptr().add(current) };
        if text.len() == added {
            let bytes = text.as_bytes();
            // SAFETY: `destination` covers `bytes.len()` writable uninitialized slots.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(destination.cast::<MaybeUninit<u16>>(), bytes.len())
            };
            for (slot, &byte) in slots.iter_mut().zip(bytes) {
                slot.write(u16::from(byte));
            }
        } else if text.len() == added * 3 {
            // SAFETY: `destination` covers `added` writable uninitialized slots.
            let slots = unsafe {
                std::slice::from_raw_parts_mut(destination.cast::<MaybeUninit<u16>>(), added)
            };
            for (slot, unit) in slots.iter_mut().zip(xlfn_common::fixed_bmp_units(text)) {
                slot.write(unit);
            }
        } else {
            let mut offset = 0usize;
            for unit in text.encode_utf16() {
                // SAFETY: `added` is the exact UTF-16 code-unit length of `text`.
                unsafe { destination.wrapping_add(offset).write(unit) };
                offset += 1;
            }
            debug_assert_eq!(offset, added);
        }
        self.set_len(next as u16);
        Ok(())
    }

    /// Borrows the initialized WTF-16 payload (without the leading count unit).
    #[inline]
    pub(crate) fn as_xl_str(&self) -> &XlStr {
        // SAFETY: `0..self.len` payload units are always initialized.
        let units = unsafe { std::slice::from_raw_parts(self.payload_mut_ptr(), self.len()) };
        XlStr::from_utf16(units)
    }

    #[cfg(feature = "async")]
    #[inline]
    pub(crate) fn as_raw_mut(&mut self) -> &mut XLOPER12 {
        // SAFETY: borrow only the initialized root field; the UTF-16 tail
        // keeps its independent provenance derived from `self.block`.
        unsafe { &mut (*self.block.as_ptr()).oper }
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn as_raw(&self) -> &XLOPER12 {
        // SAFETY: this owner retains the initialized root during the borrow.
        unsafe { &(*self.block.as_ptr()).oper }
    }

    /// Publishes this string into the current thread's detached synchronous
    /// epoch without `XLBIT_DLL_FREE`.
    #[inline]
    pub(super) fn publish(self) -> *mut XLOPER12 {
        let owned = ManuallyDrop::new(self);
        let block = owned.block.as_ptr();
        let _ = SYNC_THREAD.try_with(|state| {
            let previous = state.string_head.get();
            // SAFETY: `block` is exclusively owned until recorded in this thread's
            // published list.
            unsafe { write_next(block, previous) };
            state.string_head.set(block);
        });
        block.cast::<XLOPER12>()
    }
}

impl Drop for DetachedString {
    fn drop(&mut self) {
        let block = self.block.as_ptr();
        let returned = SYNC_THREAD.try_with(|state| {
            let previous = state.idle_string.get();
            if previous.is_null() {
                // SAFETY: `block` is exclusively owned.
                unsafe { write_next(block, std::ptr::null_mut()) };
                state.idle_string.set(block);
                return;
            }
            // SAFETY: `block` is exclusively owned.
            let block_cap = unsafe { read_capacity(block) };
            // SAFETY: `previous` is exclusively owned in `idle_string`.
            let prev_cap = unsafe { read_capacity(previous) };
            let (keep, discard) = if block_cap >= prev_cap {
                (block, previous)
            } else {
                (previous, block)
            };
            // SAFETY: `keep` is exclusively owned.
            unsafe { write_next(keep, std::ptr::null_mut()) };
            state.idle_string.set(keep);
            let discard = NonNull::new(discard).expect("discarded block is non-null");
            // SAFETY: `discard` is exclusively owned and detached from TLS.
            unsafe { release_string_block(discard) };
        });
        if returned.is_err() {
            // SAFETY: TLS is tearing down; release this exclusively owned block.
            unsafe { release_string_block(self.block) };
        }
    }
}

pub(super) struct PermanentRoot(NonNull<XLOPER12>);

// SAFETY: PermanentRoot is constructed only from a primitive in process-owned
// memory, with no payload or cleanup callback. Publication initializes it once;
// every access after construction is read-only, including Excel's ABI reads.
unsafe impl Send for PermanentRoot {}
// SAFETY: The same immutable, process-lifetime value may be read by all threads.
unsafe impl Sync for PermanentRoot {}

impl PermanentRoot {
    pub(super) fn pointer(&self) -> *mut XLOPER12 {
        self.0.as_ptr()
    }
}

/// Allocates a root that will never be rewritten or released by the module.
pub(super) fn permanent(value: XLOPER12) -> PermanentRoot {
    debug_assert!(matches!(
        value.base_type(),
        xlfn_sys::XLTYPE_NUM | xlfn_sys::XLTYPE_BOOL | xlfn_sys::XLTYPE_ERR
    ));
    let pointer = allocate_root();
    // SAFETY: The new process-owned root is exclusive until returned, and
    // callers keep this initialized value immutable for the process lifetime.
    unsafe { pointer.write(value) };
    PermanentRoot(NonNull::new(pointer).expect("root allocation never returns null"))
}

#[cold]
#[cfg(target_os = "windows")]
fn allocate_root() -> *mut XLOPER12 {
    windows_link::link!("kernel32.dll" "system" fn GetProcessHeap() -> *mut core::ffi::c_void);
    windows_link::link!("kernel32.dll" "system" fn HeapAlloc(heap: *mut core::ffi::c_void, flags: u32, bytes: usize) -> *mut core::ffi::c_void);
    // SAFETY: GetProcessHeap has no preconditions.
    let heap = unsafe { GetProcessHeap() };
    // SAFETY: HeapAlloc receives the valid process heap and enough suitably
    // aligned bytes for one XLOPER12.
    let pointer: *mut XLOPER12 = unsafe { HeapAlloc(heap, 0, size_of::<XLOPER12>()) }.cast();
    if pointer.is_null() {
        std::alloc::handle_alloc_error(std::alloc::Layout::new::<XLOPER12>());
    }
    pointer
}

#[cfg(target_os = "windows")]
fn allocate_string_block(capacity: usize) -> XllResult<NonNull<DetachedStringBlock>> {
    windows_link::link!("kernel32.dll" "system" fn GetProcessHeap() -> *mut core::ffi::c_void);
    windows_link::link!("kernel32.dll" "system" fn HeapAlloc(heap: *mut core::ffi::c_void, flags: u32, bytes: usize) -> *mut core::ffi::c_void);
    let bytes = string_block_size(capacity);
    // SAFETY: GetProcessHeap has no preconditions.
    let heap = unsafe { GetProcessHeap() };
    // SAFETY: HeapAlloc returns process-heap memory aligned for XLOPER12 and u16.
    let raw = unsafe { HeapAlloc(heap, 0, bytes) };
    let block = NonNull::new(raw.cast::<DetachedStringBlock>()).ok_or(XllError::OVERLOADED)?;
    // SAFETY: `block` is freshly allocated and exclusively owned.
    unsafe {
        block.as_ptr().write(DetachedStringBlock {
            oper: XLOPER12::nil(),
            next: std::ptr::null_mut(),
            capacity,
        });
    }
    Ok(block)
}

#[cfg(target_os = "windows")]
unsafe fn release_string_block(block: NonNull<DetachedStringBlock>) {
    windows_link::link!("kernel32.dll" "system" fn GetProcessHeap() -> *mut core::ffi::c_void);
    windows_link::link!("kernel32.dll" "system" fn HeapFree(heap: *mut core::ffi::c_void, flags: u32, memory: *mut core::ffi::c_void) -> i32);
    // SAFETY: GetProcessHeap has no preconditions.
    let heap = unsafe { GetProcessHeap() };
    // SAFETY: caller established exclusive ownership of this HeapAlloc block.
    let _ = unsafe { HeapFree(heap, 0, block.as_ptr().cast()) };
}

// Non-Windows builds are tests and benchmarks. Their process owner must retain
// every allocation, including roots and warm string buffers whose publishing
// thread has exited, so Miri sees no leaked allocations.
#[cfg(not(target_os = "windows"))]
struct ProcessRoot(NonNull<XLOPER12>);

// SAFETY: moving this owner never reads or writes its pointee.
#[cfg(not(target_os = "windows"))]
unsafe impl Send for ProcessRoot {}

#[cfg(not(target_os = "windows"))]
static PROCESS_ROOTS: std::sync::Mutex<Vec<ProcessRoot>> = std::sync::Mutex::new(Vec::new());

#[cold]
#[cfg(not(target_os = "windows"))]
fn allocate_root() -> *mut XLOPER12 {
    let root = ProcessRoot(Box::into_non_null(Box::new(XLOPER12::nil())));
    let pointer = root.0.as_ptr();
    PROCESS_ROOTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(root);
    pointer
}

#[cfg(not(target_os = "windows"))]
struct ProcessStringBlock(NonNull<DetachedStringBlock>);

// SAFETY: the registry tracks allocation ownership only; exclusive owners and
// the per-thread epoch protocol govern all reads and writes.
#[cfg(not(target_os = "windows"))]
unsafe impl Send for ProcessStringBlock {}

#[cfg(not(target_os = "windows"))]
static PROCESS_STRING_BLOCKS: std::sync::Mutex<Vec<ProcessStringBlock>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(not(target_os = "windows"))]
#[allow(
    clippy::cast_ptr_alignment,
    reason = "std::alloc::alloc(layout) aligns to STRING_BLOCK_ALIGN >= align_of::<DetachedStringBlock>()"
)]
fn allocate_string_block(capacity: usize) -> XllResult<NonNull<DetachedStringBlock>> {
    let layout = string_block_layout(capacity);
    let mut blocks = PROCESS_STRING_BLOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    blocks.try_reserve(1).map_err(|_| XllError::OVERLOADED)?;
    // SAFETY: `layout` is proven non-zero and valid at compile time.
    let raw = unsafe { std::alloc::alloc(layout) };
    let block = NonNull::new(raw.cast::<DetachedStringBlock>()).ok_or(XllError::OVERLOADED)?;
    // SAFETY: `block` is freshly allocated and exclusively owned.
    unsafe {
        block.as_ptr().write(DetachedStringBlock {
            oper: XLOPER12::nil(),
            next: std::ptr::null_mut(),
            capacity,
        });
    }
    blocks.push(ProcessStringBlock(block));
    Ok(block)
}

#[cfg(not(target_os = "windows"))]
unsafe fn release_string_block(block: NonNull<DetachedStringBlock>) {
    // SAFETY: caller established exclusive ownership; read capacity before free.
    let capacity = unsafe { (*block.as_ptr()).capacity };
    let layout = string_block_layout(capacity);
    let mut blocks = PROCESS_STRING_BLOCKS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let index = blocks
        .iter()
        .position(|entry| entry.0 == block)
        .expect("detached string block has one process owner");
    blocks.swap_remove(index);
    // SAFETY: caller established exclusive release and supplies the exact layout.
    unsafe { std::alloc::dealloc(block.as_ptr().cast(), layout) };
}
