//! Excel C API behaviour needed to open an XLL outside Excel.
//!
//! The emulator answers the callbacks that xlfn and Excel-DNA make while
//! `xlAutoOpen` runs: registration, name probes, module and workspace queries,
//! status-bar messages, and event registration. Every other function is
//! counted and refused with `xlretFailed`, so a measurement shows exactly which
//! host behaviour it relied on.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use crate::abi::{
    self, XL_ABORT, XL_EVENT_REGISTER, XL_FREE, XL_GET_HWND, XL_GET_NAME, XLC_MESSAGE, XLC_ON_TIME,
    XLERR_NAME, XLERR_VALUE, XLF_EVALUATE, XLF_GET_WORKSPACE, XLF_REGISTER, XLF_SET_NAME,
    XLF_UNREGISTER, XLRET_FAILED, XLRET_SUCCESS, XLTYPE_STR, XlValue, Xloper12,
};

/// The Excel version reported by `GET.WORKSPACE(2)`.
pub const EXCEL_VERSION: &str = "16.0";
/// The environment reported by `GET.WORKSPACE(1)`.
pub const EXCEL_ENVIRONMENT: &str = "Windows (64-bit) NT 10.00";

/// Registration IDs are opaque doubles in Excel; start away from zero.
const FIRST_REGISTRATION_ID: f64 = 536_870_912.0;

/// Registration macro type for a command (`xlfRegister` argument 6).
const MACRO_TYPE_COMMAND: f64 = 2.0;

#[derive(Debug)]
pub struct Registration {
    pub procedure: String,
    pub type_text: String,
    pub function_text: String,
    pub macro_type: Option<f64>,
}

impl Registration {
    pub fn is_command(&self) -> bool {
        self.macro_type == Some(MACRO_TYPE_COMMAND)
    }

    /// Worksheet functions are visible (macro type 1, the default) and named.
    pub fn is_worksheet_function(&self) -> bool {
        !self.function_text.is_empty() && self.macro_type.is_none_or(|kind| kind == 1.0)
    }
}

pub struct Emulator {
    module_path: String,
    registrations: Vec<Registration>,
    names: HashMap<String, f64>,
    next_id: f64,
    calls: BTreeMap<i32, u64>,
    refused: BTreeMap<String, u64>,
    unresolved_evaluations: u64,
    strings: HashMap<usize, usize>,
    callback_time: Duration,
}

impl Emulator {
    pub fn new(module_path: impl Into<String>) -> Self {
        Self {
            module_path: module_path.into(),
            registrations: Vec::new(),
            names: HashMap::new(),
            next_id: FIRST_REGISTRATION_ID,
            calls: BTreeMap::new(),
            refused: BTreeMap::new(),
            unresolved_evaluations: 0,
            strings: HashMap::new(),
            callback_time: Duration::ZERO,
        }
    }

    pub fn registrations(&self) -> &[Registration] {
        &self.registrations
    }

    pub fn calls(&self) -> &BTreeMap<i32, u64> {
        &self.calls
    }

    pub fn refused(&self) -> &BTreeMap<String, u64> {
        &self.refused
    }

    pub fn unresolved_evaluations(&self) -> u64 {
        self.unresolved_evaluations
    }

    /// Strings the host returned that the add-in has not released with xlFree.
    pub fn unreleased_strings(&self) -> usize {
        self.strings.len()
    }

    pub fn callback_time(&self) -> Duration {
        self.callback_time
    }

    pub fn add_callback_time(&mut self, elapsed: Duration) {
        self.callback_time += elapsed;
    }

    pub fn refuse(&mut self, entry_point: String) {
        *self.refused.entry(entry_point).or_default() += 1;
    }

