//! Owned native xlfRegister operands and batch-local scratch. This adapter
//! does not grant host admission, choose a callback session, or own journals.

use smallvec::SmallVec;
use std::ptr::NonNull;
use xlfn_common::EXCEL_STRING_LIMIT;
use xlfn_engine::error::{InputError, XllError, XllResult};
use xlfn_sys::{XLOPER12, XLOPER12Value, XLTYPE_STR};

/// Owned length-prefixed UTF-16 string within Excel's [`EXCEL_STRING_LIMIT`].
///
/// Invariant: `units` is non-empty, `usize::from(units[0]) <= EXCEL_STRING_LIMIT`,
/// and `units.len() == usize::from(units[0]) + 1`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CountedString {
    units: SmallVec<[u16; 64]>,
}

impl Default for CountedString {
    fn default() -> Self {
        Self::new()
    }
}

impl CountedString {
    /// Creates an empty counted string without allocating.
    pub fn new() -> Self {
        let mut units = SmallVec::new();
        units.push(0);
        Self { units }
    }

    /// Encodes a UTF-8 string into an owned Excel counted string.
    pub fn encode(text: &str, argument: &'static str) -> XllResult<Self> {
        let mut storage = Self::new();
        storage.encode_into(text, argument)?;
        Ok(storage)
    }

    /// Borrows the length-prefixed UTF-16 slice (count unit followed by payload).
    pub fn as_counted(&self) -> &[u16] {
        self.units.as_slice()
    }

    /// Re-encodes `text` into this buffer, retaining any allocated capacity.
    /// Rejecting an oversized string leaves the previous contents unchanged.
    pub fn encode_into(&mut self, text: &str, argument: &'static str) -> XllResult<()> {
        let (capacity, ascii) = if text.len() < 64 && text.len() <= EXCEL_STRING_LIMIT {
            (text.len() + 1, text.is_ascii())
        } else {
            let length = xlfn_common::utf16_code_units(text);
            if length > EXCEL_STRING_LIMIT {
                return Err(XllError::input(
                    argument,
                    InputError::TooLarge {
                        limit: EXCEL_STRING_LIMIT,
                        actual: length,
                    },
                ));
            }
            (length + 1, text.len() == length)
        };
        self.units.clear();
        self.units.reserve(capacity);
        if ascii {
            self.units.push(text.len() as u16);
            self.units.extend(text.bytes().map(u16::from));
        } else if text.len() == (capacity - 1) * 3 {
            self.units.push((capacity - 1) as u16);
            self.units.extend(xlfn_common::fixed_bmp_units(text));
        } else {
            self.units.push(0);
            self.units.extend(text.encode_utf16());
            self.units[0] = (self.units.len() - 1) as u16;
        }
        debug_assert_eq!(self.units.len(), usize::from(self.units[0]) + 1);
        Ok(())
    }

    fn clear_to_empty(&mut self) {
        self.units.truncate(1);
        self.units[0] = 0;
    }

    fn encode_units_into(
        &mut self,
        units: impl IntoIterator<Item = u16>,
        capacity_hint: usize,
        argument: &'static str,
    ) -> XllResult<()> {
        let reserve = capacity_hint.min(EXCEL_STRING_LIMIT) + 1;
        self.units.clear();
        self.units.reserve(reserve);
        self.units.push(0);
        let mut count = 0usize;
        for unit in units {
            if count == EXCEL_STRING_LIMIT {
                self.clear_to_empty();
                return Err(XllError::input(
                    argument,
                    InputError::TooLarge {
                        limit: EXCEL_STRING_LIMIT,
                        actual: count + 1,
                    },
                ));
            }
            self.units.push(unit);
            count += 1;
        }
        self.units[0] = count as u16;
        debug_assert_eq!(self.units.len(), usize::from(self.units[0]) + 1);
        Ok(())
    }

    #[cfg(test)]
    fn spilled(&self) -> bool {
        self.units.spilled()
    }

