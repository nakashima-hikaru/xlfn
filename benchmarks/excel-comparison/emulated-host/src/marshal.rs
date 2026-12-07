//! Converts worksheet values to and from the physical forms in the type text.
//!
//! Arguments are built once per thread and reused for every call, as Excel
//! reuses the operands of a cell it recalculates. Results are read the way
//! Excel copies them into a cell: [`digest`] visits every number and string
//! unit without allocating, and [`decode`] builds a [`Value`] for validation.

use std::fmt;

use crate::abi::{
    XLBIT_DLL_FREE, XLBIT_XL_FREE, XLTYPE_BOOL, XLTYPE_ERR, XLTYPE_INT, XLTYPE_MISSING,
    XLTYPE_MULTI, XLTYPE_NIL, XLTYPE_NUM, XLTYPE_STR, XlArray, XlValue, Xloper12,
};
use crate::call::Returned;
use crate::signature::Code;

/// Excel's maximum string length in UTF-16 code units.
const MAX_STRING_UNITS: usize = 32_767;

/// A worksheet value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Number(f64),
    Text(String),
    Boolean(bool),
    Error(i32),
    Blank,
    Array {
        rows: usize,
        columns: usize,
        cells: Vec<Value>,
    },
}

impl Value {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    /// A numeric array in row-major order.
    pub fn numbers(rows: usize, columns: usize, numbers: impl IntoIterator<Item = f64>) -> Self {
        let cells: Vec<_> = numbers.into_iter().map(Self::Number).collect();
        assert_eq!(cells.len(), rows * columns);
        Self::Array {
            rows,
            columns,
            cells,
        }
    }

    fn number(&self) -> Result<f64, String> {
        match *self {
            Self::Number(value) => Ok(value),
            Self::Boolean(value) => Ok(f64::from(u8::from(value))),
            _ => Err(format!("{self} is not a number")),
        }
    }
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(value) => write!(f, "{value}"),
            Self::Text(text) if text.chars().count() > 12 => {
                let head: String = text.chars().take(8).collect();
                write!(f, "{head:?}… ({} units)", text.encode_utf16().count())
            }
            Self::Text(text) => write!(f, "{text:?}"),
            Self::Boolean(value) => write!(f, "{}", if *value { "TRUE" } else { "FALSE" }),
            Self::Error(code) => write!(f, "error {code}"),
            Self::Blank => f.write_str("blank"),
            Self::Array { rows, columns, .. } => write!(f, "{rows}×{columns} array"),
        }
    }
}

fn utf16(text: &str) -> Result<Vec<u16>, String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() > MAX_STRING_UNITS {
        return Err(format!(
            "string of {} units exceeds Excel's limit",
            units.len()
        ));
    }
    Ok(units)
}

fn counted(text: &str) -> Result<Box<[u16]>, String> {
    let units = utf16(text)?;
    let mut buffer = Vec::with_capacity(units.len() + 1);
    buffer.push(units.len() as u16);
    buffer.extend(units);
    Ok(buffer.into_boxed_slice())
}

/// Arguments in their physical form, with the buffers that pointers refer to.
///
/// The buffers are boxed so that moving this value does not move them.
#[derive(Default)]
pub struct Prepared {
    slots: Vec<u64>,
    units: Vec<Box<[u16]>>,
    doubles: Vec<Box<[f64]>>,
    shorts: Vec<Box<[i16]>>,
    integers: Vec<Box<[i32]>>,
    opers: Vec<Box<[Xloper12]>>,
}

impl Prepared {
    pub fn new(codes: &[Code], values: &[Value]) -> Result<Self, String> {
        if codes.len() != values.len() {
            return Err(format!(
                "{} argument(s) given for {} parameter(s)",
                values.len(),
                codes.len()
            ));
        }
        let mut prepared = Self::default();
        for (index, (&code, value)) in codes.iter().zip(values).enumerate() {
            let slot = prepared
                .slot(code, value)
                .map_err(|error| format!("argument {}: {error}", index + 1))?;
            prepared.slots.push(slot);
        }
        Ok(prepared)
    }

    pub fn slots(&self) -> &[u64] {
        &self.slots
    }

