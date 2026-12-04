# Processing Counts

Counts describe processing outcomes, not proof of content preservation by
themselves. The payload, metadata, reconstruction and Photos custody gates still
decide whether a delivery is safe.

## Outcome Inventory

For a standard IMG/VID batch:

```text
processed = succeeded + failed + skipped + ignored
discovered = processed + unprocessed
```

The batch reconciles these equations after workers finish. Overflow, missing
terminal outcomes and more outcomes than discovered inputs are errors, not
clamped counts. For each standard IMG/VID worker with a bound launcher
inventory, the launcher checks its reported counts against the exact admitted
items before aggregation or finalization. If the report is incomplete or
contradictory, its aggregate counts and conversion bytes are unknown. The
worker exit observation and raw diagnostics remain available. Pause and
fail-fast both report remaining work. A stopped batch must not force its
progress bar to 100 percent.

A single planned IMG or VID source that fails its admission check before the
worker starts has one failed outcome and a null exit code. The launcher records
that refusal with the run and invocation IDs before publishing the count.
History distinguishes it from the rest of the queue that was never scheduled.
If the launcher cannot save that evidence, the counts stay unknown.

- `succeeded`: this route's required delivery proofs completed.
- `failed`: an explicit per-file failure; the source is retained.
- `skipped`: an intentional policy decision or valid checkpoint reuse, not a
  new conversion. Required source-preserving copies must succeed first.
- `ignored`: outside this processor's domain, not a delivery by this processor.
- `unprocessed`: no terminal result yet. In Photos workflows this also includes
  ready output that has not acquired the required library delivery proof.

Each processor's inventory is scoped to its own discovered candidates. Combined
IMG/VID totals sum processing outcomes, not necessarily unique filesystem files
or unique Photos assets. An item ignored by one processor may be owned by the
other. Resume counts describe valid entries in the current candidate set, not
all entries ever stored in a checkpoint.

## Evidence And Reporting

- Live image totals and the worker summary count each final file outcome once.
  Completing JXL encoding adds no delivery success. An XMP sidecar contributes
  one merge outcome after any permitted retry finishes.
- Conversion success rate is `succeeded / (succeeded + failed)`, displayed with
  its numerator/denominator and two rounded decimal places. Skipped,
  ignored and unprocessed items are excluded. With no active outcomes the rate
  is unavailable (`N/A`), not 100 percent.
- Conversion byte totals cover successful conversions only, not copied,
  checkpoint-reused, skipped or ignored input. Their labels make this scope
  explicit.
- Passthrough copies have a separate inventory: `total_files = copied +
  skipped + failed`. Excluded media/sidecars and traversal errors are reported
  separately. An existing destination is skipped only after content hashes
  match, not just file lengths. XMP merge and sidecar-fallback failures prevent
  the main copy from being counted as successful.
- Output count expectations come from terminal delivery outcomes and eligible
  passthrough results. They are not recomputed from a source tree that may have
  been cleaned. An incomplete scan fails closed. Matching counts do not imply
  matching identities or bytes; extra outputs remain an explicit warning.
  When counts agree but verification fails, the receipt reports the failed check
  with equal counts. History also recognizes older receipts that reported this
  case as zero fewer files and preserves their original diagnostic text.
- Fast IMG receipts must have unique relative paths within each delivery tier
  and unique recorded Photos UUIDs across tiers. Output-root and source-root
  paths are separate domains. Duplicate proof is rejected at marker read,
  write and reporting boundaries, not silently deduplicated.
- For Fast IMG Photos delivery, an existing JPEG-reconstructible JXL that wins
  the full candidate comparison enters the delivery inventory as a byte-identical
  staged copy. It is excluded from conversion byte totals. Source cleanup
  requires fresh proof of that staged output and the current Photos original.
- Fast IMG's `MFB_FAST_IMG_RESULT` keeps encoded, successful, Photos-verified and
  retained-source counts distinct. `source_retained` counts all observed existing
  source paths; it is not a failed-source safety proof. The additive nullable
  `failed_sources_retained` field counts existing paths specifically bound to
  recorded failures. Unbound probe/original-delivery failures and inspection
  errors leave it unknown. Neither existence count rechecks source content.
  `failed_sources_verified` separately counts bound failed regular files whose
  current BLAKE3 matches the recorded source, rejecting symlink components.
  Missing hashes, changed files, unbound failures or inspection errors yield null
  and `failed_source_verification_error`, not an invented zero or safety claim.