    /// Handles one `MdCallBack12` call.
    ///
    /// # Safety
    /// Each argument pointer must be null or point to a valid XLOPER12, and
    /// `result` must be null or valid for writes, as Excel12v requires.
    pub unsafe fn dispatch(
        &mut self,
        function: i32,
        args: &[*mut Xloper12],
        result: *mut Xloper12,
    ) -> i32 {
        *self.calls.entry(function).or_default() += 1;
        let arg = |index: usize| args.get(index).map_or(std::ptr::null(), |p| p.cast_const());
        // SAFETY: forwarded from the caller for every argument read below.
        let reply = unsafe {
            match function {
                XL_FREE => {
                    for &operand in args {
                        self.release(operand);
                    }
                    return XLRET_SUCCESS;
                }
                XL_GET_NAME => Reply::Text(self.module_path.clone()),
                XLF_REGISTER => self.register(args),
                XLF_EVALUATE => Reply::Value(self.evaluate(abi::read_string(arg(0)))),
                XLF_SET_NAME => {
                    if let Some(name) = abi::read_string(arg(0))
                        && abi::is_omitted(arg(1))
                    {
                        self.names.remove(&name.to_uppercase());
                    }
                    Reply::Value(Xloper12::boolean(true))
                }
                XLF_UNREGISTER => Reply::Value(Xloper12::boolean(true)),
                XL_EVENT_REGISTER => Reply::Value(Xloper12::integer(1)),
                XLF_GET_WORKSPACE => match abi::read_number(arg(0)) {
                    Some(1.0) => Reply::Text(EXCEL_ENVIRONMENT.to_owned()),
                    Some(2.0) => Reply::Text(EXCEL_VERSION.to_owned()),
                    _ => Reply::Refused,
                },
                // No Excel window exists; both frameworks treat 0 as absent.
                XL_GET_HWND => Reply::Value(Xloper12::integer(0)),
                XLC_MESSAGE | XLC_ON_TIME => Reply::Value(Xloper12::boolean(true)),
                XL_ABORT => Reply::Value(Xloper12::boolean(false)),
                _ => Reply::Refused,
            }
        };
        let (value, status) = match reply {
            Reply::Value(value) => (value, XLRET_SUCCESS),
            Reply::Text(text) => (self.allocate_string(&text), XLRET_SUCCESS),
            Reply::Refused => {
                self.refuse(abi::function_name(function));
                (Xloper12::error(XLERR_VALUE), XLRET_FAILED)
            }
        };
        // SAFETY: the caller guarantees `result` is null or valid for writes.
        if let Some(slot) = unsafe { result.as_mut() } {
            *slot = value;
        }
        status
    }

    /// # Safety
    /// See [`Emulator::dispatch`].
    unsafe fn register(&mut self, args: &[*mut Xloper12]) -> Reply {
        let text = |index: usize| {
            args.get(index)
                // SAFETY: forwarded from the caller.
                .and_then(|&p| unsafe { abi::read_string(p) })
                .unwrap_or_default()
        };
        let procedure = text(1);
        if procedure.is_empty() {
            return Reply::Value(Xloper12::error(XLERR_VALUE));
        }
        let id = self.next_id;
        self.next_id += 1.0;
        let function_text = text(3);
        if !function_text.is_empty() {
            self.names.insert(function_text.to_uppercase(), id);
        }
        self.registrations.push(Registration {
            procedure,
            type_text: text(2),
            function_text,
            // SAFETY: forwarded from the caller.
            macro_type: args.get(5).and_then(|&p| unsafe { abi::read_number(p) }),
        });
        Reply::Value(Xloper12::number(id))
    }

    /// Resolves registered names; formulas are not evaluated.
    fn evaluate(&mut self, text: Option<String>) -> Xloper12 {
        let name = text
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_start_matches('=');
        match self.names.get(&name.to_uppercase()) {
            Some(&id) => Xloper12::number(id),
            None => {
                self.unresolved_evaluations += 1;
                Xloper12::error(XLERR_NAME)
            }
        }
    }

    fn allocate_string(&mut self, text: &str) -> Xloper12 {
        let mut units: Vec<u16> = text.encode_utf16().take(usize::from(u16::MAX)).collect();
        // Excel strings carry their length in the first unit.
        units.insert(0, units.len() as u16);
        let buffer = Box::into_raw(units.into_boxed_slice());
        let length = buffer.len();
        let pointer = buffer.cast::<u16>();
        self.strings.insert(pointer as usize, length);
        Xloper12 {
            val: XlValue { str: pointer },
            xltype: XLTYPE_STR,
        }
    }