    fn slot(&mut self, code: Code, value: &Value) -> Result<u64, String> {
        Ok(match code {
            Code::Boolean => u64::from(value.number()? != 0.0),
            Code::Double => value.number()?.to_bits(),
            // Excel truncates numbers passed to integer parameters.
            Code::Short => (value.number()? as i16) as i64 as u64,
            Code::UnsignedShort => u64::from(value.number()? as u16),
            Code::Integer => (value.number()? as i32) as i64 as u64,
            Code::DoublePointer => {
                let buffer = Box::new([value.number()?]);
                let pointer = buffer.as_ptr() as u64;
                self.doubles.push(buffer);
                pointer
            }
            Code::BooleanPointer | Code::ShortPointer => {
                let number = value.number()?;
                let short = if code == Code::BooleanPointer {
                    i16::from(number != 0.0)
                } else {
                    number as i16
                };
                let buffer = Box::new([short]);
                let pointer = buffer.as_ptr() as u64;
                self.shorts.push(buffer);
                pointer
            }
            Code::IntegerPointer => {
                let buffer = Box::new([value.number()? as i32]);
                let pointer = buffer.as_ptr() as u64;
                self.integers.push(buffer);
                pointer
            }
            Code::NulString | Code::CountedString => {
                let Value::Text(text) = value else {
                    return Err(format!("{value} is not text"));
                };
                let buffer = if code == Code::CountedString {
                    counted(text)?
                } else {
                    let mut units = utf16(text)?;
                    units.push(0);
                    units.into_boxed_slice()
                };
                let pointer = buffer.as_ptr() as u64;
                self.units.push(buffer);
                pointer
            }
            Code::Fp12 => {
                let (rows, columns, numbers) = match value {
                    Value::Array {
                        rows,
                        columns,
                        cells,
                    } => (*rows, *columns, cells.iter().map(Value::number).collect()),
                    scalar => (1, 1, vec![scalar.number()]),
                };
                let mut buffer = Vec::with_capacity(numbers.len() + 1);
                // FP12 starts with two 32-bit dimensions, then the doubles.
                buffer.push(f64::from_bits(
                    u64::from(rows as u32) | (u64::from(columns as u32) << 32),
                ));
                for number in numbers {
                    buffer.push(number?);
                }
                let buffer = buffer.into_boxed_slice();
                let pointer = buffer.as_ptr() as u64;
                self.doubles.push(buffer);
                pointer
            }
            Code::Value | Code::Reference => {
                let oper = self.oper(value)?;
                let buffer = Box::new([oper]);
                let pointer = buffer.as_ptr() as u64;
                self.opers.push(buffer);
                pointer
            }
            Code::AsyncHandle | Code::Void => return Err(format!("cannot pass {code}")),
        })
    }

    fn oper(&mut self, value: &Value) -> Result<Xloper12, String> {
        Ok(match value {
            Value::Number(number) => Xloper12::number(*number),
            Value::Boolean(value) => Xloper12::boolean(*value),
            Value::Error(code) => Xloper12::error(*code),
            Value::Blank => Xloper12::nil(),
            Value::Text(text) => {
                let buffer = counted(text)?;
                let oper = Xloper12 {
                    val: XlValue {
                        str: buffer.as_ptr().cast_mut(),
                    },
                    xltype: XLTYPE_STR,
                };
                self.units.push(buffer);
                oper
            }
            Value::Array {
                rows,
                columns,
                cells,
            } => {
                let elements = cells
                    .iter()
                    .map(|cell| match cell {
                        Value::Array { .. } => Err("nested arrays are not values".to_owned()),
                        cell => self.oper(cell),
                    })
                    .collect::<Result<Vec<_>, _>>()?
                    .into_boxed_slice();
                let oper = Xloper12 {
                    val: XlValue {
                        array: XlArray {
                            values: elements.as_ptr().cast_mut(),
                            rows: *rows as i32,
                            columns: *columns as i32,
                        },
                    },
                    xltype: XLTYPE_MULTI,
                };
                self.opers.push(elements);
                oper
            }
        })
    }
}

/// # Safety
/// `units` must be null or point to a length-prefixed UTF-16 string.
unsafe fn counted_units<'a>(units: *const u16) -> Option<&'a [u16]> {
    if units.is_null() {
        return None;
    }
    // SAFETY: the caller guarantees a length-prefixed buffer.
    unsafe {
        Some(std::slice::from_raw_parts(
            units.add(1),
            usize::from(*units),
        ))
    }
}

/// # Safety
/// `units` must be null or point to a NUL-terminated UTF-16 string.
unsafe fn nul_units<'a>(units: *const u16) -> Option<&'a [u16]> {
    if units.is_null() {
        return None;
    }
    let mut length = 0;
    // SAFETY: the caller guarantees a terminator within the buffer.
    unsafe {
        while *units.add(length) != 0 {
            length += 1;
        }
        Some(std::slice::from_raw_parts(units, length))
    }
}

