//! One registered worksheet function, called the way Excel calls it.

use std::ffi::c_void;

use crate::abi::Xloper12;
use crate::call;
use crate::marshal::{self, Prepared, Release, Value};
use crate::signature::Signature;

/// `void WINAPI xlAutoFree12(LPXLOPER12)`.
pub type AutoFree = unsafe extern "system" fn(*mut Xloper12);

pub struct Udf {
    pub type_text: String,
    pub signature: Signature,
    entry: *const c_void,
    auto_free: Option<AutoFree>,
}

// SAFETY: `entry` and `auto_free` are code addresses in a loaded module; the
// pointers are only called, and only thread-safe functions are called from
// more than one thread.
unsafe impl Send for Udf {}
// SAFETY: as above.
unsafe impl Sync for Udf {}

impl Udf {
    /// # Safety
    /// `entry` must be the function registered with `type_text`, and
    /// `auto_free`, if any, the add-in's `xlAutoFree12`.
    pub unsafe fn new(
        type_text: impl Into<String>,
        entry: *const c_void,
        auto_free: Option<AutoFree>,
    ) -> Result<Self, String> {
        let type_text = type_text.into();
        let signature = Signature::parse(&type_text)?;
        if signature.is_async() {
            return Err(format!("{type_text} is asynchronous"));
        }
        if entry.is_null() {
            return Err("null entry point".to_owned());
        }
        Ok(Self {
            type_text,
            signature,
            entry,
            auto_free,
        })
    }

    pub fn prepare(&self, arguments: &[Value]) -> Result<Prepared, String> {
        Prepared::new(&self.signature.arguments, arguments)
    }

    fn release(&self, release: Release) -> Result<(), String> {
        match (release, self.auto_free) {
            (Release::None, _) => Ok(()),
            (Release::AutoFree(pointer), Some(free)) => {
                // SAFETY: Excel passes a result marked xlbitDLLFree back to
                // the add-in's xlAutoFree12 once it has copied the value.
                unsafe { free(pointer) };
                Ok(())
            }
            (Release::AutoFree(_), None) => {
                Err("result is marked xlbitDLLFree but the add-in has no xlAutoFree12".into())
            }
            (Release::Invalid, _) => Err("result is marked xlbitXLFree".into()),
        }
    }

    /// Calls the function once and returns its result value.
    pub fn evaluate(&self, prepared: &Prepared) -> Result<Value, String> {
        let result = self.signature.result;
        // SAFETY: `prepared` was built from this signature, and the entry
        // point was registered with it.
        unsafe {
            let returned = call::call(self.entry, prepared.slots());
            let value = marshal::decode(result, returned);
            self.release(marshal::release(result, returned))?;
            value
        }
    }

    /// Calls the function once, reads the result as Excel copies it, and
    /// releases it. Returns `None` if the result cannot be read or released.
    #[inline]
    pub fn call(&self, prepared: &Prepared) -> Option<u64> {
        let result = self.signature.result;
        // SAFETY: as in `evaluate`.
        unsafe {
            let returned = call::call(self.entry, prepared.slots());
            let digest = marshal::digest(result, returned);
            self.release(marshal::release(result, returned)).ok()?;
            digest
        }
    }
}
