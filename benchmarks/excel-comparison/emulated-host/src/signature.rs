//! Parses `xlfRegister` type text into the physical calling convention.

use std::fmt;

/// One argument or result code from the type text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Code {
    /// `A`: a short Boolean passed by value.
    Boolean,
    /// `B`: a double passed by value.
    Double,
    /// `C%`: a NUL-terminated UTF-16 string pointer.
    NulString,
    /// `D%`: a length-prefixed UTF-16 string pointer.
    CountedString,
    /// `E`: a pointer to a double.
    DoublePointer,
    /// `H`: an unsigned short passed by value.
    UnsignedShort,
    /// `I`: a signed short passed by value.
    Short,
    /// `J`: a signed 32-bit integer passed by value.
    Integer,
    /// `K%`: a pointer to an FP12 numeric array.
    Fp12,
    /// `L`: a pointer to a short Boolean.
    BooleanPointer,
    /// `M`: a pointer to a signed short.
    ShortPointer,
    /// `N`: a pointer to a signed 32-bit integer.
    IntegerPointer,
    /// `Q`: an XLOPER12 value.
    Value,
    /// `U`: an XLOPER12 that may be a reference.
    Reference,
    /// `X`: an asynchronous call handle.
    AsyncHandle,
    /// `>`: no result (asynchronous functions and in-place results).
    Void,
}

impl Code {
    fn text(self) -> &'static str {
        match self {
            Self::Boolean => "A",
            Self::Double => "B",
            Self::NulString => "C%",
            Self::CountedString => "D%",
            Self::DoublePointer => "E",
            Self::UnsignedShort => "H",
            Self::Short => "I",
            Self::Integer => "J",
            Self::Fp12 => "K%",
            Self::BooleanPointer => "L",
            Self::ShortPointer => "M",
            Self::IntegerPointer => "N",
            Self::Value => "Q",
            Self::Reference => "U",
            Self::AsyncHandle => "X",
            Self::Void => ">",
        }
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.text())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    pub result: Code,
    pub arguments: Vec<Code>,
    pub thread_safe: bool,
    pub volatile: bool,
    pub macro_sheet: bool,
    pub cluster_safe: bool,
}

impl Signature {
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut codes = Vec::new();
        let mut signature = Self {
            result: Code::Void,
            arguments: Vec::new(),
            thread_safe: false,
            volatile: false,
            macro_sheet: false,
            cluster_safe: false,
        };
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            let percent = chars.next_if_eq(&'%').is_some();
            let code = match (c, percent) {
                ('A', false) => Code::Boolean,
                ('B', false) => Code::Double,
                ('C', true) => Code::NulString,
                ('D', true) => Code::CountedString,
                ('E', false) => Code::DoublePointer,
                ('H', false) => Code::UnsignedShort,
                ('I', false) => Code::Short,
                ('J', false) => Code::Integer,
                ('K', true) => Code::Fp12,
                ('L', false) => Code::BooleanPointer,
                ('M', false) => Code::ShortPointer,
                ('N', false) => Code::IntegerPointer,
                ('Q', false) => Code::Value,
                ('U', false) => Code::Reference,
                ('X', false) => Code::AsyncHandle,
                ('>', false) if codes.is_empty() => Code::Void,
                ('$', false) => {
                    signature.thread_safe = true;
                    continue;
                }
                ('!', false) => {
                    signature.volatile = true;
                    continue;
                }
                ('#', false) => {
                    signature.macro_sheet = true;
                    continue;
                }
                ('&', false) => {
                    signature.cluster_safe = true;
                    continue;
                }
                _ => {
                    let code = if percent {
                        format!("{c}%")
                    } else {
                        c.to_string()
                    };
                    return Err(format!("unsupported type code {code} in {text:?}"));
                }
            };
            codes.push(code);
        }
        let Some((&result, arguments)) = codes.split_first() else {
            return Err(format!("no result code in {text:?}"));
        };
        if arguments.contains(&Code::Void) {
            return Err(format!("misplaced > in {text:?}"));
        }
        signature.result = result;
        signature.arguments = arguments.to_vec();
        Ok(signature)
    }

    pub fn is_async(&self) -> bool {
        self.arguments.contains(&Code::AsyncHandle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xlfn_and_excel_dna_shapes() {
        let xlfn = Signature::parse("QBBJ$").unwrap();
        assert_eq!(xlfn.result, Code::Value);
        assert_eq!(xlfn.arguments, [Code::Double, Code::Double, Code::Integer]);
        assert!(xlfn.thread_safe && !xlfn.volatile);

        let dna = Signature::parse("QEED%LK%$!").unwrap();
        assert_eq!(
            dna.arguments,
            [
                Code::DoublePointer,
                Code::DoublePointer,
                Code::CountedString,
                Code::BooleanPointer,
                Code::Fp12
            ]
        );
        assert!(dna.thread_safe && dna.volatile);

        let task = Signature::parse(">QQX$").unwrap();
        assert_eq!(task.result, Code::Void);
        assert!(task.is_async());
    }

    #[test]
    fn rejects_byte_strings_and_empty_text() {
        assert!(Signature::parse("QC").is_err());
        assert!(Signature::parse("QD").is_err());
        assert!(Signature::parse("QP").is_err());
        assert!(Signature::parse("").is_err());
        assert!(Signature::parse("$").is_err());
        assert!(Signature::parse("Q>").is_err());
    }
}