/// # Safety
/// `pointer` must be null or point to an FP12 array.
unsafe fn fp12<'a>(pointer: *const u8) -> Option<(usize, usize, &'a [f64])> {
    if pointer.is_null() {
        return None;
    }
    // SAFETY: FP12 is two i32 dimensions followed by rows × columns doubles.
    unsafe {
        let rows = pointer.cast::<i32>().read();
        let columns = pointer.cast::<i32>().add(1).read();
        let (rows, columns) = (usize::try_from(rows).ok()?, usize::try_from(columns).ok()?);
        let numbers = std::slice::from_raw_parts(pointer.add(8).cast::<f64>(), rows * columns);
        Some((rows, columns, numbers))
    }
}

fn null(code: Code) -> String {
    format!("the function returned a null {code} result")
}

/// Builds the value of a result.
///
/// # Safety
/// `returned` must come from a call of a function registered with `code` as
/// its result, and any memory it points to must still be valid.
pub unsafe fn decode(code: Code, returned: Returned) -> Result<Value, String> {
    let pointer = returned.rax as usize;
    // SAFETY: the caller guarantees the pointer forms selected by `code`.
    unsafe {
        Ok(match code {
            Code::Double => Value::Number(returned.xmm0),
            Code::Boolean => Value::Boolean(returned.rax as i16 != 0),
            Code::Short => Value::Number(f64::from(returned.rax as i16)),
            Code::UnsignedShort => Value::Number(f64::from(returned.rax as u16)),
            Code::Integer => Value::Number(f64::from(returned.rax as i32)),
            Code::DoublePointer => {
                Value::Number(*(pointer as *const f64).as_ref().ok_or_else(|| null(code))?)
            }
            Code::CountedString | Code::NulString => {
                let units = if code == Code::CountedString {
                    counted_units(pointer as *const u16)
                } else {
                    nul_units(pointer as *const u16)
                };
                Value::Text(String::from_utf16_lossy(units.ok_or_else(|| null(code))?))
            }
            Code::Fp12 => {
                let (rows, columns, numbers) =
                    fp12(pointer as *const u8).ok_or_else(|| null(code))?;
                Value::numbers(rows, columns, numbers.iter().copied())
            }
            Code::Value | Code::Reference => decode_oper(
                (pointer as *const Xloper12)
                    .as_ref()
                    .ok_or_else(|| null(code))?,
            )?,
            Code::Void => Value::Blank,
            Code::BooleanPointer
            | Code::ShortPointer
            | Code::IntegerPointer
            | Code::AsyncHandle => {
                return Err(format!("{code} is not a result type"));
            }
        })
    }
}

/// # Safety
/// `oper` must be a valid XLOPER12 value.
unsafe fn decode_oper(oper: &Xloper12) -> Result<Value, String> {
    // SAFETY: each arm reads the member selected by the type tag.
    unsafe {
        Ok(match oper.base_type() {
            XLTYPE_NUM => Value::Number(oper.val.num),
            XLTYPE_INT => Value::Number(f64::from(oper.val.w)),
            XLTYPE_BOOL => Value::Boolean(oper.val.xbool != 0),
            XLTYPE_ERR => Value::Error(oper.val.err),
            XLTYPE_NIL | XLTYPE_MISSING => Value::Blank,
            XLTYPE_STR => Value::Text(String::from_utf16_lossy(
                counted_units(oper.val.str).ok_or("null string in a result")?,
            )),
            XLTYPE_MULTI => {
                let XlArray {
                    values,
                    rows,
                    columns,
                } = oper.val.array;
                let (rows, columns) = (rows.max(0) as usize, columns.max(0) as usize);
                let elements = if rows * columns == 0 {
                    &[][..]
                } else {
                    std::slice::from_raw_parts(values, rows * columns)
                };
                let cells = elements
                    .iter()
                    .map(|element| match element.base_type() {
                        XLTYPE_MULTI => Err("nested array in a result".to_owned()),
                        _ => decode_oper(element),
                    })
                    .collect::<Result<_, _>>()?;
                Value::Array {
                    rows,
                    columns,
                    cells,
                }
            }
            other => return Err(format!("unsupported result type 0x{other:04x}")),
        })
    }
}

/// A non-allocating hash over the content of a value.
struct Digest(u64);

impl Digest {
    const NUMBER: u64 = 1;
    const TEXT: u64 = 2;
    const BOOLEAN: u64 = 3;
    const ERROR: u64 = 4;
    const BLANK: u64 = 5;
    const ARRAY: u64 = 6;

    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn add(&mut self, value: u64) {
        self.0 = (self.0 ^ value)
            .wrapping_mul(0x0000_0100_0000_01b3)
            .rotate_left(5);
    }

