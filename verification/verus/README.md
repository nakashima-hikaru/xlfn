# Verus verification

This directory contains implementation-oriented protocol and ownership proofs.
Shared transition and control expressions connect parts of these proofs to
production Rust. The remaining native representation obligations are listed in
[the worklist](REFINEMENT_WORKLIST.md); passing model proofs does not establish
an end-to-end proof of the native implementation.

The verification layers have distinct scopes:

| Layer | Scope |
| --- | --- |
| [Lean](../../formal/README.md) | Lifecycle, shutdown and temporal ownership protocols |
| Verus | Shared arithmetic/control expressions and resource-backed protocol models |
| Loom | Exhaustive or explicitly bounded modeled memory-order interleavings |
| Miri | Executed pointer, aliasing and ownership paths under both borrow models |

## Maintained proof targets

| Target | Shared or modeled behavior | Remaining native boundary |
| --- | --- | --- |
| `operation_gate` | Admission closure and permit conservation; shared quarantine claim/completion and RTD preparation/revocation | Native guard and owner lifetime; quarantine lock/identity/owner composition; RTD catalog lock and quotas |
| `cache_lease` | Pin/observation resources, shared lookup, retirement and heap-permission recovery | Native pin field, resident index, queue cutoff and allocation recovery |
| `handle_domain` | Retained observations, publication, batch recovery and post-destructor debt accounting | Native binding/debt fields, queue history and Drop |

The shared primitives (`sealable_counter`, `drain_gate`, `published_owner`,
`rotating_read_domain` and `service_slot`) come from the
[`quiescent`](https://github.com/nakashima-hikaru/quiescent) crate, whose
repository verifies those proof targets. `cache_lease` and `handle_domain`
compose its rotating read domain, drain gate and published owner models from
the byte-identical copy in [`quiescent/`](quiescent/README.md); `just
verus-audit` rejects drift between that copy and the locked crate.

Native consuming service transactions bind publication and recovery to one
slot/lane and retain its transition lock. Published/withdrawn owners retain their
allocations on abandonment; quarantined owners have no ordinary payload Drop.
Normal slot and retirement-domain destruction drains before releasing queued
payloads. Gate management uses a separate exclusive claim, and admission uses
borrowed or lifetime-contracted detached permits. Rotating transactions alone
mint scoped generation/queue recovery capabilities. Retirement registration
exposes append and count operations over sealed Vec/SmallVec storage. Queue
extraction stays non-dropping until kernel queue/transition guards end; only
then does the owning retirement domain return a disposable batch. This
certifies its own guards, not arbitrary caller-held table locks. Handle
destruction debt remains attached to the downstream batch until payload Drop
completes. The table publication/registration pairing remains a small native
trusted boundary.

Binding changes are unique transactions. A checked rollback request binds the
opening issuer, attempt and installed claim before dispatch; cleanup accepts no
independent installed binding. Teardown owns the empty binding through resource
certification and logical commit. Only the final consuming completion can issue
boundary success after releasing that binding. Terminal failures retain their
progressed phase and claim; claim return and quarantine are one canonical
transition if binding release fails after logical close. Quota counts remain capacity accounting,
not destruction barriers.

The private-API compile checks enforce these Rust interface restrictions. The
Verus targets retain their stated abstract/shared-expression scopes; they do not
mechanically prove all native capability wiring, allocation identity or Box/Drop
recovery. Detached owner lifetime remains a caller obligation even in types with
terminal-draining destructors.

Cache pins use `AtomicU32` in production; admission counters remain `usize`.
Both-width arithmetic proofs alone do not establish this mixed-width native
composition. Verus objects and vstd atomics are separate from the production
fields unless a specific source connection is stated.

Invariant identifiers link corresponding Lean, Verus and Rust obligations.
They do not constitute a mechanically checked cross-prover theorem. See
[TCB.md](TCB.md) for trusted primitives, audit policy and claim limits, and
[NATIVE_ADAPTER_PLAN.md](NATIVE_ADAPTER_PLAN.md) for remaining implementation work.

## Running verification

The installer needs `bash`, `curl`, `unzip`, `uv` and `rustup`. The uv project in `tools/` selects Python 3.15:

```bash
./tools/install_verus.sh
just verus-audit
just verus
```

The installer checks the pinned release against
`tools/verus_release_sha256.json`, reads the required Rust toolchain from the
release's `version.json`, and checks that Verus starts. It refuses an existing
destination. The default destination is
`~/.local/share/xlfn/verus/<version>/<platform>`; add it to `PATH` or supply a new
dedicated directory as the first argument. Updating the verifier requires
reviewing and committing the corresponding platform hashes.

`just verus` runs the TCB compliance audit (`just verus-audit`) and verifies
all three maintained proof targets directly with Verus.

```bash
# List proof entry points without invoking Verus.
uv run --project tools --locked python -B -m xlfn_tools.check_verus_refinement --list

# Save timings locally when diagnosing verification throughput.
uv run --project tools --locked python -B -m xlfn_tools.check_verus_refinement --jobs 2 --report /tmp/verus-timings.json
```