    /// # Safety
    /// `operand` must be null or point to a valid XLOPER12.
    unsafe fn release(&mut self, operand: *mut Xloper12) {
        // SAFETY: the caller guarantees the pointer is null or valid.
        let Some(operand) = (unsafe { operand.as_ref() }) else {
            return;
        };
        if operand.base_type() != XLTYPE_STR {
            return;
        }
        // SAFETY: XLTYPE_STR selects the string member.
        let pointer = unsafe { operand.val.str };
        if let Some(length) = self.strings.remove(&(pointer as usize)) {
            // SAFETY: the pointer and length came from `allocate_string`.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) });
        }
    }
}

impl Drop for Emulator {
    fn drop(&mut self) {
        for (pointer, length) in self.strings.drain() {
            let pointer = pointer as *mut u16;
            // SAFETY: every entry came from `allocate_string` and is still owned.
            drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, length)) });
        }
    }
}

enum Reply {
    Value(Xloper12),
    Text(String),
    Refused,
}

static EMULATOR: Mutex<Option<Emulator>> = Mutex::new(None);

/// Installs the process-wide emulator that the exported callbacks use.
pub fn install(emulator: Emulator) {
    *EMULATOR.lock().unwrap_or_else(PoisonError::into_inner) = Some(emulator);
}