- A confirmed native partial result requires complete, consistent final receipts,
   verified original hashes for every bound failed source, completed primary
   cleanup, the required local Photos
  count, matching worker and normally-exited launcher status, and no mandatory
  verification conflict. Missing nullable contract keys are not explicit nulls;
  malformed, missing, signal-terminated or conflicting results remain unconfirmed.
  Integrity alarms are sticky and outrank ordinary per-file diagnostics. This
  presentation never changes the worker's nonzero exit or authorizes deletion.
  History additionally requires its source/output-bound verification receipt and
  no later session/cleanup failure. Old receipts without this proof stay unconfirmed
  as safe partial completion; their original counts and failures remain visible.
- When Fast IMG ends with only failed or skipped inputs and zero eligible
  delivery outputs, it can record `retained_only_complete` after freshly hashing
  every retained original against the checkpoint. The launcher checks current
  counts, source and output scope, records cleanup as unnecessary, and reports
  completion with file errors. Photos verification and deletion are inapplicable
  to this outcome. The exit remains nonzero and existing outputs are left alone.
- A Photos quarantine block can carry `photos_quarantine_blocked` only when
  quarantine is the sole failure of fresh final Gate 2 and the current counts
  agree. The launcher binds the worker receipt to the selected input and output,
  records blocked cleanup, and preserves the nonzero exit. Encoded and
  Photos-local counts describe verified intermediate results. The blocked
  files remain unprocessed and are excluded from delivery success.
- `primary_cleanup_complete` covers only the owning primary workflow. It is not
  proof that all output folders were removed; local Photos verification is not
  iCloud synchronization evidence.
- Fast VID local checks count valid animated GIFs kept in place as skipped, invalid GIFs
  as failed, and static GIFs and unrelated inputs as ignored. With Photos delivery selected,
  verified imports and confirmed source removals have separate receipt totals.
  GIF originals contribute zero to the encode count in both modes.
- Integrity issues and infrastructure errors can fail the whole command but
  must not invent failed files or erase already proven successes. Missing or
  malformed child counts remain unknown through the launcher and native GUI.
- Dry-run does not require a media-outcome inventory, but real command errors
  remain errors. Early exits from the standard pipeline still finalize session
  reporting. Child/session log write failures propagate to the caller.
  Log destinations are opened before child work begins; separate output pipes
  are drained concurrently. Malformed final labels invalidate previous values;
  only known report decorations are accepted after a number.
- GUI log backpressure has separate bounded budgets for ordinary text,
  diagnostic details and control/safety evidence, retaining accepted record order.
  A warning or ordinary per-file failure burst cannot displace final count and
  delivery receipts. Valid ignored/file-failure detail rows use the diagnostic
  budget; safety failures and malformed structured records use the control budget.
  Diagnostic omissions do not invalidate intact counts. Actual control-record
  loss is a sticky evidence gap, even when a later valid result arrives; a
  dedicated GUI transport event reports that gap, never a fabricated worker result.
- Missing/invalid counts are explained once rather than rendered as five unknown
  totals. Independently received delivery facts remain visible in both compact and
  detailed views without filling missing processing counts. Count-only gaps use a
  scoped review notice; invalid delivery receipts, safety conflicts, missing control
  evidence and abnormal termination cannot inherit a confirmed partial verdict.
  Neither display truncation nor matching inventory substitutes for complete proof.

The launcher and the archived history compare input and output bytes for files
converted in this run. Both measurements must be available to show a percentage,
and a zero input size leaves the percentage undefined. Adjacent files, previous
outputs and the size of an in-place input cannot supply a missing measurement.

## Regression Scope

Focused regressions exercise mixed outcomes, partial batches, fail-fast,
source-copy failure, no-attempt rates, scan errors, same-size different-content
copies, immutable output expectations, duplicate receipts, arithmetic overflow,
child report parsing and GUI aggregation. Tests use synthetic records and
temporary directories, not a production Photos library. Live library acceptance
is separate evidence and requires the explicitly authorized debug library.

### Validation Record (2026-10-04)

- Focused foundation/IMG/VID count, copy, progress, receipt and Fast GIF
  regressions passed before integration.
- Dev library (72), launcher (25), smart build (25), workflow contract (1) and
  smoke suite (42) passed after integration; none were ignored.
- The silent-fallback contract suite passed all 396 checks. Strict Clippy for
  foundation, IMG, VID and dev targets and workspace formatting passed locally.
- Native-host self-tests passed in English, Simplified Chinese and Japanese.
  Actual macOS window inspection confirmed full-width form controls and compact
  image/performance settings sheets. All packaged tools, helper, GUI and dylib
  were refreshed; strict bundle signature verification passed.
- No production or debug Photos library was opened by these checks. Live
  custody/cleanup acceptance and the next hosted CI run are not implied by
  these results. OSS-Fuzz's pinned image manifest was verified, not executed.