    #[cfg(test)]
    fn as_ptr(&self) -> *const u16 {
        self.units.as_ptr()
    }
}

pub struct CountedModuleName {
    units: Box<[u16]>,
}

impl CountedModuleName {
    /// Borrows the immutable length-prefixed UTF-16 registration operand.
    pub fn as_counted(&self) -> &[u16] {
        &self.units
    }

    pub fn from_units(units: &[u16]) -> XllResult<Self> {
        if units.len() > EXCEL_STRING_LIMIT {
            return Err(XllError::input(
                "registration",
                InputError::TooLarge {
                    limit: EXCEL_STRING_LIMIT,
                    actual: units.len(),
                },
            ));
        }
        let mut counted = Vec::with_capacity(units.len() + 1);
        counted.push(units.len() as u16);
        counted.extend_from_slice(units);
        Ok(Self {
            units: counted.into_boxed_slice(),
        })
    }
}

static EMPTY_COUNTED: [u16; 1] = [0];

/// The literal, if any, used by the preceding registration in this ABI slot.
/// Each slot retains at most one encoding and skips the UTF-16 conversion
/// when adjacent registrations supply the same text.
#[derive(Default)]
struct LastRegistrationText {
    text: &'static str,
    units: CountedString,
}

impl LastRegistrationText {
    fn prepare(&mut self, text: &'static str) -> XllResult<()> {
        if !std::ptr::eq(self.text, text) && self.text != text {
            if text.is_empty() {
                self.units.clear_to_empty();
            } else {
                self.units.encode_into(text, "registration")?;
            }
            self.text = text;
        }
        Ok(())
    }

    fn units(&self) -> &[u16] {
        if self.text.is_empty() {
            &EMPTY_COUNTED
        } else {
            self.units.as_counted()
        }
    }
}

fn string_operand(units: &[u16]) -> XLOPER12 {
    debug_assert_eq!(units.len(), usize::from(units[0]) + 1);
    XLOPER12 {
        value: XLOPER12Value {
            // The xlfRegister input is read-only despite the ABI's *mut.
            string: units.as_ptr().cast_mut(),
        },
        xltype: XLTYPE_STR,
    }
}

/// Storage owned by one registration batch, never shared with a nested one.
/// UTF-16, operand and pointer allocations survive successive callbacks.
/// Form pointers only after their respective backing stores stop growing.
#[derive(Default)]
pub struct RegistrationScratch {
    procedure: CountedString,
    signature: CountedString,
    function: CountedString,
    arguments: CountedString,
    category: LastRegistrationText,
    help_topic: LastRegistrationText,
    function_help: LastRegistrationText,
    argument_help: SmallVec<[LastRegistrationText; 4]>,
    frame: RegistrationFrame,
}

impl RegistrationScratch {
    pub fn prepare(
        &mut self,
        registration: RegistrationArgs<
            impl Iterator<Item = u16>,
            impl Iterator<Item = u16>,
            impl ExactSizeIterator<Item = &'static str>,
        >,
    ) -> XllResult<PreparedRegistration<'_>> {
        self.procedure
            .encode_into(registration.export_name, "registration")?;
        self.signature.encode_units_into(
            registration.signature.1,
            registration.signature.0,
            "registration",
        )?;
        self.function
            .encode_into(registration.excel_name, "registration")?;
        self.arguments.encode_units_into(
            registration.argument_names.1,
            registration.argument_names.0,
            "registration",
        )?;
        self.category.prepare(registration.category)?;
        self.help_topic.prepare(registration.help_topic)?;
        self.function_help.prepare(registration.function_help)?;
        let help_count = registration.argument_help.len();
        if self.argument_help.len() < help_count {
            self.argument_help
                .resize_with(help_count, LastRegistrationText::default);
        }
        for (cached, description) in self
            .argument_help
            .iter_mut()
            .zip(registration.argument_help)
        {
            cached.prepare(description)?;
        }
        Ok(PreparedRegistration {
            scratch: self,
            help_count,
            macro_type: registration.macro_type,
        })
    }
}