    fn number(&mut self, value: f64) {
        self.add(Self::NUMBER);
        // Treat -0 and 0 alike, as a cell does.
        self.add(if value == 0.0 { 0 } else { value.to_bits() });
    }

    fn units(&mut self, units: &[u16]) {
        self.add(Self::TEXT);
        self.add(units.len() as u64);
        for &unit in units {
            self.add(u64::from(unit));
        }
    }

    fn header(&mut self, rows: usize, columns: usize) {
        self.add(Self::ARRAY);
        self.add(rows as u64);
        self.add(columns as u64);
    }
}

/// The digest [`digest`] produces for a result equal to `value`.
pub fn digest_value(value: &Value) -> u64 {
    fn visit(digest: &mut Digest, value: &Value) {
        match value {
            Value::Number(number) => digest.number(*number),
            Value::Text(text) => digest.units(&text.encode_utf16().collect::<Vec<_>>()),
            Value::Boolean(value) => {
                digest.add(Digest::BOOLEAN);
                digest.add(u64::from(*value));
            }
            Value::Error(code) => {
                digest.add(Digest::ERROR);
                digest.add(*code as u64);
            }
            Value::Blank => digest.add(Digest::BLANK),
            Value::Array {
                rows,
                columns,
                cells,
            } => {
                digest.header(*rows, *columns);
                for cell in cells {
                    visit(digest, cell);
                }
            }
        }
    }
    let mut digest = Digest::new();
    visit(&mut digest, value);
    digest.0
}

/// Reads a result as Excel copies it into a cell, without allocating.
///
/// Returns `None` for a result that [`decode`] would reject.
///
/// # Safety
/// As for [`decode`].
pub unsafe fn digest(code: Code, returned: Returned) -> Option<u64> {
    let mut digest = Digest::new();
    let pointer = returned.rax as usize;
    // SAFETY: the caller guarantees the pointer forms selected by `code`.
    unsafe {
        match code {
            Code::Double => digest.number(returned.xmm0),
            Code::Boolean => {
                digest.add(Digest::BOOLEAN);
                digest.add(u64::from(returned.rax as i16 != 0));
            }
            Code::Short => digest.number(f64::from(returned.rax as i16)),
            Code::UnsignedShort => digest.number(f64::from(returned.rax as u16)),
            Code::Integer => digest.number(f64::from(returned.rax as i32)),
            Code::DoublePointer => digest.number(*(pointer as *const f64).as_ref()?),
            Code::CountedString => digest.units(counted_units(pointer as *const u16)?),
            Code::NulString => digest.units(nul_units(pointer as *const u16)?),
            Code::Fp12 => {
                let (rows, columns, numbers) = fp12(pointer as *const u8)?;
                digest.header(rows, columns);
                for &number in numbers {
                    digest.number(number);
                }
            }
            Code::Value | Code::Reference => {
                digest_oper(&mut digest, (pointer as *const Xloper12).as_ref()?, true)?;
            }
            Code::Void => digest.add(Digest::BLANK),
            _ => return None,
        }
    }
    Some(digest.0)
}

/// # Safety
/// `oper` must be a valid XLOPER12 value.
unsafe fn digest_oper(digest: &mut Digest, oper: &Xloper12, top: bool) -> Option<()> {
    // SAFETY: each arm reads the member selected by the type tag.
    unsafe {
        match oper.base_type() {
            XLTYPE_NUM => digest.number(oper.val.num),
            XLTYPE_INT => digest.number(f64::from(oper.val.w)),
            XLTYPE_BOOL => {
                digest.add(Digest::BOOLEAN);
                digest.add(u64::from(oper.val.xbool != 0));
            }
            XLTYPE_ERR => {
                digest.add(Digest::ERROR);
                digest.add(oper.val.err as u64);
            }
            XLTYPE_NIL | XLTYPE_MISSING => digest.add(Digest::BLANK),
            XLTYPE_STR => digest.units(counted_units(oper.val.str)?),
            XLTYPE_MULTI if top => {
                let XlArray {
                    values,
                    rows,
                    columns,
                } = oper.val.array;
                let (rows, columns) = (rows.max(0) as usize, columns.max(0) as usize);
                digest.header(rows, columns);
                if rows * columns > 0 {
                    for element in std::slice::from_raw_parts(values, rows * columns) {
                        digest_oper(digest, element, false)?;
                    }
                }
            }
            _ => return None,
        }
    }
    Some(())
}

/// What Excel must do with a result after copying it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Release {
    /// The add-in keeps ownership.
    None,
    /// Call the add-in's `xlAutoFree12` with the result pointer.
    AutoFree(*mut Xloper12),
    /// The result is marked for `xlFree`, which only Excel-allocated memory may use.
    Invalid,
}

