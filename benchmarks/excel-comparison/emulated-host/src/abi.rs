//! The subset of the Excel 12 C API ABI (`xlcall.h`) that the host emulates.
//!
//! The definitions are written out here rather than imported from `xlfn-sys`
//! so that the host does not depend on either framework it measures.

pub const XLTYPE_NUM: u32 = 0x0001;
pub const XLTYPE_STR: u32 = 0x0002;
pub const XLTYPE_BOOL: u32 = 0x0004;
pub const XLTYPE_ERR: u32 = 0x0010;
pub const XLTYPE_MULTI: u32 = 0x0040;
pub const XLTYPE_MISSING: u32 = 0x0080;
pub const XLTYPE_NIL: u32 = 0x0100;
pub const XLTYPE_INT: u32 = 0x0800;
pub const XLBIT_XL_FREE: u32 = 0x1000;
pub const XLBIT_DLL_FREE: u32 = 0x4000;
pub const XLTYPE_MASK: u32 = !(XLBIT_XL_FREE | XLBIT_DLL_FREE);

pub const XLERR_VALUE: i32 = 15;
pub const XLERR_NAME: i32 = 29;
pub const XLERR_NUM: i32 = 36;

pub const XLRET_SUCCESS: i32 = 0;
pub const XLRET_FAILED: i32 = 32;

const XL_SPECIAL: i32 = 0x4000;
const XL_COMMAND: i32 = 0x8000;

pub const XL_FREE: i32 = XL_SPECIAL;
pub const XL_ABORT: i32 = 6 | XL_SPECIAL;
pub const XL_GET_HWND: i32 = 8 | XL_SPECIAL;
pub const XL_GET_NAME: i32 = 9 | XL_SPECIAL;
pub const XL_EVENT_REGISTER: i32 = 17 | XL_SPECIAL;
pub const XLF_SET_NAME: i32 = 88;
pub const XLF_REGISTER: i32 = 149;
pub const XLF_GET_WORKSPACE: i32 = 186;
pub const XLF_UNREGISTER: i32 = 201;
pub const XLF_EVALUATE: i32 = 257;
pub const XLC_MESSAGE: i32 = 122 | XL_COMMAND;
pub const XLC_ON_TIME: i32 = 148 | XL_COMMAND;

/// Names reported for callback statistics.
pub fn function_name(function: i32) -> String {
    let known = match function {
        XL_FREE => "xlFree",
        XL_ABORT => "xlAbort",
        XL_GET_HWND => "xlGetHwnd",
        XL_GET_NAME => "xlGetName",
        XL_EVENT_REGISTER => "xlEventRegister",
        XLF_SET_NAME => "xlfSetName",
        XLF_REGISTER => "xlfRegister",
        XLF_GET_WORKSPACE => "xlfGetWorkspace",
        XLF_UNREGISTER => "xlfUnregister",
        XLF_EVALUATE => "xlfEvaluate",
        XLC_MESSAGE => "xlcMessage",
        XLC_ON_TIME => "xlcOnTime",
        _ => return format!("function {function} (0x{function:04x})"),
    };
    known.to_owned()
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct XlArray {
    pub values: *mut Xloper12,
    pub rows: i32,
    pub columns: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub union XlValue {
    pub num: f64,
    pub str: *mut u16,
    pub xbool: i32,
    pub err: i32,
    pub w: i32,
    pub array: XlArray,
    // The largest members (`sref`, `mref`, `flow`, `bigdata`) are not read by
    // the host; this keeps the union at its 24-byte x64 size.
    raw: [u64; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Xloper12 {
    pub val: XlValue,
    pub xltype: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Xloper12>() == 32);
    assert!(align_of::<Xloper12>() == 8);
    assert!(std::mem::offset_of!(Xloper12, xltype) == 24);
};

impl Xloper12 {
    pub const fn nil() -> Self {
        Self {
            val: XlValue { raw: [0; 3] },
            xltype: XLTYPE_NIL,
        }
    }

    pub const fn missing() -> Self {
        Self {
            val: XlValue { raw: [0; 3] },
            xltype: XLTYPE_MISSING,
        }
    }

    pub const fn number(value: f64) -> Self {
        Self {
            val: XlValue { num: value },
            xltype: XLTYPE_NUM,
        }
    }

    pub const fn boolean(value: bool) -> Self {
        Self {
            val: XlValue {
                xbool: value as i32,
            },
            xltype: XLTYPE_BOOL,
        }
    }

    pub const fn integer(value: i32) -> Self {
        Self {
            val: XlValue { w: value },
            xltype: XLTYPE_INT,
        }
    }

    pub const fn error(code: i32) -> Self {
        Self {
            val: XlValue { err: code },
            xltype: XLTYPE_ERR,
        }
    }

    pub const fn base_type(&self) -> u32 {
        self.xltype & XLTYPE_MASK
    }
}

/// Reads an XLOPER12 string argument.
///
/// # Safety
/// `operand` must be null or point to a valid XLOPER12 whose string, if any,
/// is a valid length-prefixed UTF-16 buffer.
pub unsafe fn read_string(operand: *const Xloper12) -> Option<String> {
    // SAFETY: the caller guarantees the pointer is null or valid.
    let operand = unsafe { operand.as_ref()? };
    if operand.base_type() != XLTYPE_STR {
        return None;
    }
    // SAFETY: XLTYPE_STR selects the string member.
    let units = unsafe { operand.val.str };
    if units.is_null() {
        return None;
    }
    // SAFETY: a counted string starts with its length followed by its units.
    let text = unsafe {
        let length = usize::from(*units);
        std::slice::from_raw_parts(units.add(1), length)
    };
    Some(String::from_utf16_lossy(text))
}

/// Reads a numeric, integer, or Boolean argument as a double.
///
/// # Safety
/// `operand` must be null or point to a valid XLOPER12.
pub unsafe fn read_number(operand: *const Xloper12) -> Option<f64> {
    // SAFETY: the caller guarantees the pointer is null or valid.
    let operand = unsafe { operand.as_ref()? };
    // SAFETY: each arm reads the member selected by the type tag.
    unsafe {
        match operand.base_type() {
            XLTYPE_NUM => Some(operand.val.num),
            XLTYPE_INT => Some(f64::from(operand.val.w)),
            XLTYPE_BOOL => Some(f64::from(operand.val.xbool)),
            _ => None,
        }
    }
}

/// Whether an optional argument was omitted.
///
/// # Safety
/// `operand` must be null or point to a valid XLOPER12.
pub unsafe fn is_omitted(operand: *const Xloper12) -> bool {
    // SAFETY: the caller guarantees the pointer is null or valid.
    match unsafe { operand.as_ref() } {
        None => true,
        Some(operand) => matches!(operand.base_type(), XLTYPE_MISSING | XLTYPE_NIL),
    }
}
