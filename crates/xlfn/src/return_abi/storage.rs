use std::alloc::{Allocator, Global, Layout};
use std::mem::MaybeUninit;
use std::num::NonZeroU16;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;

use super::{ReturnHeader, ReturnProducerGuard};
use crate::error::InputError;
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

    pub(crate) fn alloc_counted_utf16_with_length(
        &self,
        text: &str,
        argument: &'static str,
        limit: usize,
        length: usize,
    ) -> XllResult<*mut u16> {
        let length = u16::try_from(length).map_err(|_| {
            XllError::input(
                argument,
                InputError::TooLarge {
                    limit,
                    actual: length,
                },
            )
        })?;
        let total_units = usize::from(length) + 1;
        let units = self
            .arena
            .try_alloc_slice_fill_copy(total_units, MaybeUninit::<u16>::uninit())
            .map_err(|_| XllError::OVERLOADED)?;
        write_counted_utf16(text, length, units);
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

fn scalar_string_layout(units: NonZeroU16) -> XllResult<(Layout, usize)> {
    let overflow = |_| XllError::domain(crate::error::DomainErrorCode::Overflow);
    let tail = Layout::array::<u16>(usize::from(units.get())).map_err(overflow)?;
    let (layout, offset) = Layout::new::<ReturnHeader>()
        .extend(tail)
        .map_err(overflow)?;
    Ok((layout.pad_to_align(), offset))
}

#[cfg(test)]
std::thread_local! {
    pub(super) static FAIL_SCALAR_ALLOCATION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl ScalarStringStorage {
    pub(super) fn new(text: &str, length: usize) -> XllResult<Self> {
        let count = u16::try_from(length)
            .ok()
            .and_then(|length| length.checked_add(1))
            .and_then(NonZeroU16::new)
            .ok_or_else(|| {
                XllError::input(
                    "<return>",
                    InputError::TooLarge {
                        limit: crate::utf16::EXCEL_STRING_LIMIT,
                        actual: length,
                    },
                )
            })?;
        let (layout, offset) = scalar_string_layout(count)?;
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
        write_counted_utf16(text, count.get() - 1, units);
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
        let (layout, _) =
            scalar_string_layout(units).unwrap_or_else(|_| xlfn_common::invariant::fail_stop());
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

fn write_counted_utf16(text: &str, length: u16, units: &mut [MaybeUninit<u16>]) {
    units[0].write(length);
    let payload = &mut units[1..];
    let payload_len = payload.len();
    debug_assert_eq!(payload_len, usize::from(length));
    // The checked lengths select direct widening or three-byte BMP decoding
    // without scanning the string again. Each branch fills every tail unit.
    if text.len() == payload_len {
        for (unit, &byte) in payload.iter_mut().zip(text.as_bytes()) {
            unit.write(u16::from(byte));
        }
    } else if text.len() == payload_len * 3 {
        for (unit, &[first, second, third]) in
            payload.iter_mut().zip(text.as_bytes().as_chunks::<3>().0)
        {
            unit.write(
                (u16::from(first & 0x0f) << 12)
                    | (u16::from(second & 0x3f) << 6)
                    | u16::from(third & 0x3f),
            );
        }
    } else {
        let mut encoded = text.encode_utf16();
        for unit in payload {
            unit.write(
                encoded
                    .next()
                    .expect("the UTF-16 length was counted before allocation"),
            );
        }
        debug_assert!(encoded.next().is_none());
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

    proptest::proptest! {
        #[test]
        fn counted_storage_matches_standard_utf16(text in ".{0,256}") {
            let expected = text.encode_utf16().collect::<Vec<_>>();
            let storage = ReturnStorage::new();
            let pointer = storage.alloc_counted_utf16_with_length(
                &text,
                "test",
                crate::utf16::EXCEL_STRING_LIMIT,
                expected.len(),
            ).unwrap();
            // SAFETY: storage owns this initialized allocation of length + 1
            // units and remains live for the whole comparison.
            let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len() + 1) };
            proptest::prop_assert_eq!(usize::from(actual[0]), expected.len());
            proptest::prop_assert_eq!(&actual[1..], &expected);

            let scalar = ScalarStringStorage::new(&text, expected.len()).unwrap();
            // SAFETY: scalar retains every initialized unit through the read.
            let actual = unsafe { std::slice::from_raw_parts(scalar.text_ptr(), expected.len() + 1) };
            proptest::prop_assert_eq!(usize::from(actual[0]), expected.len());
            proptest::prop_assert_eq!(&actual[1..], expected);
        }
    }

    #[test]
    fn miri_scalar_payload_pointer_survives_owner_moves() {
        for text in ["", "a\0z", "日", "aé日💡", &"日💡".repeat(100)] {
            let expected: Vec<_> = text.encode_utf16().collect();
            let storage = ScalarStringStorage::new(text, expected.len()).unwrap();
            let pointer = storage.text_ptr();
            let mut owners = vec![storage];
            for _ in 0..64 {
                owners.push(ScalarStringStorage::new("", 0).unwrap());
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
    fn miri_scalar_initialization_does_not_trust_the_supplied_count() {
        for text in ["", "abc", "é", "日", "aé日💡"] {
            for length in 0..=text.len() + 1 {
                let result = crate::panic_boundary::catch_no_unwind(|| {
                    ScalarStringStorage::new(text, length)
                });
                // A malformed internal count may panic or encode incorrect
                // text; it must never expose an uninitialized allocation.
                if let Ok(Ok(owner)) = result {
                    // SAFETY: a successful safe constructor promises all
                    // units are initialized, even for these negative controls.
                    let units = unsafe { std::slice::from_raw_parts(owner.text_ptr(), length + 1) };
                    assert_eq!(usize::from(units[0]), length);
                    let checksum: usize = units.iter().map(|&unit| usize::from(unit)).sum();
                    assert!(checksum <= (length + 1) * usize::from(u16::MAX));
                    drop(owner);
                }
            }
        }
    }
    #[test]
    fn miri_counted_storage_fixed_bmp_and_fallback_boundaries() {
        for repetitions in [0, 1, 21, 22, 63, 64, 65, 128] {
            for seed in ["\u{800}\u{d7ff}\u{e000}\u{ffff}", "aé日💡", "日a", "日💡"] {
                let text = seed.repeat(repetitions);
                let expected: Vec<_> = text.encode_utf16().collect();
                let storage = ReturnStorage::new();
                let pointer = storage
                    .alloc_counted_utf16_with_length(
                        &text,
                        "test",
                        crate::utf16::EXCEL_STRING_LIMIT,
                        expected.len(),
                    )
                    .unwrap();
                // SAFETY: this arena owns all initialized units for the read.
                let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len() + 1) };
                assert_eq!(usize::from(actual[0]), expected.len());
                assert_eq!(&actual[1..], expected);
            }
        }
    }

    #[test]
    fn counted_storage_encodes_every_three_byte_bmp_scalar() {
        let text: String = (0x800..=0xffff).filter_map(char::from_u32).collect();
        // Keep each return within the Excel code-unit limit.
        for bytes in text.as_bytes().chunks(3 * 1024) {
            let text = std::str::from_utf8(bytes).unwrap();
            let expected: Vec<_> = text.encode_utf16().collect();
            let storage = ReturnStorage::new();
            let pointer = storage
                .alloc_counted_utf16_with_length(
                    text,
                    "test",
                    crate::utf16::EXCEL_STRING_LIMIT,
                    expected.len(),
                )
                .unwrap();
            // SAFETY: this arena owns the initialized counted allocation.
            let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len() + 1) };
            assert_eq!(usize::from(actual[0]), expected.len());
            assert_eq!(&actual[1..], expected);

            let scalar = ScalarStringStorage::new(text, expected.len()).unwrap();
            // SAFETY: this scalar owner retains the initialized allocation.
            let actual =
                unsafe { std::slice::from_raw_parts(scalar.text_ptr(), expected.len() + 1) };
            assert_eq!(usize::from(actual[0]), expected.len());
            assert_eq!(&actual[1..], expected);
        }
    }
}