/// # Safety
/// As for [`decode`].
pub unsafe fn release(code: Code, returned: Returned) -> Release {
    if !matches!(code, Code::Value | Code::Reference) {
        return Release::None;
    }
    let pointer = returned.rax as *mut Xloper12;
    // SAFETY: the caller guarantees an XLOPER12 result.
    match unsafe { pointer.as_ref() } {
        Some(oper) if oper.xltype & XLBIT_XL_FREE != 0 => Release::Invalid,
        Some(oper) if oper.xltype & XLBIT_DLL_FREE != 0 => Release::AutoFree(pointer),
        _ => Release::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::XLERR_NUM;

    fn mixed() -> Value {
        Value::Array {
            rows: 2,
            columns: 3,
            cells: vec![
                Value::Number(1.5),
                Value::text("日本"),
                Value::Boolean(true),
                Value::Error(XLERR_NUM),
                Value::Blank,
                Value::Number(-2.0),
            ],
        }
    }

    #[test]
    fn values_round_trip_through_xloper12() {
        let value = mixed();
        let prepared = Prepared::new(&[Code::Value], std::slice::from_ref(&value)).unwrap();
        let returned = Returned {
            rax: prepared.slots()[0],
            xmm0: 0.0,
        };
        // SAFETY: the slot points to an XLOPER12 owned by `prepared`.
        unsafe {
            assert_eq!(decode(Code::Value, returned).unwrap(), value);
            assert_eq!(digest(Code::Value, returned), Some(digest_value(&value)));
            assert_eq!(release(Code::Value, returned), Release::None);
        }
    }

    #[test]
    fn strings_and_fp12_round_trip() {
        let text = Value::text("abc日");
        let numbers = Value::numbers(2, 2, [1.0, 2.0, 3.0, 4.0]);
        for (code, value) in [
            (Code::CountedString, &text),
            (Code::NulString, &text),
            (Code::Fp12, &numbers),
        ] {
            let prepared = Prepared::new(&[code], std::slice::from_ref(value)).unwrap();
            let returned = Returned {
                rax: prepared.slots()[0],
                xmm0: 0.0,
            };
            // SAFETY: the slot points to a buffer of the form `code` names.
            unsafe {
                assert_eq!(&decode(code, returned).unwrap(), value);
                assert_eq!(digest(code, returned), Some(digest_value(value)));
            }
        }
    }

    #[test]
    fn numeric_arrays_digest_alike_in_either_result_form() {
        let numbers = Value::numbers(1, 3, [0.0, 1.0, 2.0]);
        let mut digests = Vec::new();
        for code in [Code::Fp12, Code::Value] {
            let prepared = Prepared::new(&[code], std::slice::from_ref(&numbers)).unwrap();
            let returned = Returned {
                rax: prepared.slots()[0],
                xmm0: 0.0,
            };
            // SAFETY: the slot points to a buffer of the form `code` names.
            digests.push(unsafe { digest(code, returned) });
        }
        assert_eq!(digests[0], digests[1]);
    }

    #[test]
    fn scalars_use_their_physical_forms() {
        let prepared = Prepared::new(
            &[
                Code::Double,
                Code::Integer,
                Code::Boolean,
                Code::DoublePointer,
            ],
            &[
                Value::Number(2.5),
                Value::Number(-3.9),
                Value::Boolean(true),
                Value::Number(7.0),
            ],
        )
        .unwrap();
        let slots = prepared.slots();
        assert_eq!(f64::from_bits(slots[0]), 2.5);
        assert_eq!(slots[1] as i64, -3);
        assert_eq!(slots[2], 1);
        // SAFETY: the slot points to a double owned by `prepared`.
        assert_eq!(unsafe { *(slots[3] as *const f64) }, 7.0);
        assert!(Prepared::new(&[Code::CountedString], &[Value::Number(1.0)]).is_err());
        assert!(Prepared::new(&[Code::Double], &[]).is_err());
    }

    #[test]
    fn marked_results_are_released_by_their_owner() {
        let mut oper = Xloper12::number(1.0);
        oper.xltype |= XLBIT_DLL_FREE;
        let returned = Returned {
            rax: &raw mut oper as u64,
            xmm0: 0.0,
        };
        // SAFETY: the pointer refers to a live XLOPER12.
        unsafe {
            assert_eq!(
                release(Code::Value, returned),
                Release::AutoFree(&raw mut oper)
            );
            assert_eq!(release(Code::Fp12, returned), Release::None);
        }
    }
}
