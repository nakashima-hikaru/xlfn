//! State owned by one Excel-visible call.
//!
//! Invocation storage owns permits and the scratch scope borrowed by
//! synchronous input conversion. Its call lifetime is generative, so values
//! containing that lifetime cannot escape the generated Excel call. The scratch
//! allocator deliberately exposes only operations whose results are `Copy`
//! slices; arbitrary destructor-bearing values do not belong in this call-local
//! storage.

use crate::XllResult;
#[cfg(feature = "handles")]
use ghost_cell::GhostCell;
use ghost_cell::GhostToken;
use std::cell::{Cell, LazyCell};
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;

const MAX_CALL_SCRATCH_BYTES: usize = crate::value::MAX_ARRAY_BYTES;

// This bounds *idle* allocator capacity, not the per-call logical byte budget.
// Keep common small conversions warm without retaining a large worksheet.
const MAX_IDLE_ARENA_BYTES: usize = 64 * 1024;

thread_local! {
    // Only admitted calls to process-resident add-ins may access this slot.
    // Owned memory on an Excel thread is not safe across physical DLL unload.
    static IDLE_ARENA: Cell<Option<bumpalo::Bump>> = const { Cell::new(None) };
}

// A u32 covers the entire logical budget on both supported pointer widths
// and leaves the inactive/active policy within the call's existing stack budget.
const _: () = assert!(MAX_CALL_SCRATCH_BYTES <= u32::MAX as usize);

struct ActiveScratch {
    arena: bumpalo::Bump,
    requested_bytes: Cell<u32>,
    reuse: bool,
}

impl ActiveScratch {
    fn new(reuse: bool) -> Self {
        let arena = if reuse {
            IDLE_ARENA
                .try_with(Cell::take)
                .ok()
                .flatten()
                .unwrap_or_default()
        } else {
            bumpalo::Bump::new()
        };
        Self {
            arena,
            requested_bytes: Cell::new(0),
            reuse,
        }
    }
}

pub(crate) struct CallScratch {
    // The initializer cannot call user code. A conversion panic can leave a
    // conservative charge but never invalidates a slice loaned to this call.
    active: AssertUnwindSafe<LazyCell<ActiveScratch, fn() -> ActiveScratch>>,
}

impl CallScratch {
    #[inline]
    fn new(reuse: bool) -> Self {
        let init: fn() -> ActiveScratch = if reuse {
            || ActiveScratch::new(true)
        } else {
            || ActiveScratch::new(false)
        };
        Self {
            active: AssertUnwindSafe(LazyCell::new(init)),
        }
    }

    // Keep policy selection and LazyCell initialization out of the generic
    // per-element conversion loop. The latter benefits from the caller's
    // concrete element decoder; there is only one charge per slice.
    #[inline(never)]
    fn charged_arena(&self, bytes: usize) -> XllResult<&bumpalo::Bump> {
        if bytes > MAX_CALL_SCRATCH_BYTES {
            return Err(crate::XllError::OVERLOADED);
        }
        let active = LazyCell::force(&self.active);
        let total = (active.requested_bytes.get() as usize)
            .checked_add(bytes)
            .filter(|&total| total <= MAX_CALL_SCRATCH_BYTES)
            .ok_or(crate::XllError::OVERLOADED)?;
        active.requested_bytes.set(total as u32);
        Ok(&active.arena)
    }

    #[cfg(test)]
    pub(crate) fn allocated_bytes(&self) -> usize {
        LazyCell::get(&self.active).map_or(0, |active| active.arena.allocated_bytes())
    }

    #[inline(always)]
    pub(crate) fn collect_copy<T: Copy>(
        &self,
        len: usize,
        mut build: impl FnMut(usize) -> XllResult<T>,
    ) -> XllResult<&[T]> {
        self.fill_copy(len, |out| {
            for index in 0..len {
                out.push(build(index)?);
            }
            Ok(())
        })
    }

