//! WTF-16 Excel string types (`XlStr` and `XlString`) and compile-time UTF-16 encoding.
//!
//! Excel stores worksheet strings, `D%` native arguments, and COM `BSTR` values
//! as sequences of 16-bit code units that may contain unpaired surrogates
//! (WTF-16). `XlStr` borrows those code units directly with zero copying and no
//! admission scan; `XlString` owns an arbitrary WTF-16 buffer. Excel's 32,767
//! code-unit limit is enforced in O(1) at ABI and RTD boundaries rather than
//! making construction or concatenation fallible.

use std::borrow::{Borrow, BorrowMut, Cow};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::slice::SliceIndex;

/// Error returned when converting a WTF-16 [`XlStr`] containing an unpaired
/// surrogate into strict UTF-8.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Utf16DecodeError {
    unpaired_surrogate: u16,
    unit_index: usize,
}

impl Utf16DecodeError {
    /// Returns the unpaired UTF-16 surrogate code unit (`0xD800..=0xDFFF`).
    #[must_use]
    pub const fn unpaired_surrogate(self) -> u16 {
        self.unpaired_surrogate
    }

    /// Returns the zero-based UTF-16 code-unit index of the unpaired surrogate.
    #[must_use]
    pub const fn unit_index(self) -> usize {
        self.unit_index
    }
}

impl fmt::Display for Utf16DecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unpaired UTF-16 surrogate 0x{:04X} at code unit {}",
            self.unpaired_surrogate, self.unit_index
        )
    }
}

impl std::error::Error for Utf16DecodeError {}

/// A borrowed Excel WTF-16 string slice.
///
/// `XlStr` is `#[repr(transparent)]` over `[u16]` and imposes no surrogate
/// validity or length restrictions. Borrowing Excel's counted UTF-16 buffers
/// requires neither allocation nor scanning.
#[repr(transparent)]
#[derive(Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct XlStr([u16]);

impl XlStr {
    /// Wraps a slice of WTF-16 code units without copying or scanning.
    #[must_use]
    #[inline]
    pub const fn from_utf16(units: &[u16]) -> &Self {
        let pointer = std::ptr::from_ref(units) as *const Self;
        // SAFETY: `XlStr` is `#[repr(transparent)]` over `[u16]` and imposes no
        // extra validity invariants beyond `[u16]`.
        unsafe { &*pointer }
    }

    /// Mutably wraps a slice of WTF-16 code units without copying or scanning.
    #[must_use]
    #[inline]
    pub fn from_utf16_mut(units: &mut [u16]) -> &mut Self {
        let pointer = std::ptr::from_mut(units) as *mut Self;
        // SAFETY: `XlStr` is `#[repr(transparent)]` over `[u16]` and preserves
        // the exclusive borrow's lifetime and provenance.
        unsafe { &mut *pointer }
    }

