use super::publication::{ObjectAllocation, PublicationReservation};
use super::registry::HandleRegistrySealed;
use super::{
    ExcelHandleObject, Handle, HandleAlias, HandlePrepareState, HandleRefinementHooks, HandleStore,
    HandleTopicKey, Initialization, InitializationPtr, PrepareDecision, PublishedTopicPtr,
    PublishedTopicState, TopicRemoval, TopicTable,
};
#[cfg(any(target_os = "windows", test))]
use super::{FormulaLifetimeGeneration, FormulaObserverId};
use crate::generation::RuntimeGeneration;
use crate::generation::TopicGeneration;
use crate::sync::{Condvar, Mutex};
use crate::{XllError, XllResult};
#[cfg(feature = "handles")]
use std::cell::OnceCell;
use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;

/// Unpublished inputs carry no destination registry. The reservation alone
/// chooses the destination, preventing a pending binding from one runtime
/// being combined with another runtime's publication and rollback.
pub(super) enum PreparedHandleObject<'scope, T: ExcelHandleObject> {
    New(T),
    Existing(HandleAlias<'scope, T>),
}

type InlineToken = arrayvec::ArrayString<{ super::token::HANDLE_TOKEN_LENGTH }>;

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum HandlePreparation {
    Published { token: String },
    Reused { token: InlineToken },
}

impl HandlePreparation {
    pub(crate) fn into_token(self) -> String {
        match self {
            Self::Published { token } => token,
            Self::Reused { token } => token.as_str().to_owned(),
        }
    }

    fn reused(token: &str) -> Self {
        // Every production topic owns a canonically formatted token. Copy
        // it while the read lease is live; no borrowed bytes escape.
        Self::Reused {
            token: InlineToken::from(token).expect("bounded handle token"),
        }
    }

    #[cfg(feature = "handles")]
    pub(crate) fn into_output(self) -> XllResult<crate::return_abi::XlScalarOutput> {
        let token = match &self {
            Self::Published { token } => token.as_str(),
            Self::Reused { token } => token.as_str(),
        };
        crate::return_abi::XlScalarOutput::from_token(token)
    }

    #[cfg(test)]
    pub(crate) fn is_published(&self) -> bool {
        matches!(self, Self::Published { .. })
    }
}

enum WarmOutcome<F> {
    Hit(HandlePreparation),
    Miss(F),
}

thread_local! {
    // The address is used only as identity. The guard borrows the service
    // until the corresponding entry leaves this thread's stack.
    static ACTIVE_HANDLE_INITIALIZATIONS: RefCell<Vec<(*const FormulaHandleService, HandleTopicKey)>> =
        const { RefCell::new(Vec::new()) };
}

struct HandleInitializationGuard<'service> {
    service: &'service FormulaHandleService,
    key: HandleTopicKey,
    _thread_affine: PhantomData<Rc<()>>,
}

#[cfg(test)]
static_assertions::assert_not_impl_any!(HandleInitializationGuard<'static>: Send, Sync);

impl<'service> HandleInitializationGuard<'service> {
    fn enter(service: &'service FormulaHandleService, key: HandleTopicKey) -> XllResult<Self> {
        ACTIVE_HANDLE_INITIALIZATIONS.with(|active| {
            let mut active = active.borrow_mut();
            let identity = (std::ptr::from_ref(service), key);
            if active.contains(&identity) {
                return Err(XllError::REENTRANT_CALL);
            }
            active.push(identity);
            Ok(Self {
                service,
                key,
                _thread_affine: PhantomData,
            })
        })
    }
}

impl Drop for HandleInitializationGuard<'_> {
    fn drop(&mut self) {
        ACTIVE_HANDLE_INITIALIZATIONS.with(|active| {
            let popped = active
                .borrow_mut()
                .pop()
                .expect("handle initialization stack remains balanced");
            debug_assert_eq!(popped, (std::ptr::from_ref(self.service), self.key));
        });
    }
}

