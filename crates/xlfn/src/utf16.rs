use crate::error::InputError;
use crate::{XllError, XllResult};
use smallvec::SmallVec;
use std::mem::MaybeUninit;

pub(crate) use xlfn_common::EXCEL_STRING_LIMIT;
const INLINE_UTF16_CAPACITY: usize = 64;

/// Borrows the payload of Excel's counted UTF-16 representation (`D%` or `Q`).
///
/// # Safety
/// A non-null, aligned `pointer` must point to a readable count followed by
/// that many initialized UTF-16 units, live and immutable for `'input`.
#[allow(unsafe_code, reason = "borrows Excel-owned counted UTF-16 input")]
pub(crate) unsafe fn borrow_counted<'input>(
    pointer: *const u16,
    argument: &'static str,
) -> XllResult<&'input [u16]> {
    if pointer.is_null() {
        return Err(XllError::input(argument, InputError::NullPointer));
    }
    if !pointer.is_aligned() {
        return Err(XllError::input(
            argument,
            InputError::Malformed("misaligned string pointer"),
        ));
    }
    // SAFETY: the caller guarantees the aligned count unit is readable.
    let length = usize::from(unsafe { *pointer });
    if length > EXCEL_STRING_LIMIT {
        return Err(XllError::input(
            argument,
            InputError::TooLarge {
                limit: EXCEL_STRING_LIMIT,
                actual: length,
            },
        ));
    }
    // SAFETY: the caller guarantees the complete counted allocation is live.
    let data = unsafe { pointer.add(1) };
    // SAFETY: the payload contains exactly the initialized units just counted.
    Ok(unsafe { std::slice::from_raw_parts(data, length) })
}

/// Borrows the payload of Excel's counted UTF-16 representation (`D%` or `Q`)
/// as a WTF-16 [`XlStr`](crate::text::XlStr) without scanning or copying.
///
/// # Safety
/// A non-null, aligned `pointer` must point to a readable count followed by
/// that many initialized UTF-16 units, live and immutable for `'input`.
#[allow(unsafe_code, reason = "borrows Excel-owned counted UTF-16 input")]
pub(crate) unsafe fn borrow_counted_xl_str<'input>(
    pointer: *const u16,
    argument: &'static str,
) -> XllResult<&'input crate::text::XlStr> {
    // SAFETY: caller upholds `borrow_counted`'s live counted-string contract.
    let units = unsafe { borrow_counted(pointer, argument) }?;
    Ok(crate::text::XlStr::from_utf16(units))
}

pub(crate) fn checked_utf16_len(
    text: &str,
    argument: &'static str,
    limit: usize,
) -> XllResult<usize> {
    let length = xlfn_common::utf16_code_units(text);
    if length > limit {
        return Err(XllError::input(
            argument,
            InputError::TooLarge {
                limit,
                actual: length,
            },
        ));
    }
    Ok(length)
}

/// Validates that `text` fits within `limit` UTF-16 code units in O(1).
#[cfg(any(test, feature = "rtd", feature = "handles"))]
#[inline]
pub(crate) fn validate_xl_str_limit(
    text: &crate::text::XlStr,
    argument: &'static str,
    limit: usize,
) -> XllResult<()> {
    let actual = text.len();
    if actual > limit {
        return Err(XllError::input(
            argument,
            InputError::TooLarge { limit, actual },
        ));
    }
    Ok(())
}

/// Compares UTF-16 code units using the same ASCII-only folding as
/// `str::eq_ignore_ascii_case`, without first allocating a UTF-8 `String`.
#[doc(hidden)]
#[inline]
pub fn utf16_eq_ignore_ascii_case(left: &[u16], right: &[u16]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(&left, &right)| fold_ascii(left) == fold_ascii(right))
}

#[inline]
const fn fold_ascii(unit: u16) -> u16 {
    match unit {
        0x41..=0x5a => unit + (0x61 - 0x41),
        _ => unit,
    }
}

pub(crate) fn encode_counted(
    text: &str,
    argument: &'static str,
    limit: usize,
) -> XllResult<SmallVec<[u16; INLINE_UTF16_CAPACITY]>> {
    let (capacity, ascii) = counted_capacity(text, argument, limit)?;
    let mut units = SmallVec::with_capacity(capacity);
    write_counted(text, capacity, ascii, &mut units);
    Ok(units)
}

/// Re-encodes a counted string into caller-owned scratch. Invalid input leaves
/// the previous payload unchanged; successful shorter input retains capacity.
pub(crate) fn encode_counted_into(
    text: &str,
    argument: &'static str,
    limit: usize,
    units: &mut SmallVec<[u16; INLINE_UTF16_CAPACITY]>,
) -> XllResult<()> {
    let (capacity, ascii) = counted_capacity(text, argument, limit)?;
    units.clear();
    units.reserve(capacity);
    write_counted(text, capacity, ascii, units);
    Ok(())
}

