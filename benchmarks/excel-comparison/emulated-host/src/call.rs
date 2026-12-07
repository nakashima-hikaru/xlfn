//! Calls a registered worksheet function through the Windows x64 ABI.
//!
//! Excel calls an XLL export with a signature that it learns only from the
//! type text passed to `xlfRegister`. The host does the same: every argument
//! is reduced to one 64-bit slot and a small trampoline places the slots where
//! the Windows x64 calling convention expects them. For the first four
//! positions it loads each slot into both the integer and the floating-point
//! register, so the callee finds a `double` in XMMn and an integer or pointer
//! in RCX/RDX/R8/R9 without the trampoline knowing which it is. Later
//! positions are 8-byte stack slots for both kinds. The callee's integer
//! result (RAX) and floating-point result (XMM0) are both returned; the type
//! text decides which one is meaningful.

use std::ffi::c_void;

/// Excel allows 255 arguments; the benchmark functions take at most eight.
pub const MAX_ARGUMENTS: usize = 32;

/// The raw result registers of one call.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Returned {
    pub rax: u64,
    pub xmm0: f64,
}

/// Calls `function` with `slots` under the Windows x64 calling convention.
///
/// # Safety
/// `function` must be a Windows x64 function whose parameters are exactly the
/// given slots (doubles as their bit patterns, integers zero- or sign-extended
/// to 64 bits, pointers as addresses) and whose result is returned in RAX,
/// XMM0, or nothing. Every pointer slot must be valid for the callee.
#[cfg(target_arch = "x86_64")]
pub unsafe fn call(function: *const c_void, slots: &[u64]) -> Returned {
    assert!(
        slots.len() <= MAX_ARGUMENTS,
        "too many arguments: {}",
        slots.len()
    );
    let mut padded = [0u64; MAX_ARGUMENTS];
    padded[..slots.len()].copy_from_slice(slots);
    let stack_slots = slots.len().saturating_sub(4);
    // 32 bytes of home space for the register arguments, then the rest; the
    // frame stays a multiple of 16 so the call site is 16-byte aligned.
    let frame = (32 + 8 * stack_slots).next_multiple_of(16);
    let rax: u64;
    let xmm0: f64;
    // SAFETY: the stack pointer is saved in a callee-saved register and
    // restored before the block ends; the caller guarantees the callee's
    // signature and pointer arguments.
    unsafe {
        std::arch::asm!(
            "mov r12, rsp",
            "sub rsp, r15",
            "and rsp, -16",
            "lea rsi, [r14 + 32]",
            "lea rdi, [rsp + 32]",
            "rep movsq",
            "mov rcx, [r14]",
            "mov rdx, [r14 + 8]",
            "mov r8, [r14 + 16]",
            "mov r9, [r14 + 24]",
            "movq xmm0, rcx",
            "movq xmm1, rdx",
            "movq xmm2, r8",
            "movq xmm3, r9",
            "call r13",
            "mov rsp, r12",
            in("r13") function,
            in("r14") padded.as_ptr(),
            in("r15") frame,
            inout("rcx") stack_slots => _,
            out("rsi") _,
            out("rdi") _,
            out("r12") _,
            lateout("rax") rax,
            lateout("xmm0") xmm0,
            clobber_abi("C"),
        );
    }
    Returned { rax, xmm0 }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    extern "win64" fn mixed(a: f64, b: i32, c: *const f64, d: f64, e: f64, f: i64, g: f64) -> f64 {
        // SAFETY: the test passes a valid pointer.
        let c = unsafe { *c };
        a + f64::from(b) * 10.0 + c * 100.0 + d * 1_000.0 + e * 10_000.0 + f as f64 * 1e5 + g * 1e6
    }

    extern "win64" fn none() -> u64 {
        42
    }

    extern "win64" fn eight(a: f64, b: f64, c: f64, d: f64, e: f64, f: f64, g: f64, h: f64) -> f64 {
        a + 2.0 * b + 3.0 * c + 4.0 * d + 5.0 * e + 6.0 * f + 7.0 * g + 8.0 * h
    }

    extern "win64" fn short_and_pointer(flag: i16, text: *const u16, count: i32) -> *const u16 {
        assert_eq!(flag, -1);
        assert_eq!(count, 3);
        text
    }

    #[test]
    fn passes_doubles_integers_and_pointers_in_any_position() {
        let pointed = 4.0f64;
        let slots = [
            1.0f64.to_bits(),
            2u64,
            &raw const pointed as u64,
            5.0f64.to_bits(),
            6.0f64.to_bits(),
            7u64,
            8.0f64.to_bits(),
        ];
        // SAFETY: the slots match `mixed`'s signature.
        let returned = unsafe { call(mixed as *const c_void, &slots) };
        assert_eq!(
            returned.xmm0,
            1.0 + 20.0 + 400.0 + 5_000.0 + 60_000.0 + 7e5 + 8e6
        );
    }

    #[test]
    fn calls_without_arguments() {
        // SAFETY: `none` takes no arguments.
        let returned = unsafe { call(none as *const c_void, &[]) };
        assert_eq!(returned.rax, 42);
    }

    #[test]
    fn eight_doubles_use_registers_and_stack() {
        let slots: Vec<u64> = (1..=8).map(|n| f64::from(n).to_bits()).collect();
        // SAFETY: the slots match `eight`'s signature.
        let returned = unsafe { call(eight as *const c_void, &slots) };
        assert_eq!(
            returned.xmm0,
            (1..=8).map(|n| f64::from(n * n)).sum::<f64>()
        );
    }

    #[test]
    fn returns_integers_and_pointers_in_rax() {
        let text = [3u16, 1, 2, 3];
        let slots = [(-1i64) as u64, text.as_ptr() as u64, 3];
        // SAFETY: the slots match `short_and_pointer`'s signature.
        let returned = unsafe { call(short_and_pointer as *const c_void, &slots) };
        assert_eq!(returned.rax, text.as_ptr() as u64);
    }
}