    /// Returns a shared reference to the empty WTF-16 string.
    #[must_use]
    #[inline]
    pub const fn empty() -> &'static Self {
        Self::from_utf16(&[])
    }

    /// Returns the underlying WTF-16 code units.
    #[must_use]
    #[inline]
    pub const fn as_utf16(&self) -> &[u16] {
        &self.0
    }

    /// Returns a mutable slice over the underlying WTF-16 code units.
    #[must_use]
    #[inline]
    pub fn as_utf16_mut(&mut self) -> &mut [u16] {
        &mut self.0
    }

    /// Returns the number of UTF-16 code units.
    #[must_use]
    #[inline]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if this string contains zero UTF-16 code units.
    #[must_use]
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns the size of the UTF-16 payload in bytes (`len() * 2`).
    #[must_use]
    #[inline]
    pub const fn utf16_byte_len(&self) -> usize {
        std::mem::size_of_val(&self.0)
    }

    /// Iterates over decoded Unicode scalar values, yielding `Err` for unpaired surrogates.
    #[inline]
    pub fn chars(&self) -> std::char::DecodeUtf16<std::iter::Copied<std::slice::Iter<'_, u16>>> {
        char::decode_utf16(self.0.iter().copied())
    }

    /// Converts this WTF-16 string into an owned UTF-8 [`String`], rejecting unpaired surrogates.
    pub fn try_to_string(&self) -> Result<String, Utf16DecodeError> {
        let units = &self.0;
        if units.is_empty() {
            return Ok(String::new());
        }
        // OR-reduce independent chunks so long ASCII strings vectorize,
        // but switch promptly to the full decoder for non-ASCII input.
        if units
            .chunks(64)
            .all(|part| part.iter().copied().fold(0_u16, |bits, unit| bits | unit) < 0x80)
        {
            let bytes = units.iter().map(|&unit| unit as u8).collect();
            // SAFETY: the reduction proves that all units are ASCII.
            return Ok(unsafe { String::from_utf8_unchecked(bytes) });
        }
        // Each half of a valid surrogate pair contributes two UTF-8 bytes.
        let utf8_bound = units
            .iter()
            .map(|&unit| {
                1 + usize::from(unit >= 0x80) + usize::from(unit >= 0x800)
                    - usize::from((0xd800..=0xdfff).contains(&unit))
            })
            .sum();
        let mut out = String::with_capacity(utf8_bound);
        let mut index = 0_usize;
        while index < units.len() {
            let unit = units[index];
            if (0xd800..=0xdbff).contains(&unit) {
                let Some(&low) = units.get(index + 1) else {
                    return Err(Utf16DecodeError {
                        unpaired_surrogate: unit,
                        unit_index: index,
                    });
                };
                if !(0xdc00..=0xdfff).contains(&low) {
                    return Err(Utf16DecodeError {
                        unpaired_surrogate: unit,
                        unit_index: index,
                    });
                }
                let code_point =
                    0x1_0000 + ((u32::from(unit - 0xd800) << 10) | u32::from(low - 0xdc00));
                // SAFETY: valid high+low surrogate pair always produces `0x10000..=0x10FFFF`.
                let scalar = unsafe { char::from_u32_unchecked(code_point) };
                out.push(scalar);
                index += 2;
            } else if (0xdc00..=0xdfff).contains(&unit) {
                return Err(Utf16DecodeError {
                    unpaired_surrogate: unit,
                    unit_index: index,
                });
            } else {
                // SAFETY: non-surrogate 16-bit code units are valid Unicode scalar values.
                let scalar = unsafe { char::from_u32_unchecked(u32::from(unit)) };
                out.push(scalar);
                index += 1;
            }
        }
        Ok(out)
    }

    /// Converts this WTF-16 string into UTF-8, replacing unpaired surrogates with U+FFFD.
    #[must_use]
    pub fn to_string_lossy(&self) -> String {
        String::from_utf16_lossy(&self.0)
    }

    /// Compares this WTF-16 string against a UTF-8 `&str` without allocating.
    ///
    /// Returns `false` if this string contains any unpaired surrogate.
    #[must_use]
    #[inline]
    pub fn eq_str(&self, other: &str) -> bool {
        if other.is_ascii() {
            self.0.len() == other.len()
                && self
                    .0
                    .iter()
                    .zip(other.as_bytes())
                    .all(|(&unit, &byte)| unit == u16::from(byte))
        } else {
            self.0.iter().copied().eq(other.encode_utf16())
        }
    }

    /// Compares two WTF-16 strings using ASCII-only case folding.
    #[must_use]
    #[inline]
    pub fn eq_ignore_ascii_case(&self, other: &Self) -> bool {
        self.0.len() == other.0.len()
            && self
                .0
                .iter()
                .zip(&other.0)
                .all(|(&left, &right)| fold_ascii(left) == fold_ascii(right))
    }

    /// Compares this WTF-16 string against a UTF-8 `&str` using ASCII-only case folding
    /// without allocating.
    #[must_use]
    #[inline]
    pub fn eq_ignore_ascii_case_str(&self, other: &str) -> bool {
        if other.is_ascii() {
            self.0.len() == other.len()
                && self
                    .0
                    .iter()
                    .zip(other.as_bytes())
                    .all(|(&unit, &byte)| fold_ascii(unit) == fold_ascii(u16::from(byte)))
        } else {
            let mut units = self.0.iter().copied();
            for expected in other.encode_utf16() {
                let Some(actual) = units.next() else {
                    return false;
                };
                if fold_ascii(actual) != fold_ascii(expected) {
                    return false;
                }
            }
            units.next().is_none()
        }
    }

    /// Returns `true` if `self` starts with the given WTF-16 prefix.
    #[must_use]
    #[inline]
    pub fn starts_with(&self, prefix: &Self) -> bool {
        self.0.starts_with(&prefix.0)
    }

    /// Returns `true` if `self` ends with the given WTF-16 suffix.
    #[must_use]
    #[inline]
    pub fn ends_with(&self, suffix: &Self) -> bool {
        self.0.ends_with(&suffix.0)
    }

    /// Returns a subslice with the given WTF-16 prefix removed.
    #[must_use]
    #[inline]
    pub fn strip_prefix(&self, prefix: &Self) -> Option<&Self> {
        self.0.strip_prefix(&prefix.0).map(Self::from_utf16)
    }

    /// Returns a subslice with the given WTF-16 suffix removed.
    #[must_use]
    #[inline]
    pub fn strip_suffix(&self, suffix: &Self) -> Option<&Self> {
        self.0.strip_suffix(&suffix.0).map(Self::from_utf16)
    }

    /// Slices by UTF-16 code-unit range, returning `None` if out of bounds.
    #[must_use]
    #[inline]
    pub fn get<I: SliceIndex<[u16], Output = [u16]>>(&self, index: I) -> Option<&Self> {
        self.0.get(index).map(Self::from_utf16)
    }

    /// Copies this WTF-16 slice into a boxed [`XlStr`].
    #[must_use]
    pub fn to_boxed(&self) -> Box<Self> {
        boxed_xl_str_from_boxed_slice(self.0.into())
    }
}