    #[inline(always)]
    pub(crate) fn fill_copy<T: Copy>(
        &self,
        len: usize,
        fill: impl FnOnce(&mut ScratchWriter<'_, T>) -> XllResult<()>,
    ) -> XllResult<&[T]> {
        if len == 0 {
            return Ok(&[]);
        }
        let arena = self.charged_arena(
            len.checked_mul(std::mem::size_of::<T>())
                .ok_or(crate::XllError::OVERLOADED)?,
        )?;
        let slots = arena
            .try_alloc_slice_fill_with(len, |_| std::mem::MaybeUninit::<T>::uninit())
            .map_err(|_| crate::XllError::OVERLOADED)?;
        let mut writer = ScratchWriter { slots, count: 0 };
        fill(&mut writer)?;
        assert_eq!(
            writer.count, len,
            "scratch fill must supply the requested length"
        );
        // SAFETY: push is the sole writer, advancing count only after writing
        // the slot. No slice escapes an error, unwind or incomplete fill.
        Ok(unsafe { writer.slots[..writer.count].assume_init_ref() })
    }
}

pub(crate) struct ScratchWriter<'slots, T: Copy> {
    slots: &'slots mut [std::mem::MaybeUninit<T>],
    count: usize,
}
impl<T: Copy> ScratchWriter<'_, T> {
    #[inline(always)]
    pub(crate) fn push(&mut self, value: T) {
        self.slots[self.count].write(value);
        self.count += 1;
    }
}

impl Drop for ActiveScratch {
    fn drop(&mut self) {
        if self.reuse {
            // Exclusive access: every slice and its call brand are gone. No
            // permit, charge, slice length, or initialized T crosses calls.
            self.arena.reset();
            if self.arena.allocated_bytes_including_metadata() <= MAX_IDLE_ARENA_BYTES {
                let arena = std::mem::take(&mut self.arena);
                // Reentrant calls may return another idle arena; drop that
                // outside TLS. During TLS teardown the closure drops ours.
                let _ = IDLE_ARENA.try_with(|slot| slot.replace(Some(arena)));
            }
        }
    }
}

#[cfg(feature = "handles")]
mod permits;
#[cfg(feature = "handles")]
type HandlePermits = permits::Retained<crate::handle::HandleDomainPermit>;

#[cfg(feature = "handles")]
#[derive(Clone, Copy)]
enum HandleWitnessSource<'scope> {
    Scope {
        _scope: std::marker::PhantomData<&'scope CallScope<'scope>>,
        domain: std::ptr::NonNull<crate::handle::HandleReadDomain>,
    },
    #[cfg(test)]
    Permit(&'scope crate::handle::HandleDomainPermit),
}

/// Borrows the scratch field in permit-retaining storage, or an owning test permit.
/// Witness construction stays private to the code that retains its permits.
#[derive(Clone, Copy)]
#[cfg(feature = "handles")]
pub(crate) struct HandleDomainWitness<'scope> {
    source: HandleWitnessSource<'scope>,
}
#[cfg(feature = "handles")]
impl<'scope> HandleDomainWitness<'scope> {
    #[cfg(test)]
    pub(crate) fn from_permit(permit: &'scope crate::handle::HandleDomainPermit) -> Self {
        Self {
            source: HandleWitnessSource::Permit(permit),
        }
    }
    #[inline]
    pub(crate) fn domain(&self) -> std::ptr::NonNull<crate::handle::HandleReadDomain> {
        match self.source {
            HandleWitnessSource::Scope { domain, .. } => domain,
            #[cfg(test)]
            HandleWitnessSource::Permit(permit) => permit.domain(),
        }
    }
}

/// A generative lifetime token for call-local input storage.
///
/// This token does not authorize Excel callbacks. Host authority is carried
/// separately by the frame created at an actual Excel entrypoint.
#[doc(hidden)]
pub struct CallScope<'call> {
    scratch: CallScratch,
    lifetime: PhantomData<&'call mut &'call ()>,
}