/// Runtime-owned handle topics. Application code never inserts or removes
/// entries directly; generated UDF boundaries and Excel RTD callbacks do so.
pub(crate) struct FormulaHandleService {
    pub(super) store: HandleStore,
    pub(super) topics: TopicTable,
    pub(super) prepares: HandlePrepareState,
    pub(super) refinement: HandleRefinementHooks,
}

impl FormulaHandleService {
    pub(crate) fn try_new(maximum_bindings: u32) -> XllResult<Self> {
        let store = HandleStore::try_new(maximum_bindings)?;
        #[cfg(any(test, feature = "refinement"))]
        let registry_session = store.session();
        Ok(Self {
            store,
            topics: TopicTable::new(),
            prepares: HandlePrepareState::new(),
            refinement: HandleRefinementHooks::new(
                #[cfg(any(test, feature = "refinement"))]
                registry_session,
            ),
        })
    }

    #[cfg(any(test, feature = "refinement"))]
    pub(crate) fn set_trace_sink(&self, trace: crate::shutdown_trace::ShutdownTraceHandle) {
        self.store.set_trace_sink(trace);
    }

    pub(super) fn refinement_token(&self, token: &str) -> super::TokenWire {
        self.refinement.token_payload(&self.store, token)
    }

    #[cfg(test)]
    pub(crate) fn refinement_trace_json(&self) -> String {
        self.refinement.trace_json()
    }