#[inline]
const fn fold_ascii(unit: u16) -> u16 {
    match unit {
        0x41..=0x5a => unit + (0x61 - 0x41),
        _ => unit,
    }
}

fn boxed_xl_str_from_boxed_slice(slice: Box<[u16]>) -> Box<XlStr> {
    let raw = Box::into_raw(slice) as *mut XlStr;
    // SAFETY: `XlStr` is `#[repr(transparent)]` over `[u16]`, so `Box<[u16]>` and
    // `Box<XlStr>` have identical allocation layouts and fat-pointer metadata.
    unsafe { Box::from_raw(raw) }
}

fn boxed_slice_from_boxed_xl_str(text: Box<XlStr>) -> Box<[u16]> {
    let raw = Box::into_raw(text) as *mut [u16];
    // SAFETY: `XlStr` is `#[repr(transparent)]` over `[u16]`, so `Box<XlStr>` and
    // `Box<[u16]>` have identical allocation layouts and fat-pointer metadata.
    unsafe { Box::from_raw(raw) }
}

impl fmt::Debug for XlStr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("\"")?;
        for decoded in self.chars() {
            match decoded {
                Ok(ch) => {
                    for escaped in ch.escape_debug() {
                        fmt::Write::write_char(formatter, escaped)?;
                    }
                }
                Err(error) => {
                    write!(formatter, "\\u{{{:X}}}", error.unpaired_surrogate())?;
                }
            }
        }
        formatter.write_str("\"")
    }
}

/// Formats lossily for display, replacing any unpaired surrogates with U+FFFD.
///
/// Use [`XlStr::try_to_string`] when unpaired surrogates must be rejected.
impl fmt::Display for XlStr {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        for decoded in self.chars() {
            let ch = decoded.unwrap_or(char::REPLACEMENT_CHARACTER);
            fmt::Write::write_char(formatter, ch)?;
        }
        Ok(())
    }
}

impl Default for &XlStr {
    #[inline]
    fn default() -> Self {
        XlStr::empty()
    }
}

impl Default for Box<XlStr> {
    #[inline]
    fn default() -> Self {
        XlStr::empty().to_boxed()
    }
}

impl Clone for Box<XlStr> {
    fn clone(&self) -> Self {
        (**self).to_boxed()
    }
}

impl ToOwned for XlStr {
    type Owned = XlString;