impl<'call> CallScope<'call> {
    #[inline]
    fn new(reuse: bool) -> Self {
        Self {
            scratch: CallScratch::new(reuse),
            lifetime: PhantomData,
        }
    }
    pub(crate) fn scratch(&'call self) -> &'call CallScratch {
        &self.scratch
    }
}

/// Invocation-owned permits and scratch, with private construction and fields.
/// Binding permits are append-only. They drop before the enclosing service
/// permit, including during unwinding.
/// The fresh GhostCell brand is independent of the invariant call lifetime.
#[doc(hidden)]
pub struct CallStorage<'brand, 'call> {
    #[cfg(feature = "handles")]
    handle_permits: GhostCell<'brand, HandlePermits>,
    #[cfg(feature = "handles")]
    handle_service: crate::handle::ResolvedFormulaHandleService,
    #[cfg(not(feature = "handles"))]
    brand: PhantomData<&'brand mut &'brand ()>,
    scope: CallScope<'call>,
}
impl<'brand, 'call> CallStorage<'brand, 'call> {
    fn new() -> Self {
        Self::with_scratch_policy(false)
    }
    #[inline]
    fn with_scratch_policy(reuse: bool) -> Self {
        Self {
            #[cfg(feature = "handles")]
            handle_permits: GhostCell::new(HandlePermits::Empty),
            #[cfg(feature = "handles")]
            handle_service: std::cell::OnceCell::new(),
            #[cfg(not(feature = "handles"))]
            brand: PhantomData,
            scope: CallScope::new(reuse),
        }
    }
    #[cfg(feature = "handles")]
    pub(crate) fn handle_resolver(
        &'call self,
        slot: &'call crate::handle::FormulaHandleServiceSlot,
    ) -> crate::handle::FormulaHandleServiceResolver<'call> {
        // SAFETY: private generative construction and invariant 'call require
        // an enclosing slot owner. The scope releases its cache before the
        // owner can move or drop, including during unwinding.
        unsafe { crate::handle::FormulaHandleServiceResolver::new(slot, &self.handle_service) }
    }

    pub(crate) fn scope(&'call self) -> &'call CallScope<'call> {
        &self.scope
    }
    /// The result borrows storage, never the short mutable token borrow.
    #[inline]
    #[cfg(feature = "handles")]
    pub(crate) fn enter_handle_domain(
        &'call self,
        token: &mut GhostToken<'brand>,
        domain: &'call crate::handle::HandleReadDomain,
    ) -> XllResult<crate::handle::HandleDomainWitness<'call>> {
        let domain_ptr = std::ptr::NonNull::from(domain);
        {
            let permits = self.handle_permits.borrow_mut(token);
            let retained = match &*permits {
                HandlePermits::Empty => false,
                HandlePermits::Single(permit) => permit.domain() == domain_ptr,
                HandlePermits::Multiple(list) => list.iter().any(|p| p.domain() == domain_ptr),
            };
            if !retained {
                // SAFETY: private generative construction and invariant 'call
                // exclude operation-local domain owners. The enclosing owner
                // outlives storage and all permits, including their maintenance
                // tails. No operation removes a retained permit before teardown.
                let permit = unsafe { domain.enter_owned()? };
                permits.insert(permit);
            }
        }
        // The only production scope-witness construction. Borrowing the scope
        // field through this storage borrow keeps the entire owner alive.
        Ok(HandleDomainWitness {
            source: HandleWitnessSource::Scope {
                _scope: std::marker::PhantomData,
                domain: domain_ptr,
            },
        })
    }
}

/// Runs decoding under fresh independent GhostCell and call lifetime brands.
#[doc(hidden)]
pub fn with_branded_call_scope<R>(
    operation: impl for<'brand, 'call> FnOnce(
        &'call CallStorage<'brand, 'call>,
        GhostToken<'brand>,
    ) -> R,
) -> R {
    GhostToken::new(|token| {
        let storage = CallStorage::new();
        operation(&storage, token)
    })
}

/// Reborrows an enclosing owner for the invariant lifetime of call storage.
#[doc(hidden)]
pub fn with_branded_call_scope_and_state<S, R>(
    state: &S,
    operation: impl for<'brand, 'call> FnOnce(
        &'call S,
        &'call CallStorage<'brand, 'call>,
        GhostToken<'brand>,
    ) -> R,
) -> R {
    GhostToken::new(|token| {
        let storage = CallStorage::new();
        operation(state, &storage, token)
    })
}