    #[cfg(all(target_os = "windows", any(test, feature = "refinement")))]
    pub(crate) fn lifetime_trace(&self) -> Option<crate::shutdown_trace::ShutdownTraceHandle> {
        self.store.trace_handle()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn new(maximum_bindings: u32) -> Self {
        Self::try_new(maximum_bindings).expect("test host provides an OS CSPRNG")
    }

    #[cfg(test)]
    pub(crate) fn prepare<T, K>(
        &self,
        key: K,
        create: impl FnOnce() -> XllResult<T>,
    ) -> XllResult<HandlePreparation>
    where
        T: ExcelHandleObject,
        K: Into<HandleTopicKey>,
    {
        self.prepare_observed(key, create, |_, _| Ok(()))
    }

    pub(crate) fn observe_existing(
        &self,
        key: HandleTopicKey,
        lifetime_key: String,
        token: String,
        generation: TopicGeneration,
        observe: impl FnOnce(&str, &str) -> XllResult<()>,
    ) -> XllResult<HandlePreparation> {
        observe(&lifetime_key, &token)?;
        self.topics.is_current(key, generation, &token)?;
        Ok(HandlePreparation::reused(&token))
    }

    pub(super) fn commit_publication(
        &self,
        key: HandleTopicKey,
        generation: TopicGeneration,
        initialization: &InitializationPtr,
        publication: PublishedTopicPtr,
        token: &str,
    ) -> XllResult<()> {
        // A provisional snapshot lets readers that raced with the publication
        // fall back to the canonical single-flight path. Make it Live only
        // after the initialization marker is removed.
        let token_wire = self.refinement_token(token);
        self.topics
            .commit_publication(key, generation, initialization, publication, || {
                self.refinement.observe_commit_and_activate(
                    &key,
                    initialization.refinement_id,
                    token_wire,
                );
                self.refinement
                    .observe_finish_initializer(initialization.refinement_id);
            })?;

        initialization.complete();
        Ok(())
    }

    pub(crate) fn prepare_observed<T, K>(
        &self,
        key: K,
        create: impl FnOnce() -> XllResult<T>,
        observe: impl FnOnce(&str, &str) -> XllResult<()>,
    ) -> XllResult<HandlePreparation>
    where
        T: ExcelHandleObject,
        K: Into<HandleTopicKey>,
    {
        self.prepare_observed_object::<T, K>(
            key,
            || create().map(PreparedHandleObject::New),
            observe,
        )
    }

    pub(crate) fn prepare_observed_alias<T, K>(
        &self,
        key: K,
        object: HandleAlias<'_, T>,
        observe: impl FnOnce(&str, &str) -> XllResult<()>,
    ) -> XllResult<HandlePreparation>
    where
        T: ExcelHandleObject,
        K: Into<HandleTopicKey>,
    {
        self.prepare_observed_object::<T, K>(
            key,
            || Ok(PreparedHandleObject::Existing(object)),
            observe,
        )
    }

    fn prepare_observed_object<'scope, T, K>(
        &self,
        key: K,
        create: impl FnOnce() -> XllResult<PreparedHandleObject<'scope, T>>,
        observe: impl FnOnce(&str, &str) -> XllResult<()>,
    ) -> XllResult<HandlePreparation>
    where
        T: ExcelHandleObject,
        K: Into<HandleTopicKey>,
    {
        let key = key.into();
        let _active_initialization = HandleInitializationGuard::enter(self, key)?;
        let _prepare = self.prepares.try_enter().ok_or(XllError::CLOSING)?;
        let _refinement_prepare = self.refinement.observe_prepare();
        let observe = match self.prepare_warm(key, observe)? {
            WarmOutcome::Hit(preparation) => return Ok(preparation),
            WarmOutcome::Miss(observe) => observe,
        };

        let owner = std::thread::current().id();
        let (initialization, generation) = loop {
            let decision = self.topics.prepare_decision(key, owner, || {
                let refinement_id = self.refinement.observe_allocate_initializer_id();
                Initialization {
                    owner,
                    owner_done: AtomicBool::new(false),
                    wait: Mutex::new(()),
                    completed: Condvar::new(),
                    refinement_id,
                    #[cfg(test)]
                    waiters: std::sync::atomic::AtomicUsize::new(0),
                }
            })?;
            match decision {
                PrepareDecision::Wait { initialization } => {
                    initialization.wait_until_done_or_closed(&self.topics);
                }
                PrepareDecision::Initialize {
                    initialization,
                    generation,
                } => {
                    self.refinement
                        .observe_begin_initializer(&key, initialization.refinement_id);
                    break (initialization, generation);
                }
                PrepareDecision::Existing {
                    token,
                    lifetime_key,
                    generation,
                } => return self.observe_existing(key, lifetime_key, token, generation, observe),
            }
        };

        //
        // Cold path: no existing topic, invoke the factory.
        //
        let initialization_id = initialization.refinement_id;
        let publication_reservation =
            PublicationReservation::new(self, key, generation, initialization);
        let prepared = create()?;
        let publication_txn = publication_reservation.insert_object::<T>(prepared)?;
        let parsed = self.refinement_token(publication_txn.token());
        if publication_txn.allocation() == &ObjectAllocation::Reused {
            self.refinement
                .observe_insert_pending_reuse(&key, initialization_id, parsed);
        } else {
            self.refinement
                .observe_insert_pending_fresh(&key, initialization_id);
        }
        let publication_token = parsed;
        let publication_txn =
            publication_txn.publish_and_observe(observe, |_publication, lifetime_key| {
                self.refinement.observe_publish_and_install(
                    &key,
                    initialization_id,
                    publication_token,
                    lifetime_key,
                );
            })?;
        let token = publication_txn.commit()?;
        Ok(HandlePreparation::Published { token })
    }

