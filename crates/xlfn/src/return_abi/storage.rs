use std::alloc::{Allocator, Global, Layout};
use std::mem::MaybeUninit;
use std::num::NonZeroU16;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;

use super::{ReturnHeader, ReturnProducerGuard};
use crate::error::InputError;
use crate::text::XlStr;
use crate::{XllError, XllResult};
use xlfn_sys::{XLOPER12, XLOPER12Value, XLTYPE_STR};

/// Allocates the exact boxed layout with a recoverable allocator failure.
#[allow(
    unsafe_code,
    reason = "transfers an exact Global allocation into its typed box"
)]
pub(super) fn try_uninit_boxed_slice<T>(len: usize) -> XllResult<Box<[MaybeUninit<T>]>> {
    let layout = Layout::array::<MaybeUninit<T>>(len).map_err(|_| XllError::OVERLOADED)?;
    let allocation = Global.allocate(layout).map_err(|_| XllError::OVERLOADED)?;
    let slice = NonNull::slice_from_raw_parts(allocation.cast(), len);
    // SAFETY: Global supplied this owned allocation for the boxed slice's
    // exact layout. MaybeUninit permits any initialized or uninitialized bytes.
    Ok(unsafe { Box::from_non_null(slice) })
}

/// Allocation storage shared by one encoded Excel return value.
///
/// The arena only contains raw return payloads (`u16` UTF-16 units). Those
/// values do not require individual destructors, so releasing the storage as
/// one unit preserves the return block's ownership boundary.
#[derive(Debug)]
pub(crate) struct ReturnStorage {
    pub(crate) arena: AssertUnwindSafe<bumpalo::Bump>,
}

impl ReturnStorage {
    pub(crate) fn new() -> Self {
        Self {
            arena: AssertUnwindSafe(bumpalo::Bump::new()),
        }
    }

    pub(super) fn try_with_capacity(bytes: usize) -> Option<Self> {
        Some(Self {
            arena: AssertUnwindSafe(bumpalo::Bump::try_with_capacity(bytes).ok()?),
        })
    }

    pub(crate) fn alloc_counted_xl_str(
        &self,
        text: &XlStr,
        argument: &'static str,
        limit: usize,
    ) -> XllResult<*mut u16> {
        let source = text.as_utf16();
        let actual = source.len();
        if actual > limit {
            return Err(XllError::input(
                argument,
                InputError::TooLarge { limit, actual },
            ));
        }
        let length = u16::try_from(actual)
            .map_err(|_| XllError::input(argument, InputError::TooLarge { limit, actual }))?;
        let total_units = actual + 1;
        let units = self
            .arena
            .try_alloc_slice_fill_copy(total_units, MaybeUninit::<u16>::uninit())
            .map_err(|_| XllError::OVERLOADED)?;
        write_counted_utf16_units(source, length, units);
        Ok(units.as_mut_ptr().cast::<u16>())
    }
}

/// An initialized Excel root followed by its counted UTF-16 payload.
#[derive(Debug)]
pub(super) struct ScalarStringStorage {
    allocation: ScalarStringAllocation,
}

/// Releases the allocation even if initialization or header destruction panics.
#[derive(Debug)]
struct ScalarStringAllocation {
    header: NonNull<ReturnHeader>,
    layout: Layout,
}

impl Drop for ScalarStringAllocation {
    fn drop(&mut self) {
        // SAFETY: this is the unique owner of the exact Global allocation.
        unsafe { Global.deallocate(self.header.cast(), self.layout) };
    }
}

const SCALAR_STRING_ALIGN: usize = {
    let header_align = std::mem::align_of::<ReturnHeader>();
    let unit_align = std::mem::align_of::<u16>();
    if header_align >= unit_align {
        header_align
    } else {
        unit_align
    }
};

const SCALAR_STRING_TAIL_OFFSET: usize = {
    let size = std::mem::size_of::<ReturnHeader>();
    let align = std::mem::align_of::<u16>();
    let rem = size % align;
    if rem == 0 { size } else { size + (align - rem) }
};

const fn scalar_string_padded_size(units: usize) -> usize {
    let raw = SCALAR_STRING_TAIL_OFFSET + units * std::mem::size_of::<u16>();
    let mask = SCALAR_STRING_ALIGN - 1;
    (raw + mask) & !mask
}

// Compile-time proof that every `NonZeroU16` (1..=u16::MAX) produces a valid
// `Layout` without overflow on this target.
const _: () = {
    assert!(SCALAR_STRING_ALIGN.is_power_of_two());
    let max_size = scalar_string_padded_size(u16::MAX as usize);
    assert!(Layout::from_size_align(max_size, SCALAR_STRING_ALIGN).is_ok());
};