    #[inline]
    fn to_owned(&self) -> Self::Owned {
        XlString::from_utf16_slice(&self.0)
    }

    fn clone_into(&self, target: &mut Self::Owned) {
        target.0.clear();
        target.0.extend_from_slice(&self.0);
    }
}

impl AsRef<[u16]> for XlStr {
    #[inline]
    fn as_ref(&self) -> &[u16] {
        &self.0
    }
}

impl AsRef<XlStr> for XlStr {
    #[inline]
    fn as_ref(&self) -> &XlStr {
        self
    }
}

impl From<&XlStr> for Box<XlStr> {
    #[inline]
    fn from(value: &XlStr) -> Self {
        value.to_boxed()
    }
}

impl From<Box<[u16]>> for Box<XlStr> {
    #[inline]
    fn from(value: Box<[u16]>) -> Self {
        boxed_xl_str_from_boxed_slice(value)
    }
}

impl From<Box<XlStr>> for Box<[u16]> {
    #[inline]
    fn from(value: Box<XlStr>) -> Self {
        boxed_slice_from_boxed_xl_str(value)
    }
}

impl PartialEq<str> for XlStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.eq_str(other)
    }
}

impl PartialEq<&str> for XlStr {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.eq_str(other)
    }
}

impl PartialEq<String> for XlStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.eq_str(other.as_str())
    }
}

impl PartialEq<XlStr> for str {
    #[inline]
    fn eq(&self, other: &XlStr) -> bool {
        other.eq_str(self)
    }
}

impl PartialEq<&XlStr> for str {
    #[inline]
    fn eq(&self, other: &&XlStr) -> bool {
        other.eq_str(self)
    }
}

impl PartialEq<XlStr> for &str {
    #[inline]
    fn eq(&self, other: &XlStr) -> bool {
        other.eq_str(self)
    }
}

impl PartialEq<str> for &XlStr {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.eq_str(other)
    }
}

impl PartialEq<String> for &XlStr {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.eq_str(other.as_str())
    }
}

impl PartialEq<XlStr> for String {
    #[inline]
    fn eq(&self, other: &XlStr) -> bool {
        other.eq_str(self.as_str())
    }
}

impl PartialEq<&XlStr> for String {
    #[inline]
    fn eq(&self, other: &&XlStr) -> bool {
        other.eq_str(self.as_str())
    }
}

impl PartialEq<XlString> for XlStr {
    #[inline]
    fn eq(&self, other: &XlString) -> bool {
        self == other.as_xl_str()
    }
}

impl PartialEq<XlString> for &XlStr {
    #[inline]
    fn eq(&self, other: &XlString) -> bool {
        *self == other.as_xl_str()
    }
}

impl PartialEq<Cow<'_, XlStr>> for XlStr {
    #[inline]
    fn eq(&self, other: &Cow<'_, XlStr>) -> bool {
        self == other.as_ref()
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for XlStr {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let utf8 = self.try_to_string().map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(&utf8)
    }
}

/// An owned Excel WTF-16 string.
///
/// `XlString` stores arbitrary UTF-16 code units, including unpaired surrogates.
/// Construction and mutation are infallible; Excel's 32,767 code-unit ceiling is
/// validated in O(1) when values cross into Excel ABI or RTD storage.
#[derive(Clone, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct XlString(Vec<u16>);

impl XlString {
    /// Creates an empty owned WTF-16 string without allocating.
    #[must_use]
    #[inline]
    pub const fn new() -> Self {
        Self(Vec::new())
    }

    /// Creates an empty string with preallocated capacity in UTF-16 code units.
    #[must_use]
    #[inline]
    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Wraps an owned `Vec<u16>` of WTF-16 code units without copying or scanning.
    #[must_use]
    #[inline]
    pub const fn from_utf16(units: Vec<u16>) -> Self {
        Self(units)
    }

    /// Copies a WTF-16 slice into a new owned `XlString`.
    #[must_use]
    #[inline]
    pub fn from_utf16_slice(units: &[u16]) -> Self {
        Self(units.to_vec())
    }

