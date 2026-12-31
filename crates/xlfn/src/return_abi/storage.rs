use std::alloc::{Allocator, Global, Layout};
use std::mem::MaybeUninit;
use std::panic::AssertUnwindSafe;
use std::ptr::NonNull;

use crate::error::InputError;
use crate::text::XlStr;
use crate::{XllError, XllResult};

/// Allocates the exact boxed layout with a recoverable allocator failure.
#[allow(
    unsafe_code,
    reason = "transfers an exact Global allocation into its typed box"
)]
pub(super) fn try_uninit_boxed_slice<T>(len: usize) -> XllResult<Box<[MaybeUninit<T>]>> {
    let layout = Layout::array::<MaybeUninit<T>>(len).map_err(|_| XllError::OVERLOADED)?;
    let allocation = Global.allocate(layout).map_err(|_| XllError::OVERLOADED)?;
    let slice = allocation.cast::<MaybeUninit<T>>().cast_slice(len);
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
    fn miri_boxed_slice_keeps_element_count_and_alignment() {
        #[repr(align(64))]
        struct Aligned;

        let mut words = try_uninit_boxed_slice::<u32>(3).unwrap();
        assert_eq!(words.len(), 3);
        words[2].write(42);
        assert!(try_uninit_boxed_slice::<u32>(0).unwrap().is_empty());
        let zsts = try_uninit_boxed_slice::<Aligned>(7).unwrap();
        assert_eq!(zsts.len(), 7);
        assert!(zsts.as_ptr().is_aligned());
    }

    #[test]
    fn boxed_slice_layout_overflow_is_recoverable() {
        assert!(matches!(
            try_uninit_boxed_slice::<u16>(usize::MAX),
            Err(__err) if __err.is_overloaded()));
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

            let scalar = super::super::detached_scalar::DetachedString::from_xl_str(text).unwrap();
            proptest::prop_assert_eq!(scalar.as_xl_str(), text);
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
            let storage = super::super::detached_scalar::DetachedString::from_xl_str(text).unwrap();
            // SAFETY: the checked tag selects the initialized string pointer.
            let pointer = unsafe { storage.as_raw().value.string };
            let mut owners = vec![storage];
            for _ in 0..64 {
                owners.push(
                    super::super::detached_scalar::DetachedString::from_xl_str(XlStr::empty())
                        .unwrap(),
                );
            }
            let original = owners.remove(0);
            owners.push(original);
            // SAFETY: the last owner retains the counted payload after every
            // move; the published raw pointer does not borrow owner storage.
            let actual = unsafe { std::slice::from_raw_parts(pointer, expected.len() + 1) };
            assert_eq!(usize::from(actual[0]), expected.len());
            assert_eq!(&actual[1..], expected);
            // SAFETY: the last owner still owns the same string operand.
            let last_pointer = unsafe { owners.last().unwrap().as_raw().value.string };
            assert_eq!(last_pointer, pointer);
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