#[inline]
fn scalar_string_layout(units: NonZeroU16) -> (Layout, usize) {
    let size = scalar_string_padded_size(usize::from(units.get()));
    // SAFETY: `SCALAR_STRING_ALIGN` is a power of two and `size <= max_size`,
    // where `Layout::from_size_align(max_size, SCALAR_STRING_ALIGN)` is
    // verified at compile time above; `size` is already a multiple of
    // `SCALAR_STRING_ALIGN`.
    let layout = unsafe { Layout::from_size_align_unchecked(size, SCALAR_STRING_ALIGN) };
    (layout, SCALAR_STRING_TAIL_OFFSET)
}

#[cfg(test)]
std::thread_local! {
    pub(super) static FAIL_SCALAR_ALLOCATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl ScalarStringStorage {
    pub(super) fn new(text: &XlStr) -> XllResult<Self> {
        let source = text.as_utf16();
        let length = source.len();
        if length > crate::utf16::EXCEL_STRING_LIMIT {
            return Err(XllError::input(
                "<return>",
                InputError::TooLarge {
                    limit: crate::utf16::EXCEL_STRING_LIMIT,
                    actual: length,
                },
            ));
        }
        let count = NonZeroU16::new((length as u16) + 1).expect("length + 1 is non-zero");
        let (layout, offset) = scalar_string_layout(count);
        super::enforce_return_limit(layout.size())?;
        #[cfg(test)]
        if FAIL_SCALAR_ALLOCATION.replace(false) {
            return Err(XllError::OVERLOADED);
        }
        let memory = Global.allocate(layout).map_err(|_| XllError::OVERLOADED)?;
        let allocation = ScalarStringAllocation {
            header: memory.cast(),
            layout,
        };
        // SAFETY: `offset` is the aligned beginning of the count-unit tail
        // within this allocation, obtained without borrowing the header.
        let pointer = unsafe { memory.cast::<u8>().add(offset) }
            .cast::<u16>()
            .as_ptr();
        // SAFETY: the owner holds the exact allocation and its entire tail
        // permits uninitialized u16 values. The borrow ends before the root
        // stores the original raw pointer to those units.
        let units =
            unsafe { std::slice::from_raw_parts_mut(pointer.cast(), usize::from(count.get())) };
        write_counted_utf16_units(source, length as u16, units);
        let header = ReturnHeader::new(
            XLOPER12 {
                value: XLOPER12Value { string: pointer },
                xltype: XLTYPE_STR,
            },
            Some(count),
        );
        // SAFETY: this initializes the aligned prefix of our unique allocation.
        unsafe { allocation.header.write(header) };
        Ok(Self { allocation })
    }

    pub(super) fn publish_excel(self, producer: ReturnProducerGuard<'static>) -> *mut XLOPER12 {
        let mut pointer = self.allocation.header;
        // SAFETY: we exclusively own the initialized prefix until handoff.
        unsafe { pointer.as_mut() }.publish_excel(
            producer,
            #[cfg(test)]
            (true, false),
        );
        // Excel receives ownership of the whole allocation. Leave the raw
        // pointer's allocation provenance intact for the free callback.
        let published = std::mem::ManuallyDrop::new(self);
        published.allocation.header.as_ptr().cast()
    }

    /// Reclaims the exact scalar allocation transferred to Excel.
    ///
    /// # Safety
    /// The caller owns the initialized allocation at `header` with the given
    /// private tail extent. No Excel reader or other owner may remain.
    pub(super) unsafe fn from_raw(header: NonNull<ReturnHeader>, units: NonZeroU16) -> Self {
        let (layout, _) = scalar_string_layout(units);
        Self {
            allocation: ScalarStringAllocation { header, layout },
        }
    }

    #[cfg(feature = "async")]
    pub(super) fn as_raw_mut(&mut self) -> &mut XLOPER12 {
        // SAFETY: borrow only the initialized root field. The independent
        // UTF-16 tail remains covered by its original raw pointer.
        unsafe { &mut (*self.allocation.header.as_ptr()).oper }
    }

    #[cfg(test)]
    pub(super) fn as_raw(&self) -> &XLOPER12 {
        // SAFETY: our owner retains the initialized root during the borrow.
        unsafe { &(*self.allocation.header.as_ptr()).oper }
    }

    #[cfg(test)]
    fn text_ptr(&self) -> *mut u16 {
        // SAFETY: this storage always owns an initialized string operand.
        unsafe { self.as_raw().value.string }
    }
}

impl Drop for ScalarStringStorage {
    fn drop(&mut self) {
        // SAFETY: the allocation owns this initialized prefix. The tail is
        // plain u16 data, and allocation drop glue runs even during unwind.
        unsafe { self.allocation.header.drop_in_place() };
    }
}

fn write_counted_utf16_units(source: &[u16], length: u16, units: &mut [MaybeUninit<u16>]) {
    debug_assert_eq!(source.len(), usize::from(length));
    debug_assert_eq!(units.len(), source.len() + 1);
    units[0].write(length);
    if !source.is_empty() {
        let destination = units[1..].as_mut_ptr().cast::<u16>();
        // SAFETY: `source` and `units[1..]` are non-overlapping slices of
        // identical length (`source.len()`). `MaybeUninit<u16>` has identical
        // layout to `u16`.
        unsafe {
            std::ptr::copy_nonoverlapping(source.as_ptr(), destination, source.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxed_slice_layout_overflow_is_recoverable() {
        assert!(matches!(
            try_uninit_boxed_slice::<u16>(usize::MAX),
            Err(__err) if __err.is_overloaded()));
    }

    #[test]
    fn scalar_string_layout_matches_layout_extend_across_boundaries() {
        for raw in [1u16, 2, 3, 4, 7, 8, 64, 32_767, 32_768, u16::MAX] {
            let units = NonZeroU16::new(raw).unwrap();
            let tail = Layout::array::<u16>(usize::from(raw)).unwrap();
            let (expected_layout, expected_offset) =
                Layout::new::<ReturnHeader>().extend(tail).unwrap();
            assert_eq!(
                scalar_string_layout(units),
                (expected_layout.pad_to_align(), expected_offset),
                "units={raw}"
            );
        }
    }

    proptest::proptest! {
        #[test]
        fn counted_storage_preserves_arbitrary_wtf16(
            units in proptest::collection::vec(proptest::prelude::any::<u16>(), 0..256)
        ) {
            let text = XlStr::from_utf16(&units);
            let storage = ReturnStorage::new();
            let pointer = storage.alloc_counted_xl_str(
                text,
                "test",
                crate::utf16::EXCEL_STRING_LIMIT,
            ).unwrap();
            // SAFETY: storage owns this initialized allocation of length + 1
            // units and remains live for the whole comparison.
            let actual = unsafe { std::slice::from_raw_parts(pointer, units.len() + 1) };
            proptest::prop_assert_eq!(usize::from(actual[0]), units.len());
            proptest::prop_assert_eq!(&actual[1..], &units);

            let scalar = ScalarStringStorage::new(text).unwrap();
            // SAFETY: scalar retains every initialized unit through the read.
            let actual = unsafe { std::slice::from_raw_parts(scalar.text_ptr(), units.len() + 1) };
            proptest::prop_assert_eq!(usize::from(actual[0]), units.len());
            proptest::prop_assert_eq!(&actual[1..], &units);
        }
    }

    #[test]
    fn miri_scalar_payload_pointer_survives_owner_moves() {
        let lone = crate::text::XlString::from_utf16(vec![b'a' as u16, 0xd800, b'z' as u16]);
        let samples = [
            crate::text::XlString::new(),
            crate::text::XlString::from("a\0z"),
            crate::text::XlString::from("日"),
            crate::text::XlString::from("aé日💡"),
            crate::text::XlString::from("日💡".repeat(100)),
            lone,
        ];
        for text in &samples {
            let expected = text.as_utf16();
            let storage = ScalarStringStorage::new(text).unwrap();
            let pointer = storage.text_ptr();
            let mut owners = vec![storage];
            for _ in 0..64 {
                owners.push(ScalarStringStorage::new(XlStr::empty()).unwrap());
            }
            let original = owners.remove(0);
            owners.push(original);
            // SAFETY: the last owner retains the counted payload after every
            // move; the published raw pointer does not borrow owner storage.
            let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len() + 1) };
            assert_eq!(usize::from(actual[0]), expected.len());
            assert_eq!(&actual[1..], expected);
            assert_eq!(owners.last().unwrap().text_ptr(), pointer);
        }
    }

    #[test]
    fn miri_counted_storage_boundaries_and_surrogates() {
        for units in [
            vec![],
            vec![0xd800],
            vec![0xdc00, 0x41],
            vec![0x65e5; 64],
            vec![0xd83d, 0xdca1, 0x0000, 0xd800],
        ] {
            let text = XlStr::from_utf16(&units);
            let storage = ReturnStorage::new();
            let pointer = storage
                .alloc_counted_xl_str(text, "test", crate::utf16::EXCEL_STRING_LIMIT)
                .unwrap();
            // SAFETY: this arena owns all initialized units for the read.
            let actual = unsafe { std::slice::from_raw_parts(pointer, units.len() + 1) };
            assert_eq!(usize::from(actual[0]), units.len());
            assert_eq!(&actual[1..], &units);
        }
    }
}