    /// Encodes a UTF-8 `&str` into an owned WTF-16 `XlString`.
    #[must_use]
    pub fn from_str_utf8(text: &str) -> Self {
        if text.is_empty() {
            return Self::new();
        }
        let units = crate::utf16_code_units(text);
        let mut out = Self::with_capacity(units);
        out.push_utf8_units(text, units);
        out
    }

    /// Creates a string by repeating one UTF-16 code unit `count` times.
    #[must_use]
    pub fn repeat_unit(unit: u16, count: usize) -> Self {
        Self(vec![unit; count])
    }

    /// Creates a string by repeating a WTF-16 slice `count` times.
    #[must_use]
    pub fn repeat_xl_str(text: &XlStr, count: usize) -> Self {
        Self(text.as_utf16().repeat(count))
    }

    /// Borrows this string as an [`XlStr`].
    #[must_use]
    #[inline]
    pub fn as_xl_str(&self) -> &XlStr {
        XlStr::from_utf16(&self.0)
    }

    /// Mutably borrows this string as an [`XlStr`].
    #[must_use]
    #[inline]
    pub fn as_xl_str_mut(&mut self) -> &mut XlStr {
        XlStr::from_utf16_mut(&mut self.0)
    }

    /// Returns the allocated capacity in UTF-16 code units.
    #[must_use]
    #[inline]
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Reserves capacity for at least `additional` more UTF-16 code units.
    #[inline]
    pub fn reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }

    /// Truncates the string to length zero while keeping its capacity.
    #[inline]
    pub fn clear(&mut self) {
        self.0.clear();
    }

    /// Shortens the string to at most `new_len` UTF-16 code units.
    #[inline]
    pub fn truncate(&mut self, new_len: usize) {
        self.0.truncate(new_len);
    }

    /// Appends one raw WTF-16 code unit.
    #[inline]
    pub fn push_unit(&mut self, unit: u16) {
        self.0.push(unit);
    }

    /// Appends one Unicode scalar value encoded as one or two UTF-16 code units.
    #[inline]
    pub fn push_char(&mut self, ch: char) {
        let mut buf = [0_u16; 2];
        self.0.extend_from_slice(ch.encode_utf16(&mut buf));
    }

    /// Appends a borrowed WTF-16 slice.
    #[inline]
    pub fn push_xl_str(&mut self, text: &XlStr) {
        self.0.extend_from_slice(text.as_utf16());
    }

    /// Appends a UTF-8 `&str`, encoding it into UTF-16 code units.
    pub fn push_str(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.push_utf8_units(text, crate::utf16_code_units(text));
    }

    fn push_utf8_units(&mut self, text: &str, units_len: usize) {
        self.0.reserve(units_len);
        if text.len() == units_len {
            self.0.extend(text.as_bytes().iter().map(|&b| u16::from(b)));
        } else if text.len() == units_len * 3 {
            self.0.extend(crate::fixed_bmp_units(text));
        } else {
            let start = self.0.len();
            let mut encoded = text.encode_utf16();
            for slot in &mut self.0.spare_capacity_mut()[..units_len] {
                slot.write(encoded.next().expect("precounted UTF-16 length"));
            }
            debug_assert!(encoded.next().is_none());
            // SAFETY: reserve made this much spare capacity available and
            // each slot above was initialized before the length is changed.
            unsafe { self.0.set_len(start + units_len) };
        }
    }

    /// Shrinks the backing allocation to fit the current length.
    #[inline]
    pub fn shrink_to_fit(&mut self) {
        self.0.shrink_to_fit();
    }

    /// Consumes this string and returns its underlying `Vec<u16>`.
    #[must_use]
    #[inline]
    pub fn into_utf16_vec(self) -> Vec<u16> {
        self.0
    }

    /// Converts this string into a boxed [`XlStr`], dropping spare capacity.
    #[must_use]
    #[inline]
    pub fn into_boxed_xl_str(self) -> Box<XlStr> {
        boxed_xl_str_from_boxed_slice(self.0.into_boxed_slice())
    }
}

impl Deref for XlString {
    type Target = XlStr;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.as_xl_str()
    }
}

impl DerefMut for XlString {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.as_xl_str_mut()
    }
}