/// Runs an operation under a fresh lifetime that cannot escape in its result.
/// This memory scope never grants or resets Excel callback authority.
#[doc(hidden)]
pub fn with_excel_call_scope<R>(
    operation: impl for<'scope> FnOnce(&'scope CallScope<'scope>) -> R,
) -> R {
    let scope = CallScope::new(false);
    operation(&scope)
}

/// Runs an operation under a fresh call scope while borrowing existing state.
/// This memory scope never grants or resets Excel callback authority.
#[doc(hidden)]
pub fn with_excel_call_scope_and_state<S, R>(
    state: &S,
    operation: impl for<'scope> FnOnce(&'scope S, &'scope CallScope<'scope>) -> R,
) -> R {
    let scope = CallScope::new(false);
    operation(state, &scope)
}

/// Runs an operation under a fresh call scope while reborrowing the already
/// entered runtime call guard for exactly that scope. Generation-scoped
/// services therefore come from the guard's pinned publication without
/// extending the guard's borrow into the generated call frame.
#[cfg(feature = "bench-internals")]
pub(crate) fn with_excel_call_scope_and_call<A: crate::Addin, R>(
    call: &crate::runtime::CallGuard<'_, A>,
    operation: impl for<'brand, 'call> FnOnce(
        &'call crate::runtime::CallGuard<'_, A>,
        &'call CallStorage<'brand, 'call>,
        GhostToken<'brand>,
    ) -> R,
) -> R {
    GhostToken::new(|token| {
        let storage = CallStorage::with_scratch_policy(call.reuses_input_scratch());
        operation(call, &storage, token)
    })
}

/// Reborrows entrypoint authority alongside a fresh invocation-owned token.
/// This cannot be entered without the session issued by the Excel entrypoint.
#[inline]
pub(crate) fn with_excel_callback_scope_and_call<A: crate::Addin, R>(
    call: &crate::runtime::CallGuard<'_, A>,
    callbacks: &crate::host_callback::HostCallbackSession,
    operation: impl for<'brand, 'call> FnOnce(
        &'call crate::runtime::CallGuard<'_, A>,
        &'call CallStorage<'brand, 'call>,
        GhostToken<'brand>,
        &'call crate::host_callback::HostCallbackSession,
    ) -> R,
) -> R {
    GhostToken::new(|token| {
        let storage = CallStorage::with_scratch_policy(call.reuses_input_scratch());
        operation(call, &storage, token, callbacks)
    })
}

#[cfg(test)]
mod scratch_tests {
    #[cfg(feature = "handles")]
    #[test]
    fn miri_ghostcell_repeated_domain_registration_retains_one_permit() {
        let domain = crate::handle::HandleReadDomain::new();
        super::with_branded_call_scope_and_state(&domain, |domain, storage, mut token| {
            let first = storage.enter_handle_domain(&mut token, domain).unwrap();
            let second = storage.enter_handle_domain(&mut token, domain).unwrap();
            assert_eq!(first.domain(), second.domain());
            assert!(matches!(
                storage.handle_permits.borrow(&token),
                super::HandlePermits::Single(_)
            ));
        });
    }

    #[cfg(all(feature = "handles", target_pointer_width = "64"))]
    #[test]
    fn ghostcell_storage_preserves_layout_budget() {
        use std::mem::size_of;
        // Removing UTF-8 scratch decoding shrinks invocation storage further.
        assert!(size_of::<super::CallStorage<'_, '_>>() <= 96);
        assert_eq!(size_of::<ghost_cell::GhostToken<'_>>(), 0);
        assert_eq!(size_of::<super::HandleDomainWitness<'_>>(), 16);
        assert!(size_of::<crate::value::DecodeCallContext<'_, '_>>() <= 80);
        assert!(
            size_of::<crate::value::ArgumentContext<'_, '_, crate::value::PlainInputMode>>() <= 80
        );
        static_assertions::assert_not_impl_any!(super::CallStorage<'static, 'static>: Send, Sync);
        static_assertions::assert_not_impl_any!(crate::value::DecodeCallContext<'static, 'static>: Send, Sync);
    }
}

#[cfg(test)]
#[path = "call/scratch_tests.rs"]
mod scratch_budget_tests;