/// Exclusive loan of the prepared batch scratch until callback and release end.
pub struct PreparedRegistration<'batch> {
    scratch: &'batch mut RegistrationScratch,
    help_count: usize,
    macro_type: f64,
}

impl PreparedRegistration<'_> {
    pub fn with_arguments<T>(
        self,
        module: &CountedModuleName,
        invoke: impl FnOnce(&mut [*mut XLOPER12]) -> T,
    ) -> T {
        let scratch = self.scratch;
        let argument_help = &scratch.argument_help[..self.help_count];
        let call = RegistrationCall(&mut scratch.frame);
        call.0.operands.extend([
            string_operand(&module.units),
            string_operand(scratch.procedure.as_counted()),
            string_operand(scratch.signature.as_counted()),
            string_operand(scratch.function.as_counted()),
            string_operand(scratch.arguments.as_counted()),
            XLOPER12::number(self.macro_type),
            string_operand(scratch.category.units()),
            string_operand(&EMPTY_COUNTED),
            string_operand(scratch.help_topic.units()),
            string_operand(scratch.function_help.units()),
        ]);
        call.0.operands.extend(
            argument_help
                .iter()
                .map(|help| string_operand(help.units())),
        );
        if !argument_help.is_empty() {
            call.0.operands.push(string_operand(&EMPTY_COUNTED));
        }
        call.0
            .pointers
            .extend(call.0.operands.iter_mut().map(std::ptr::from_mut));
        invoke(&mut call.0.pointers)
    }
}

#[derive(Default)]
struct RegistrationFrame {
    operands: SmallVec<[XLOPER12; 16]>,
    pointers: SmallVec<[*mut XLOPER12; 16]>,
}

/// Clears the frame on ordinary return and unwind without releasing capacity.
/// Its exclusive loan keeps the freshly formed pointers private until the
/// registration callback and its result release have both finished.
struct RegistrationCall<'frame>(&'frame mut RegistrationFrame);

impl Drop for RegistrationCall<'_> {
    fn drop(&mut self) {
        self.0.pointers.clear();
        self.0.operands.clear();
    }
}

/// Raw registration text operands; transaction policy stays in the facade.
pub struct RegistrationArgs<Signature, Arguments, Help> {
    pub export_name: &'static str,
    pub excel_name: &'static str,
    pub signature: (usize, Signature),
    pub argument_names: (usize, Arguments),
    pub macro_type: f64,
    pub category: &'static str,
    pub help_topic: &'static str,
    pub function_help: &'static str,
    pub argument_help: Help,
}

pub struct TemporaryString {
    storage: CountedString,
    oper: XLOPER12,
}

impl TemporaryString {
    /// Wraps a validated counted string without re-checking its prefix invariant.
    pub fn from_counted(storage: CountedString) -> Self {
        Self {
            storage,
            oper: XLOPER12::nil(),
        }
    }