impl Borrow<XlStr> for XlString {
    #[inline]
    fn borrow(&self) -> &XlStr {
        self.as_xl_str()
    }
}

impl BorrowMut<XlStr> for XlString {
    #[inline]
    fn borrow_mut(&mut self) -> &mut XlStr {
        self.as_xl_str_mut()
    }
}

impl AsRef<XlStr> for XlString {
    #[inline]
    fn as_ref(&self) -> &XlStr {
        self.as_xl_str()
    }
}

impl AsRef<[u16]> for XlString {
    #[inline]
    fn as_ref(&self) -> &[u16] {
        &self.0
    }
}

impl fmt::Debug for XlString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_xl_str(), formatter)
    }
}

impl fmt::Display for XlString {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_xl_str(), formatter)
    }
}

impl fmt::Write for XlString {
    #[inline]
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.push_str(text);
        Ok(())
    }

    #[inline]
    fn write_char(&mut self, ch: char) -> fmt::Result {
        self.push_char(ch);
        Ok(())
    }
}

impl From<&str> for XlString {
    #[inline]
    fn from(value: &str) -> Self {
        Self::from_str_utf8(value)
    }
}

impl From<String> for XlString {
    #[inline]
    fn from(value: String) -> Self {
        Self::from_str_utf8(&value)
    }
}

impl From<&String> for XlString {
    #[inline]
    fn from(value: &String) -> Self {
        Self::from_str_utf8(value)
    }
}

impl From<&XlStr> for XlString {
    #[inline]
    fn from(value: &XlStr) -> Self {
        Self::from_utf16_slice(value.as_utf16())
    }
}

impl From<Vec<u16>> for XlString {
    #[inline]
    fn from(value: Vec<u16>) -> Self {
        Self::from_utf16(value)
    }
}

impl From<&[u16]> for XlString {
    #[inline]
    fn from(value: &[u16]) -> Self {
        Self::from_utf16_slice(value)
    }
}

impl From<Box<XlStr>> for XlString {
    #[inline]
    fn from(value: Box<XlStr>) -> Self {
        Self(boxed_slice_from_boxed_xl_str(value).into_vec())
    }
}

impl From<XlString> for Box<XlStr> {
    #[inline]
    fn from(value: XlString) -> Self {
        value.into_boxed_xl_str()
    }
}

impl From<Cow<'_, XlStr>> for XlString {
    #[inline]
    fn from(value: Cow<'_, XlStr>) -> Self {
        value.into_owned()
    }
}

impl<'a> From<&'a XlStr> for Cow<'a, XlStr> {
    #[inline]
    fn from(value: &'a XlStr) -> Self {
        Cow::Borrowed(value)
    }
}

impl From<XlString> for Cow<'_, XlStr> {
    #[inline]
    fn from(value: XlString) -> Self {
        Cow::Owned(value)
    }
}

impl TryFrom<XlString> for String {
    type Error = Utf16DecodeError;

    #[inline]
    fn try_from(value: XlString) -> Result<Self, Self::Error> {
        value.try_to_string()
    }
}

impl TryFrom<&XlStr> for String {
    type Error = Utf16DecodeError;

    #[inline]
    fn try_from(value: &XlStr) -> Result<Self, Self::Error> {
        value.try_to_string()
    }
}