/// Runs `action` with the installed emulator, if any.
pub fn with<R>(action: impl FnOnce(&mut Emulator) -> R) -> Option<R> {
    EMULATOR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .map(action)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::{XLTYPE_ERR, XLTYPE_INT, XLTYPE_NUM};

    struct Text(Vec<u16>);

    impl Text {
        fn new(text: &str) -> Self {
            let mut units: Vec<u16> = text.encode_utf16().collect();
            units.insert(0, units.len() as u16);
            Self(units)
        }

        fn oper(&mut self) -> Xloper12 {
            Xloper12 {
                val: XlValue {
                    str: self.0.as_mut_ptr(),
                },
                xltype: XLTYPE_STR,
            }
        }
    }

    fn call(emulator: &mut Emulator, function: i32, args: &mut [Xloper12]) -> (i32, Xloper12) {
        let mut pointers: Vec<*mut Xloper12> = args.iter_mut().map(|a| a as *mut _).collect();
        let mut result = Xloper12::nil();
        // SAFETY: all pointers refer to live locals.
        let status = unsafe { emulator.dispatch(function, &pointers, &mut result) };
        pointers.clear();
        (status, result)
    }

    fn register(emulator: &mut Emulator, procedure: &str, name: &str, macro_type: f64) -> f64 {
        let mut module = Text::new("C:\\addin.xll");
        let mut procedure = Text::new(procedure);
        let mut signature = Text::new("BB$");
        let mut name = Text::new(name);
        let mut args = [
            module.oper(),
            procedure.oper(),
            signature.oper(),
            name.oper(),
            Xloper12::missing(),
            Xloper12::number(macro_type),
        ];
        let (status, result) = call(emulator, XLF_REGISTER, &mut args);
        assert_eq!(status, XLRET_SUCCESS);
        assert_eq!(result.xltype, XLTYPE_NUM);
        // SAFETY: checked numeric type.
        unsafe { result.val.num }
    }

    #[test]
    fn registration_binds_name_for_evaluate_until_deleted() {
        let mut emulator = Emulator::new("C:\\addin.xll");
        let mut probe = Text::new("BENCH.ID");
        let (_, before) = call(&mut emulator, XLF_EVALUATE, &mut [probe.oper()]);
        assert_eq!(before.xltype, XLTYPE_ERR);
        // SAFETY: checked error type.
        assert_eq!(unsafe { before.val.err }, XLERR_NAME);

        let id = register(&mut emulator, "f0", "BENCH.ID", 1.0);
        assert!(id.is_finite() && id != 0.0);
        let mut probe = Text::new("=bench.id");
        let (_, after) = call(&mut emulator, XLF_EVALUATE, &mut [probe.oper()]);
        // SAFETY: Excel registration IDs are numbers.
        assert_eq!(unsafe { after.val.num }, id);

        let mut name = Text::new("BENCH.ID");
        let (status, deleted) = call(&mut emulator, XLF_SET_NAME, &mut [name.oper()]);
        assert_eq!((status, deleted.xltype), (XLRET_SUCCESS, abi::XLTYPE_BOOL));
        let mut probe = Text::new("BENCH.ID");
        let (_, gone) = call(&mut emulator, XLF_EVALUATE, &mut [probe.oper()]);
        assert_eq!(gone.xltype, XLTYPE_ERR);
        assert_eq!(emulator.unresolved_evaluations(), 2);
    }

    #[test]
    fn registrations_are_classified_and_ids_are_unique() {
        let mut emulator = Emulator::new("C:\\addin.xll");
        let first = register(&mut emulator, "f0", "BENCH.ID", 1.0);
        let second = register(&mut emulator, "SyncMacro", "SyncMacro_1", 2.0);
        let third = register(&mut emulator, "RegistrationInfo", "RegistrationInfo_1", 0.0);
        assert!(first != second && second != third);
        let kinds: Vec<_> = emulator
            .registrations()
            .iter()
            .map(|r| (r.is_worksheet_function(), r.is_command()))
            .collect();
        assert_eq!(kinds, [(true, false), (false, true), (false, false)]);
        assert_eq!(emulator.registrations()[0].type_text, "BB$");
    }

    #[test]
    fn returned_strings_are_released_by_xl_free() {
        let mut emulator = Emulator::new("C:\\Add-ins\\ベンチ.xll");
        let (status, mut name) = call(&mut emulator, XL_GET_NAME, &mut []);
        assert_eq!(status, XLRET_SUCCESS);
        // SAFETY: the emulator returned a counted string.
        assert_eq!(
            unsafe { abi::read_string(&name) }.unwrap(),
            "C:\\Add-ins\\ベンチ.xll"
        );
        let mut version = Xloper12::number(2.0);
        let (_, mut workspace) = call(&mut emulator, XLF_GET_WORKSPACE, &mut [version]);
        // SAFETY: the emulator returned a counted string.
        assert_eq!(
            unsafe { abi::read_string(&workspace) }.unwrap(),
            EXCEL_VERSION
        );
        version = Xloper12::number(44.0);
        let (refused, _) = call(&mut emulator, XLF_GET_WORKSPACE, &mut [version]);
        assert_eq!(refused, XLRET_FAILED);
        assert_eq!(emulator.unreleased_strings(), 2);

        let pointers = [&mut name as *mut Xloper12, &mut workspace as *mut Xloper12];
        // SAFETY: both pointers refer to live locals; a null result is allowed.
        let status = unsafe { emulator.dispatch(XL_FREE, &pointers, std::ptr::null_mut()) };
        assert_eq!(status, XLRET_SUCCESS);
        assert_eq!(emulator.unreleased_strings(), 0);
        // A second release of the same values is ignored.
        // SAFETY: as above.
        unsafe { emulator.dispatch(XL_FREE, &pointers, std::ptr::null_mut()) };
        assert_eq!(emulator.calls()[&XL_FREE], 2);
    }

    #[test]
    fn unsupported_functions_are_refused_and_counted() {
        let mut emulator = Emulator::new("C:\\addin.xll");
        let (status, result) = call(&mut emulator, 0x4002, &mut []);
        assert_eq!(status, XLRET_FAILED);
        assert_eq!(result.xltype, XLTYPE_ERR);
        let (status, event) = call(&mut emulator, XL_EVENT_REGISTER, &mut []);
        assert_eq!((status, event.xltype), (XLRET_SUCCESS, XLTYPE_INT));
        assert_eq!(
            emulator.refused().iter().collect::<Vec<_>>(),
            [(&"function 16386 (0x4002)".to_owned(), &1)]
        );
    }
}