    pub fn pointer(&mut self) -> NonNull<XLOPER12> {
        let units = &mut self.storage.units;
        debug_assert_eq!(units.len(), usize::from(units[0]) + 1);
        self.oper = XLOPER12 {
            value: XLOPER12Value {
                string: units.as_mut_ptr(),
            },
            xltype: XLTYPE_STR,
        };
        NonNull::from_mut(&mut self.oper)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_frame_reuses_spilled_allocations_after_overwrite_and_shorter_calls() {
        let help = ["A long help string whose encoding spills out of the inline buffer to prove retained allocation.";
            6];
        let module = CountedModuleName::from_units(&[65]).unwrap();
        let mut scratch = RegistrationScratch::default();
        let mut spilled = None;
        for count in [0, 5, 6, 1, 0, 6] {
            let prepared = scratch
                .prepare(RegistrationArgs {
                    export_name: "entry",
                    excel_name: "ENTRY",
                    signature: (1, [66].into_iter()),
                    argument_names: (0, std::iter::empty()),
                    macro_type: 1.0,
                    category: "",
                    help_topic: "",
                    function_help: "",
                    argument_help: help[..count].iter().copied(),
                })
                .unwrap();
            prepared.with_arguments(&module, |pointers| {
                assert_eq!(pointers.len(), 10 + count + usize::from(count != 0));
                assert!(pointers.iter().all(|pointer| !pointer.is_null()));
                pointers.fill(std::ptr::null_mut());
            });
            assert!(scratch.frame.operands.is_empty());
            assert!(scratch.frame.pointers.is_empty());
            if count <= 5 && spilled.is_none() {
                assert!(!scratch.frame.operands.spilled());
                assert!(!scratch.frame.pointers.spilled());
            }
            if count == 6 {
                assert!(scratch.frame.operands.spilled());
                assert!(scratch.frame.pointers.spilled());
                assert!(scratch.argument_help[1].units.spilled());
                let retained = (
                    scratch.frame.operands.as_ptr(),
                    scratch.frame.pointers.as_ptr(),
                    scratch.argument_help[1].units.as_ptr(),
                );
                if let Some(previous) = spilled {
                    assert_eq!(retained, previous);
                }
                spilled = Some(retained);
            }
        }
    }

    #[test]
    fn registration_metadata_reuses_equal_counted_text_and_replaces_changed_text() {
        static LONG: [u8; 96] = [b'x'; 96];
        static ALTERNATE: [u8; 96] = [b'x'; 96];
        let long = std::str::from_utf8(&LONG).unwrap();
        let alternate = std::str::from_utf8(&ALTERNATE).unwrap();
        assert!(!std::ptr::eq(long, alternate));
        assert_eq!(long, alternate);

        let mut text = LastRegistrationText::default();
        assert!(std::ptr::eq(text.units(), &EMPTY_COUNTED));
        text.prepare(long).unwrap();
        let counted = text.units().as_ptr();
        text.prepare(alternate).unwrap();
        assert_eq!(text.units().as_ptr(), counted);

        text.prepare("価格💡").unwrap();
        assert_eq!(text.units.as_ptr(), counted);
        let expected: Vec<_> = std::iter::once(4).chain("価格💡".encode_utf16()).collect();
        assert_eq!(text.units(), expected);
        text.prepare("").unwrap();
        assert!(std::ptr::eq(text.units(), &EMPTY_COUNTED));
        assert_eq!(text.units.as_ptr(), counted);
        text.prepare(long).unwrap();
        assert_eq!(text.units.as_ptr(), counted);
    }

    #[test]
    fn counted_string_reuses_capacity_and_rejects_oversized_inputs_without_fail_stop() {
        let mut storage = CountedString::new();
        assert_eq!(storage.as_counted(), &[0]);

        let long = "説".repeat(100);
        storage.encode_into(&long, "registration").unwrap();
        let allocation = storage.as_ptr();
        let saved = storage.clone();
        assert!(storage.spilled());

        let oversized = "x".repeat(EXCEL_STRING_LIMIT + 1);
        assert!(storage.encode_into(&oversized, "registration").is_err());
        assert_eq!(storage, saved);

        for text in ["", "試", "💡Ａ", "ASCII", &long] {
            storage.encode_into(text, "registration").unwrap();
            assert_eq!(
                storage.as_counted(),
                CountedString::encode(text, "registration")
                    .unwrap()
                    .as_counted()
            );
            assert_eq!(storage.as_ptr(), allocation);
        }

        assert!(
            storage
                .encode_units_into(
                    std::iter::repeat_n(b'a' as u16, EXCEL_STRING_LIMIT + 1),
                    0,
                    "registration",
                )
                .is_err()
        );
        assert_eq!(storage.as_counted(), &[0]);

        storage
            .encode_units_into([b'Q' as u16, b'B' as u16], 0, "registration")
            .unwrap();
        assert_eq!(storage.as_counted(), &[2, b'Q' as u16, b'B' as u16]);
    }
}