impl FromIterator<u16> for XlString {
    fn from_iter<T: IntoIterator<Item = u16>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl FromIterator<char> for XlString {
    fn from_iter<T: IntoIterator<Item = char>>(iter: T) -> Self {
        let mut out = Self::new();
        out.extend(iter);
        out
    }
}

impl Extend<u16> for XlString {
    fn extend<T: IntoIterator<Item = u16>>(&mut self, iter: T) {
        self.0.extend(iter);
    }
}

impl Extend<char> for XlString {
    fn extend<T: IntoIterator<Item = char>>(&mut self, iter: T) {
        for ch in iter {
            self.push_char(ch);
        }
    }
}

impl PartialEq<XlStr> for XlString {
    #[inline]
    fn eq(&self, other: &XlStr) -> bool {
        self.as_xl_str() == other
    }
}

impl PartialEq<&XlStr> for XlString {
    #[inline]
    fn eq(&self, other: &&XlStr) -> bool {
        self.as_xl_str() == *other
    }
}

impl PartialEq<str> for XlString {
    #[inline]
    fn eq(&self, other: &str) -> bool {
        self.as_xl_str().eq_str(other)
    }
}

impl PartialEq<&str> for XlString {
    #[inline]
    fn eq(&self, other: &&str) -> bool {
        self.as_xl_str().eq_str(other)
    }
}

impl PartialEq<String> for XlString {
    #[inline]
    fn eq(&self, other: &String) -> bool {
        self.as_xl_str().eq_str(other.as_str())
    }
}

impl PartialEq<XlString> for str {
    #[inline]
    fn eq(&self, other: &XlString) -> bool {
        other.as_xl_str().eq_str(self)
    }
}

impl PartialEq<XlString> for &str {
    #[inline]
    fn eq(&self, other: &XlString) -> bool {
        other.as_xl_str().eq_str(self)
    }
}

impl PartialEq<XlString> for String {
    #[inline]
    fn eq(&self, other: &XlString) -> bool {
        other.as_xl_str().eq_str(self.as_str())
    }
}

impl PartialEq<Cow<'_, XlStr>> for XlString {
    #[inline]
    fn eq(&self, other: &Cow<'_, XlStr>) -> bool {
        self.as_xl_str() == other.as_ref()
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for XlString {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_xl_str().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for XlString {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct XlStringVisitor;

        impl serde::de::Visitor<'_> for XlStringVisitor {
            type Value = XlString;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a UTF-8 string")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(XlString::from_str_utf8(value))
            }
        }

        deserializer.deserialize_str(XlStringVisitor)
    }
}

/// Computes the exact UTF-16 code-unit length of a UTF-8 string at compile time.
#[doc(hidden)]
#[must_use]
pub const fn utf16_len_const(text: &str) -> usize {
    let bytes = text.as_bytes();
    let mut index = 0;
    let mut len = 0;
    while index < bytes.len() {
        let first = bytes[index];
        if first < 0x80 {
            len += 1;
            index += 1;
        } else if first < 0xe0 {
            len += 1;
            index += 2;
        } else if first < 0xf0 {
            len += 1;
            index += 3;
        } else {
            len += 2;
            index += 4;
        }
    }
    len
}

