# Vendored quiescent proof sources

The `cache_lease` and `handle_domain` proofs reuse the rotating read domain,
drain gate and published owner models from
[quiescent](https://github.com/nakashima-hikaru/quiescent). Those models
include quiescent's production transition expressions with `#[path]`, so this
directory mirrors the quiescent repository layout and keeps every file
byte-identical to its upstream copy:

- `src/` holds the shared transition expressions, identical to the locked
  `quiescent` crate that xlfn compiles against.
- `verification/verus/` holds the proof modules from the repository commit
  recorded in `VENDORED.json`. quiescent verifies these targets itself; xlfn
  only includes them.

`just verus-audit` runs `xlfn_tools.check_vendored_quiescent`, which fails if a
file was edited locally, if a `src/` file differs from the locked crate, or if
`VENDORED.json` names a different version than `Cargo.lock`.

To update after bumping quiescent, copy the same paths from the matching
quiescent commit, then regenerate the hashes in `VENDORED.json`.