#[inline]
fn counted_capacity(text: &str, argument: &'static str, limit: usize) -> XllResult<(usize, bool)> {
    let limit = limit.min(usize::from(u16::MAX));
    if text.len() < INLINE_UTF16_CAPACITY && text.len() <= limit {
        // UTF-16 length never exceeds UTF-8 length. A short input already
        // proves both limits without decoding Unicode just to count it.
        Ok((text.len() + 1, text.is_ascii()))
    } else {
        // Exact code-unit capacity avoids spilling a Unicode string that fits
        // inline. Neither scratch nor fresh output is changed on rejection.
        let length = checked_utf16_len(text, argument, limit)?;
        Ok((length + 1, text.len() == length))
    }
}

#[allow(
    unsafe_code,
    reason = "initializes checked-capacity UTF-16 storage before publishing its length"
)]
#[inline]
fn write_counted(
    text: &str,
    capacity: usize,
    ascii: bool,
    units: &mut SmallVec<[u16; INLINE_UTF16_CAPACITY]>,
) {
    debug_assert!(units.is_empty() && units.capacity() >= capacity);
    if ascii {
        let len = text.len();
        let pointer = units.as_mut_ptr().cast::<MaybeUninit<u16>>();
        // SAFETY: units is empty with capacity >= len + 1; no other references exist.
        let spare = unsafe { std::slice::from_raw_parts_mut(pointer, len + 1) };
        spare[0].write(len as u16);
        for (dst, &byte) in spare[1..].iter_mut().zip(text.as_bytes()) {
            dst.write(u16::from(byte));
        }
        // SAFETY: the prefix and all ASCII payload units were just initialized.
        unsafe { units.set_len(len + 1) };
    } else if text.len() == (capacity - 1) * 3 {
        // Only the exact-count path can satisfy this for non-empty text.
        // Three UTF-8 bytes per UTF-16 unit is the maximum; equality means
        // every scalar is a three-byte BMP scalar, never a surrogate pair.
        let pointer = units.as_mut_ptr().cast::<MaybeUninit<u16>>();
        // SAFETY: units is empty with capacity >= capacity; no other references exist.
        let spare = unsafe { std::slice::from_raw_parts_mut(pointer, capacity) };
        spare[0].write((capacity - 1) as u16);
        for (dst, unit) in spare[1..]
            .iter_mut()
            .zip(xlfn_common::fixed_bmp_units(text))
        {
            dst.write(unit);
        }
        // SAFETY: the prefix and all BMP payload units were just initialized.
        unsafe { units.set_len(capacity) };
    } else {
        let pointer = units.as_mut_ptr();
        let mut initialized = 1;
        for unit in text.encode_utf16() {
            // SAFETY: capacity is either the exact UTF-16 length + 1 or a
            // proven UTF-8 upper bound. The encoder cannot exceed it, and
            // this owner is not moved or reallocated during initialization.
            unsafe { pointer.wrapping_add(initialized).write(unit) };
            initialized += 1;
        }
        // SAFETY: every payload unit is initialized above, the count fits
        // u16 after validation, and length is published only after the prefix
        // is initialized. No external references have been created yet.
        unsafe { pointer.write((initialized - 1) as u16) };
        // SAFETY: the prefix and all payload units are initialized, and the
        // final length is within the capacity bound established above.
        unsafe { units.set_len(initialized) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    proptest::proptest! {
        #[test]
        fn counted_length_matches_standard_unicode_encoding(text in ".{0,256}") {
            proptest::prop_assert_eq!(
                checked_utf16_len(&text, "test", usize::MAX).unwrap(),
                text.encode_utf16().count(),
            );
        }

        #[test]
        fn counted_encoding_matches_standard_unicode_encoding(text in ".{0,512}") {
            let expected = text.encode_utf16().collect::<Vec<_>>();
            let actual = encode_counted(&text, "test", EXCEL_STRING_LIMIT).unwrap();
            proptest::prop_assert_eq!(usize::from(actual[0]), expected.len());
            proptest::prop_assert_eq!(&actual[1..], expected);
            let borrowed = crate::text::XlStr::from_utf16(&actual[1..]);
            proptest::prop_assert_eq!(borrowed.try_to_string().unwrap(), text);
        }
    }

    #[test]
    fn counted_encoder_reuses_capacity_and_keeps_previous_value_on_error() {
        let mut units = SmallVec::new();
        let long = "説".repeat(100);
        encode_counted_into(&long, "test", EXCEL_STRING_LIMIT, &mut units).unwrap();
        let allocation = units.as_ptr();
        let saved = units.clone();
        assert!(units.spilled());
        assert!(encode_counted_into("long", "test", 3, &mut units).is_err());
        assert_eq!(units, saved);
        for text in ["", "試", "💡Ａ", "ASCII", &long] {
            encode_counted_into(text, "test", EXCEL_STRING_LIMIT, &mut units).unwrap();
            assert_eq!(
                units,
                encode_counted(text, "test", EXCEL_STRING_LIMIT).unwrap()
            );
            assert_eq!(units.as_ptr(), allocation);
        }
    }

    #[test]
    fn miri_counted_unicode_encoding_crosses_inline_and_spilled_boundaries() {
        for repetitions in [0, 1, 7, 12, 13, 63, 64, 65] {
            let text = "aé日💡".repeat(repetitions);
            let expected = text.encode_utf16().collect::<Vec<_>>();
            let actual = encode_counted(&text, "test", EXCEL_STRING_LIMIT).unwrap();
            assert_eq!(usize::from(actual[0]), expected.len());
            assert_eq!(&actual[1..], expected);
        }
    }

    #[test]
    fn miri_counted_three_byte_bmp_preserves_prefix_and_units() {
        let scalars = ['\u{0800}', '\u{d7ff}', '\u{e000}', '\u{fffe}', '日'];
        for len in [21, 22, 63, 64, 65, 256] {
            let text: String = scalars.into_iter().cycle().take(len).collect();
            let units = encode_counted(&text, "test", EXCEL_STRING_LIMIT).unwrap();
            assert_eq!(usize::from(units[0]), len);
            assert!(units[1..].iter().copied().eq(text.encode_utf16()));
            assert_eq!(units.spilled(), len >= INLINE_UTF16_CAPACITY);
        }
    }

    #[test]
    fn counted_encoding_preserves_length_limits() {
        for text in ["x".repeat(32_767), "あ".repeat(32_767), "💡".repeat(16_383)] {
            let encoded = encode_counted(&text, "test", EXCEL_STRING_LIMIT).unwrap();
            assert_eq!(usize::from(encoded[0]), text.encode_utf16().count());
            assert_eq!(encoded.len(), usize::from(encoded[0]) + 1);
        }
        for text in ["x".repeat(32_768), "あ".repeat(32_768), "💡".repeat(16_384)] {
            assert!(matches!(
                (encode_counted(&text, "test", EXCEL_STRING_LIMIT))
                    .as_ref()
                    .map_err(crate::error::construct::view),
                Err(crate::error::construct::ErrorView::Input {
                    argument: "test",
                    reason: InputError::TooLarge {
                        limit: 32_767,
                        actual: 32_768
                    },
                }),
            ));
        }
        assert!(matches!(
            (encode_counted(&"x".repeat(65_536), "test", usize::MAX))
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                reason: InputError::TooLarge {
                    limit: 65_535,
                    actual: 65_536
                },
                ..
            }),
        ));
    }

    #[test]
    fn counted_encoding_sizes_inline_storage_in_utf16_units() {
        let encoded = encode_counted(
            "日本語日本語日本語日本語日本語日本語日本語日本語",
            "test",
            32_767,
        )
        .unwrap();
        assert_eq!(encoded.len(), 25);
        assert!(!encoded.spilled());
    }

    #[test]
    fn utf16_ascii_case_folding_matches_without_decoding() {
        assert!(utf16_eq_ignore_ascii_case(
            &[
                b'L' as u16,
                b'i' as u16,
                b'n' as u16,
                b'e' as u16,
                b'a' as u16,
                b'r' as u16
            ],
            &[
                b'l' as u16,
                b'i' as u16,
                b'n' as u16,
                b'e' as u16,
                b'a' as u16,
                b'r' as u16
            ],
        ));
        assert!(!utf16_eq_ignore_ascii_case(
            &[
                b'L' as u16,
                b'i' as u16,
                b'n' as u16,
                b'e' as u16,
                b'a' as u16,
                b'r' as u16
            ],
            &[b'l' as u16, b'o' as u16, b'g' as u16],
        ));
        assert!(utf16_eq_ignore_ascii_case(&[0x00e9], &[0x00e9]));
        assert!(!utf16_eq_ignore_ascii_case(&[0x00e9], &[0x00c9]));
    }

    #[test]
    fn validate_xl_str_limit_enforces_code_unit_cap() {
        let at_limit = crate::text::XlString::repeat_unit(0xd800, EXCEL_STRING_LIMIT);
        assert!(validate_xl_str_limit(&at_limit, "test", EXCEL_STRING_LIMIT).is_ok());
        let over_limit = crate::text::XlString::repeat_unit(0xd800, EXCEL_STRING_LIMIT + 1);
        assert!(matches!(
            validate_xl_str_limit(&over_limit, "test", EXCEL_STRING_LIMIT)
                .as_ref()
                .map_err(crate::error::construct::view),
            Err(crate::error::construct::ErrorView::Input {
                reason: InputError::TooLarge {
                    limit: 32_767,
                    actual: 32_768
                },
                ..
            })
        ));
    }
}