    /// A miss returns the uncalled observer to the caller for cold preparation.
    fn prepare_warm<F>(&self, key: HandleTopicKey, observe: F) -> XllResult<WarmOutcome<F>>
    where
        F: FnOnce(&str, &str) -> XllResult<()>,
    {
        let lease = self.topics.enter_read_lease()?;
        let Some(publication) = lease.load(&key) else {
            return Ok(WarmOutcome::Miss(observe));
        };
        if publication.state() != PublishedTopicState::Live {
            return Ok(WarmOutcome::Miss(observe));
        }

        let reader_id = self.refinement.observe_begin_warm_read(&key);
        let observed = observe(&publication.lifetime_key, &publication.token);
        if let Err(error) = observed {
            match publication.state() {
                PublishedTopicState::Live => self.refinement.observe_fail_warm_read(reader_id),
                PublishedTopicState::Stale | PublishedTopicState::Closing => {
                    self.refinement.observe_abandon_warm_read(reader_id)
                }
                PublishedTopicState::Provisional => {}
            }
            drop(lease);
            return Err(error);
        }

        let result = match publication.state() {
            PublishedTopicState::Live => {
                self.refinement.observe_finish_warm_read(reader_id);
                Ok(WarmOutcome::Hit(HandlePreparation::reused(
                    &publication.token,
                )))
            }
            PublishedTopicState::Closing => {
                self.refinement.observe_abandon_warm_read(reader_id);
                Err(XllError::CLOSING)
            }
            PublishedTopicState::Provisional | PublishedTopicState::Stale => {
                self.refinement.observe_abandon_warm_read(reader_id);
                Err(XllError::STALE_HANDLE)
            }
        };
        drop(lease);
        result
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn claim_lifetime(
        &self,
        lifetime_key: &str,
        lifetime_generation: FormulaLifetimeGeneration,
    ) -> XllResult<()> {
        let _key = self
            .topics
            .claim_lifetime(lifetime_key, lifetime_generation)?;
        self.refinement
            .observe_claim_lifetime(&_key, lifetime_generation);
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn connect(
        &self,
        lifetime_generation: FormulaLifetimeGeneration,
        topic_id: i32,
        lifetime_key: &str,
    ) -> XllResult<String> {
        let owner = FormulaObserverId {
            generation: lifetime_generation,
            topic_id,
        };
        let (key, token, created) =
            self.connect_inner(lifetime_generation, topic_id, lifetime_key)?;
        if created && let Err(error) = self.commit_connection(owner, key) {
            self.rollback_connection(owner, key);
            return Err(error);
        }
        Ok(token)
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn connect_inner(
        &self,
        lifetime_generation: FormulaLifetimeGeneration,
        topic_id: i32,
        lifetime_key: &str,
    ) -> XllResult<(HandleTopicKey, String, bool)> {
        let owner = FormulaObserverId {
            generation: lifetime_generation,
            topic_id,
        };
        let (key, token, created) =
            self.topics
                .connect(lifetime_generation, owner, lifetime_key)?;
        if created {
            self.refinement.observe_begin_connection(&key, owner);
        } else {
            self.refinement
                .observe_reuse_committed_connection(&key, owner);
        }
        Ok((key, token, created))
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn commit_connection(
        &self,
        owner: FormulaObserverId,
        key: HandleTopicKey,
    ) -> XllResult<()> {
        self.topics.commit_connection(owner, key)?;
        self.refinement.observe_commit_connection(&key, owner);
        Ok(())
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn rollback_connection(&self, owner: FormulaObserverId, key: HandleTopicKey) {
        if !self.topics.rollback_connection(owner, key) {
            return;
        }
        self.refinement.observe_rollback_connection(&key, owner);
    }

    #[cfg(test)]
    pub(crate) fn rollback(&self, lifetime_key: &str) {
        if let Some(removed) = self.topics.remove_by_lifetime_key(lifetime_key) {
            self.remove_topic_value(&removed, "handle topic rollback");
        }
    }

    fn remove_topic_value(&self, removed: &TopicRemoval, operation: &'static str) {
        let _ = self
            .store
            .remove_and_drop_with_observer(&removed.token, operation, |reusable| {
                self.observe_topic_removal(removed, reusable)
            });
    }

    #[cfg(any(test, feature = "refinement"))]
    fn observe_topic_removal(&self, removed: &TopicRemoval, reusable: bool) {
        let token_wire = self.refinement_token(&removed.token);
        if removed.was_provisional {
            if let Some(runtime_id) = removed.initialization_id {
                self.refinement
                    .observe_drain_pending(token_wire, runtime_id, reusable);
            }
        } else {
            self.refinement
                .observe_drain_published(token_wire, reusable);
        }
    }

    #[cfg(not(any(test, feature = "refinement")))]
    fn observe_topic_removal(&self, _: &TopicRemoval, _: bool) {}

    fn retire_topics(&self, removals: &[TopicRemoval]) {
        const OPERATION: &str = "handle lifetime termination";
        match removals {
            [] => (),
            [only] => self.remove_topic_value(only, OPERATION),
            batch => self.store.remove_batch(
                batch.iter().map(|item| item.token.as_str()),
                OPERATION,
                |index, reusable| self.observe_topic_removal(&batch[index], reusable),
            ),
        }
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn disconnect(&self, lifetime_generation: FormulaLifetimeGeneration, topic_id: i32) {
        let owner = FormulaObserverId {
            generation: lifetime_generation,
            topic_id,
        };
        let Some(removed) = self.topics.remove_by_observer(owner) else {
            return;
        };
        #[cfg(any(test, feature = "refinement"))]
        self.refinement.observe_disconnect(&removed.key, owner);
        self.remove_topic_value(&removed, "handle topic disconnect");
    }

    pub(crate) fn lookup<'call, T>(
        &'call self,
        context: &mut crate::value::DecodeCallContext<'_, 'call>,
        token: &str,
    ) -> XllResult<Handle<'call, T>>
    where
        T: ExcelHandleObject,
    {
        self.store.lookup(context, token)
    }

    pub(crate) fn seal(&self) -> XllResult<HandleRegistrySealed<'_>> {
        self.prepares.close_admission();
        self.store.begin_close();
        let initializations = self.topics.close();
        self.refinement.observe_seal_for_close();

        initializations.notify_and_wait();

        //
        // warm prepares are no longer represented in `initializing`.
        // Wait for every prepare_observed call that entered before or during
        // the close transition to leave before closing the registry.
        //
        self.prepares.wait_for_idle();

        let retired_topics = self.topics.seal_and_drain();
        drop(retired_topics);

        let result = self.store.seal();
        self.refinement.observe_close_registry();
        self.refinement.observe_finish_close();
        if result.is_ok() {
            self.refinement.observe_mark_returned_success();
        }
        result
    }

    #[cfg(any(target_os = "windows", test))]
    pub(crate) fn terminate_topics(&self, lifetime_generation: FormulaLifetimeGeneration) {
        let removals = self.topics.remove_generation(lifetime_generation);
        if !removals.is_empty() {
            self.refinement
                .observe_detach_generation(lifetime_generation);
        }
        self.retire_topics(&removals);
    }

    pub(crate) fn terminate_all_topics(&self) {
        let removals = self.topics.remove_all();
        self.retire_topics(&removals);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.store.len()
    }
}

#[cfg(target_os = "windows")]
impl FormulaHandleService {
    pub(crate) fn identity(&self) -> usize {
        self as *const Self as usize
    }
}

/// The handle runtime has stopped accepting work and its registry has removed
/// every live binding. The service keeps the generation alive until async
/// scoped tasks have drained and object/pin quiescence is certified.
pub(crate) struct FormulaHandleServiceSealed {
    generation: Option<RuntimeGeneration>,
    service: Option<Box<FormulaHandleService>>,
}

/// Only registry drain or an actually vacant service slot can issue this fact.
#[derive(Debug)]
pub(crate) struct HandlesQuiescent {
    generation: Option<RuntimeGeneration>,
}

impl HandlesQuiescent {
    pub(crate) const fn generation(&self) -> Option<RuntimeGeneration> {
        self.generation
    }

    pub(super) fn finish_registry(
        registry: super::registry::HandleRegistrySealed<'_>,
        generation: Option<RuntimeGeneration>,
    ) -> XllResult<Self> {
        registry.finish_quiescence()?;
        Ok(Self { generation })
    }
}

impl FormulaHandleServiceSealed {
    pub(crate) fn cleanup_issue(&self) -> Option<crate::shutdown::CleanupIssue> {
        self.service
            .as_ref()?
            .store
            .registry
            .cleanup_result()
            .err()
            .map(|error| crate::shutdown::CleanupIssue {
                component: "handle object disposal",
                kind: crate::shutdown::CleanupIssueKind::DisposalPanicked,
                error,
            })
    }

    pub(crate) fn absent_services(absent: crate::lifecycle::AbsentGenerationServices) -> Self {
        Self {
            generation: absent.generation(),
            service: None,
        }
    }

    fn from_slot(
        generation: RuntimeGeneration,
        slot: &FormulaHandleServiceSlot,
    ) -> XllResult<Self> {
        // Keep sealing and ownership transfer in one constructor. The slot
        // returns the exact service it sealed, and retains it on failure.
        // A borrowed registry proof cannot be paired with a different box.
        let sealed = slot
            .service
            .seal_with(|| (), |service| service.seal().map(|_| ()))
            .map_err(crate::error::map_service_slot_error)?;
        let (service, ()) = sealed.into_parts();
        Ok(Self {
            generation: Some(generation),
            service,
        })
    }

    pub(crate) fn finish(self) -> XllResult<crate::shutdown::HandlesQuiescent> {
        // Only certify teardown after the registry has no live objects or
        // pins. Drop retains an uncertified service instead of reclaiming it.
        match &self.service {
            Some(service) => service.store.seal()?.quiescent(self.generation),
            None => Ok(HandlesQuiescent {
                generation: self.generation,
            }),
        }
    }
}

impl Drop for FormulaHandleServiceSealed {
    fn drop(&mut self) {
        let Some(service) = self.service.take() else {
            return;
        };
        if service.store.registry.objects.finish_quiescence().is_err() {
            // Outstanding object capabilities require this exact owner to
            // remain allocated for the rest of the process lifetime.
            #[allow(clippy::mem_forget, reason = "cannot reclaim a pinned handle arena")]
            std::mem::forget(service);
        }
    }
}

#[cfg(feature = "handles")]
pub(crate) struct FormulaHandleServiceSlot {
    service: quiescent::service_slot::GenerationServiceSlot<
        crate::addin_impl::HandleConfig,
        FormulaHandleService,
        crate::XllError,
    >,
    #[cfg(any(test, feature = "refinement"))]
    trace: std::sync::OnceLock<crate::shutdown_trace::ShutdownTraceHandle>,
}

/// A non-owning read capability over the slot-owned `FormulaHandleService`.
/// The warm path acquires one drain permit and one atomic pointer load.
#[cfg(feature = "handles")]
pub(crate) type FormulaHandleServiceRead<'a> =
    quiescent::service_slot::GenerationServiceRead<'a, FormulaHandleService>;

#[cfg(feature = "handles")]
impl FormulaHandleServiceSlot {
    pub(crate) const fn new() -> Self {
        Self {
            service: quiescent::service_slot::GenerationServiceSlot::new(),
            #[cfg(any(test, feature = "refinement"))]
            trace: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn arm(&self, config: crate::addin_impl::HandleConfig) -> XllResult<()> {
        self.service
            .arm(config)
            .map_err(crate::error::map_service_slot_error)
    }

    /// Construct and publish the handle service as part of generation open.
    ///
    /// Handle service construction is deterministic from `HandleConfig` and
    /// does not depend on a first UDF call.  Keeping the initialization at the
    /// open boundary makes a published generation a usable handle generation;
    /// the generic slot remains lazy for services whose construction is truly
    /// demand-driven.
    #[cfg(test)]
    pub(crate) fn initialize(&self) -> XllResult<()> {
        self.initialize_prepared(None)
    }

    pub(crate) fn initialize_prepared(
        &self,
        prepared: Option<Box<FormulaHandleService>>,
    ) -> XllResult<()> {
        let _read = self.read_initialized(|config| match prepared {
            Some(service) => Ok(service),
            None => FormulaHandleService::try_new(config.maximum_bindings()).map(Box::new),
        })?;
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn disarm(&self) -> XllResult<()> {
        self.service
            .disarm()
            .map_err(crate::error::map_service_slot_error)
    }

    #[cfg(any(test, feature = "refinement"))]
    pub(crate) fn set_trace_sink(&self, trace: crate::shutdown_trace::ShutdownTraceHandle) {
        let _ = self.trace.set(triomphe::Arc::clone(&trace));
        self.service.with_published(|runtime| {
            if let Some(runtime) = runtime {
                runtime.set_trace_sink(trace);
            }
        });
    }

    #[inline]
    pub(crate) fn is_none(&self) -> bool {
        self.service.is_empty()
    }

    /// Acquire a read guard over the published `FormulaHandleService`.
    ///
    /// The warm path performs one admission increment and one pointer load.
    #[inline]
    pub(crate) fn read(&self) -> XllResult<FormulaHandleServiceRead<'_>> {
        self.read_initialized(|config| {
            FormulaHandleService::try_new(config.maximum_bindings()).map(Box::new)
        })
    }

    fn read_initialized(
        &self,
        initialize: impl FnOnce(crate::addin_impl::HandleConfig) -> XllResult<Box<FormulaHandleService>>,
    ) -> XllResult<FormulaHandleServiceRead<'_>> {
        self.service
            .read_with_hook(initialize, |_runtime| {
                #[cfg(any(test, feature = "refinement"))]
                if let Some(trace) = self.trace.get() {
                    _runtime.set_trace_sink(triomphe::Arc::clone(trace));
                }
            })
            .map_err(crate::error::map_service_slot_error)
    }

    /// Read an already-published service without initializing a cold slot.
    ///
    /// RTD shutdown uses this read-only probe from the generation service
    /// bundle. The handle slot itself remains independent of the RTD adapter.
    pub(crate) fn read_if_ready(&self) -> Option<FormulaHandleServiceRead<'_>> {
        self.service.read_if_ready()
    }

    pub(crate) fn seal(
        &self,
        generation: RuntimeGeneration,
    ) -> XllResult<crate::shutdown::HandlesSealed> {
        FormulaHandleServiceSealed::from_slot(generation, self)
    }
}

#[cfg(feature = "handles")]
pub(crate) type ResolvedFormulaHandleService = OnceCell<(
    std::ptr::NonNull<FormulaHandleServiceSlot>,
    XllResult<quiescent::service_slot::DetachedGenerationServiceRead<FormulaHandleService>>,
)>;

#[cfg(feature = "handles")]
pub(crate) struct FormulaHandleServiceResolver<'call> {
    slot: &'call FormulaHandleServiceSlot,
    resolved: &'call ResolvedFormulaHandleService,
}

#[cfg(feature = "handles")]
#[allow(
    unsafe_code,
    reason = "The generative call scope owns the detached read permit"
)]
impl<'call> FormulaHandleServiceResolver<'call> {
    #[inline]
    /// # Safety
    /// The cache must be destroyed before the slot can move or be dropped.
    pub(crate) const unsafe fn new(
        slot: &'call FormulaHandleServiceSlot,
        resolved: &'call ResolvedFormulaHandleService,
    ) -> Self {
        Self { slot, resolved }
    }

    /// The invocation owns the cached permit until after its binding readers
    /// have drained, so the returned service can borrow that same invocation.
    #[inline]
    pub(crate) fn get(&self) -> XllResult<&'call FormulaHandleService> {
        let issuer = std::ptr::NonNull::from(self.slot);
        let (slot, result) = self.resolved.get_or_init(|| {
            let read = self.slot.read().map(|read| {
                // SAFETY: new binds this cache to an enclosing slot owner.
                unsafe { read.detach() }
            });
            (issuer, read)
        });
        if *slot != issuer {
            return Err(XllError::CLOSING);
        }
        result.as_deref().map_err(Clone::clone)
    }
}