/// Encodes a UTF-8 string into a fixed-length UTF-16 array at compile time.
#[doc(hidden)]
#[must_use]
pub const fn encode_utf16_const<const N: usize>(text: &str) -> [u16; N] {
    let bytes = text.as_bytes();
    let mut output = [0_u16; N];
    let mut index = 0;
    let mut written = 0;
    while index < bytes.len() {
        let b0 = bytes[index];
        if b0 < 0x80 {
            output[written] = b0 as u16;
            index += 1;
            written += 1;
        } else if b0 < 0xe0 {
            let scalar = (((b0 & 0x1f) as u32) << 6) | ((bytes[index + 1] & 0x3f) as u32);
            output[written] = scalar as u16;
            index += 2;
            written += 1;
        } else if b0 < 0xf0 {
            let scalar = (((b0 & 0x0f) as u32) << 12)
                | (((bytes[index + 1] & 0x3f) as u32) << 6)
                | ((bytes[index + 2] & 0x3f) as u32);
            output[written] = scalar as u16;
            index += 3;
            written += 1;
        } else {
            let scalar = (((b0 & 0x07) as u32) << 18)
                | (((bytes[index + 1] & 0x3f) as u32) << 12)
                | (((bytes[index + 2] & 0x3f) as u32) << 6)
                | ((bytes[index + 3] & 0x3f) as u32);
            let adjusted = scalar - 0x1_0000;
            output[written] = (0xd800 | (adjusted >> 10)) as u16;
            output[written + 1] = (0xdc00 | (adjusted & 0x3ff)) as u16;
            index += 4;
            written += 2;
        }
    }
    assert!(written == N);
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    #[test]
    fn miri_utf8_conversion_respects_chunk_boundaries_and_existing_prefix() {
        for count in [0, 1, 63, 64, 65, 128] {
            for suffix in ["", "日", "a💡é", "\0", "💡日本語😀"] {
                let source = format!("{}{suffix}", "a".repeat(count));
                let mut actual = XlString::from_str_utf8(&source);
                assert_eq!(actual.as_utf16(), source.encode_utf16().collect::<Vec<_>>());
                actual.push_str(&source);
                assert_eq!(actual.try_to_string().unwrap(), source.repeat(2));
            }
        }
    }

    #[test]
    fn miri_xl_str_slice_and_box_round_trip() {
        let mut units = [0x0041_u16, 0xd800, 0x65e5, 0xd83d, 0xdca1];
        let borrowed = XlStr::from_utf16(&units);
        assert_eq!(borrowed.len(), 5);
        assert_eq!(borrowed.utf16_byte_len(), 10);
        assert_eq!(borrowed.as_utf16(), &units);

        let boxed: Box<XlStr> = borrowed.to_boxed();
        let cloned = boxed.clone();
        assert_eq!(boxed.as_utf16(), cloned.as_utf16());

        let owned = XlString::from(cloned);
        assert_eq!(owned.as_xl_str(), borrowed);
        let back_boxed = owned.into_boxed_xl_str();
        assert_eq!(back_boxed.as_utf16(), &units);

        let mutable = XlStr::from_utf16_mut(&mut units);
        mutable.as_utf16_mut()[0] = 0x0042;
        assert_eq!(units[0], 0x0042);
    }

    #[test]
    fn wtf16_preserves_unpaired_surrogates_and_rejects_strict_utf8() {
        let high_only = XlStr::from_utf16(&[b'a' as u16, 0xd800, b'z' as u16]);
        let err = high_only.try_to_string().unwrap_err();
        assert_eq!(err.unpaired_surrogate(), 0xd800);
        assert_eq!(err.unit_index(), 1);
        assert_eq!(high_only.to_string_lossy(), "a\u{FFFD}z");
        assert_eq!(format!("{high_only}"), "a\u{FFFD}z");
        assert_eq!(format!("{high_only:?}"), "\"a\\u{D800}z\"");
        assert_ne!(high_only, "a\u{FFFD}z");

        let trailing_high = XlStr::from_utf16(&[0xd800]);
        assert_eq!(
            trailing_high.try_to_string().unwrap_err(),
            Utf16DecodeError {
                unpaired_surrogate: 0xd800,
                unit_index: 0,
            }
        );

        let low_only = XlStr::from_utf16(&[b'x' as u16, 0xdc00]);
        assert_eq!(
            low_only.try_to_string().unwrap_err(),
            Utf16DecodeError {
                unpaired_surrogate: 0xdc00,
                unit_index: 1,
            }
        );
    }

    #[test]
    fn utf8_and_const_encoding_round_trip() {
        for sample in ["", "ASCII", "a\0z", "é", "日本語", "aé日💡", "🦀🚀"] {
            let owned = XlString::from(sample);
            assert_eq!(owned, sample);
            assert_eq!(sample, owned);
            assert_eq!(owned.as_xl_str(), sample);
            assert_eq!(owned.try_to_string().unwrap(), sample);
            assert!(owned.eq_ignore_ascii_case_str(&sample.to_ascii_uppercase()));
        }

        const SAMPLE: &str = "Ready日本語💡";
        const LEN: usize = utf16_len_const(SAMPLE);
        const UNITS: [u16; LEN] = encode_utf16_const::<LEN>(SAMPLE);
        const CONST_STR: &XlStr = XlStr::from_utf16(&UNITS);
        assert_eq!(CONST_STR, SAMPLE);
        assert_eq!(
            CONST_STR.as_utf16(),
            &SAMPLE.encode_utf16().collect::<Vec<_>>()
        );
    }

    #[test]
    fn xl_string_write_and_collections() {
        let mut s = XlString::new();
        write!(&mut s, "val={} 日💡", 42).unwrap();
        assert_eq!(s, "val=42 日💡");
        assert_eq!(s.try_to_string().unwrap(), "val=42 日💡");
        assert_eq!(XlString::repeat_unit(b'a' as u16, 4), "aaaa");
    }
}
