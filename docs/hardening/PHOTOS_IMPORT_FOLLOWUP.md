# Photos Import Acceptance Record

Updated: 2026-12-04. Implementation and observed runtime evidence are separated
below. No scheduled monitoring is configured. The live smoke tests target the authorized
`~/Pictures/debug.photoslibrary`. Disk-pressure tests use a separate, capacity-limited
test volume and a newly created library with generated media.
All benchmark media is generated; no private originals belong in this repository.

## Implemented Architecture

- One persistent, versioned Swift PhotoKit helper and one writer. File-backed
  resources are grouped into transactions; album membership is added once per
  album per transaction. Placeholder identifiers bind to manifest entry IDs,
  never enumeration order or identical-content guesses.
- Independent import and verification windows. At most one next import overlaps
  verification/checkpointing. Only paths, hashes and identifiers are queued,
  not decoded images. Backpressure bounds pending work by the two window sizes.
- Submitted/identifier-known/committed/uncertain journals precede new work;
  existing marker proofs represent verified/checkpointed/cleanup progress.
  Recovery reconciles all old intents before importing, even if batch size changed.
  Verification failure drains the in-flight reply before leaving the safe boundary.
- Fresh UUID, original-byte, metadata and checkpoint gates still precede source
  deletion. A partial or uncertain commit is not a rollback claim and is never
  blindly replayed. Auto fallback is permitted only before any native intent.
- Optional bounded adaptive batching responds to verified-cycle latency and
  memory pressure. It remains off by default; one writer remains the default.
- Native xattr access eliminates one child process per file at both preparation
  and verification. Missing attributes are distinct from unreadable/missing files;
  unexpected errors fail closed and unrelated attributes are retained.
- Profiles report actual transaction timings, query/hash/checkpoint durations,
  percentiles, committed/verified counts, backlog, helper peak RSS and CPU.
  Timings may nest and explicitly exclude encoding and final source cleanup.
  The native GUI developer panel shows these measurements and unknown fields
  honestly, retains failures and resets between batches.
- Parent and nested helper both declare Photos permission usage. This fixes the
  observed TCC termination caused by attribution to the parent app.
- The existing AppleScript compatibility path remains available. Compound
  resource lists are supported by the protocol; Live Photo/RAW+JPEG end-to-end
  delivery is not enabled by this change. Checkpointed original-format imports support native delivery. Noncheckpointed
  import paths retain their existing backend restrictions.

Configuration, source provenance and safety limits are documented in
[runtime configuration](../dev/config/RUNTIME_CONFIG.md).

## Recorded Local Results

Synthetic 96x64 JPEG-to-JXL originals on the same original debug library.
These are observed runs, not promises for full-size photographs or other Macs.
The backend-only fixture and production-pipeline fixture are distinct scopes.

| Run | Transactions | Import + original verification | Result |
| --- | --- | --- | --- |
| Native backend, 1K, batch 250 | 4 | 24.745 s | 1,000 distinct UUIDs and original hashes |
| Native backend, 10K, batch 500 | 20 | 304.148 s | 10,000 distinct UUIDs and original hashes |
| Production native 1K before xattr/album fix, 500/250 | 2 | 101.073 s including preparation | Resume 88.765 s; no duplicate imports |
| Production native 1K after xattr/album fix, 500/250 | 2 | 22.586 s including preparation | Resume 8.515 s; no duplicate imports |
| Production AppleScript 1K, batch 10 | 100 | 792.249 s including preparation | Resume 1578.553 s; no duplicate imports |

The final 1K import is about 4.48x faster than the preceding production run.
Within the measured native profile, verification windows fell from 48.889 s
to 7.900 s; the helper peak RSS fell from 272,744,448 to 35,749,888 bytes.
The measured bottleneck was per-file xattr process startup plus repeated album
change requests, not BLAKE3 hashing (0.038 s in the improved run).
All source/output files were retained by the benchmark; no cleanup timing is
claimed. The 1K pipeline fixture includes an embedded XMP overlay.

The completed AppleScript baseline retained all 1,000 source files, returned
1,000 distinct UUIDs, and left the library count unchanged on resume. Its total
import/resume run took 2372.264 s. The observed native import was about 35.1x
faster for this small synthetic fixture, but the runs were not simultaneous
controlled trials: library history and concurrent build activity differed.
This is not a general speedup claim for real photos or a manual Photos baseline.

Live debug smoke also verified AppleScript import and both resume forms, native
post-commit verification interruption, retained sources, unchanged recovered
UUIDs, and no duplicate asset count. Local-only custody is not iCloud upload proof.

A separate signed-app run delivered a generated 160×96 10-bit PQ/BT.2020 AVIF
through the original-format path. Both verification gates passed and the source
copy was removed. Photos exported the original selected by its verified asset
identifier. All 4,620 bytes matched the independent fixture, including its
EXIF capture time and XMP description. The exported AV1 stream retained its
10-bit format, PQ transfer function and BT.2020 primaries. The native smoke test
also compares the public unmodified export of its XMP-bearing Tier 2 fixture
against the import receipt using BLAKE3.

A generated JPEG with a Display P3 profile, IPTC caption and keyword, EXIF
orientation 6 and capture time with UTC offset, and an XMP description also
passed native import and source cleanup. Photos exported the 86,443-byte JXL
by its recorded asset ID. Decoding it as JPEG reproduced all 109,703 bytes
of the reference. Independent metadata reads recovered the original profile
bytes, orientation, offset, caption, keyword and description.

A second native original-format trial combined 10-bit PQ/BT.2020 AVIF, its
13,300-byte BT.2100 PQ ICC profile, a 90-degree display rotation, EXIF capture
time, XMP description and IPTC location. The old worker retained this file as
compression unknown. With positive AV1 frame quantization evidence it passed
both gates, released the test source and exported all 16,714 original bytes.
In a separate JPEG trial the 409-byte AAE edit sidecar remained at its source
path after media cleanup. The unmodified Photos export reconstructed the
complete reference JPEG. This verifies local retention of the adjustment
file, not its application as a Photos edit.

Mount the dedicated APFS test volume normally and import a control image first.
On the test Mac, Photos reported zero available bytes on a `nobrowse` mount
even after the file system had 8 GB free. The normally mounted volume passed
the control import. With the volume filled until a write returned ENOSPC, the
previous worker sent the request, received no asset identifier and kept waiting
for confirmation on resume. The updated worker deferred the new request before
reserving it and retained the JPEG and working copy. After space was released,
the same task verified one original in Photos and completed source cleanup.
The library grew by exactly one asset. Exporting its unmodified JXL and
reconstructing it produced all 200,229 bytes of the original JPEG. This trial
used AppleScript. Native submissions share the volume check. A request already
sent without a conclusive response still requires independent reconciliation.

In a separate PhotoKit trial, the next synthetic working copy was changed
before submission. The native worker verified the earlier committed asset
and saved its identifier even though the next import failed. This held both
when preparing the next request during verification and when two imports
were scheduled before verification. After restoring the working copy and
reopening the checkpoint, only the missing asset was added. Further resumes
kept the same two identifiers and original bytes.

In a separate native run, the test stopped and killed the worker after two
commits were recorded and before final verification. Both synthetic JPEGs were
present and byte-identical at that point. Continuing the saved task reran
Gate 2, used the same two asset identifiers, and completed cleanup. Photos
contained one item for each unique fixture name. Each unmodified JXL export
reconstructed its 109,725-byte JPEG exactly.

A second trial killed the worker while the native journal still said
`submitted` and the checkpoint held no committed receipt. The helper
subsequently recorded the commit. The source survived the interruption.
Resuming the saved task recovered the same asset identifier, verified the
original, and completed cleanup. Photos held one matching asset, and its
unmodified export reconstructed the exact synthetic JPEG.

A real PhotoKit reply timeout exposed a duplicate import. Reloading the
checkpoint normalized the source and output paths. The same macOS directory
then had a different spelling from the one used to locate the original request.
The importer now reads pending native journals by their saved path and checks
the saved request hash before accepting any identifier. A missing or changed
journal blocks a new submission. The trial timed out after the first of two
synthetic files, with both sources intact and zero saved custody receipts.
Resuming recovered the committed identifier and added only the second asset.
Two further runs preserved both identifiers and verified the original bytes.

The bundled native helper imported two synthetic compound assets into the
debug library. Photos recognized one Live Photo (JPEG and paired MOV) and
one RAW+JPEG asset (JPEG and alternate DNG). Photos' **Export Unmodified
Original** returned both components of each asset. A separate UUID-scoped
osxphotos export also returned both components as independent files. All
four SHA-256 hashes matched the sources, which remained present. Photos
named the exported DNG with a `.tiff` extension on this Mac. Its 98,784 bytes
matched the DNG exactly. This verifies the explicit resource import and
export paths. Automatic pairing in the IMG/VID worker requires its own evidence.

## Repeatable Harness

The ignored foundation tests are explicit opt-ins because they write Photos:

- `photos_native_debug_benchmark`: backend transactions, unique identity and
  original-byte verification. `MFB_PHOTOS_BENCH_COUNT` accepts 1 through 100000;
  `MFB_PHOTOS_BENCH_BATCH_SIZE` accepts 50/100/250/500/1000 (plus small smoke sizes).
- `photos_pipeline_debug_benchmark`: actual checkpointed production importer,
  generated file-backed JXL/XMP inputs, source retention and resume identity.
  Select `MFB_PHOTOS_IMPORT_BACKEND=photokit` or `applescript`; native transaction
  size uses `MFB_PHOTOS_NATIVE_BATCH_SIZE`.
- `photos_import_live_smoke_debug_library`: real custody and resume test.
  `MFB_LIVE_PHOTOS_SMOKE_NATIVE_FAILURE=1` with the native backend injects a
  post-commit verification interruption, including a next in-flight transaction.
  Set the same variable to `prefetch` or `between-batches` to exercise a
  changed next working copy at each scheduling boundary. Use `timeout` for a
  one-millisecond receive deadline on the first import in the test build.

All require `MFB_LIVE_PHOTOS_SMOKE_DEBUG_LIBRARY` pointing to the authorized
original debug library. Native tests need `MFB_PHOTOS_NATIVE_HELPER_APP` pointing
to the signed bundled helper; backend-only benchmarking also requires an existing
`MFB_PHOTOS_NATIVE_WITNESS` identifier. Target mismatch fails before import.
Each benchmark prints its private evidence directory and preserves its report,
inputs and journals. Run one live Photos test at a time.

## Independent Runtime Acceptance

Keep these evidence gaps open until executed; unit tests or CI cannot close them:

1. Controlled repeated manual Photos/AppleScript/native comparisons across 1K/10K/50K,
   full 100K production stress, batch sweep, adaptive calibration and repeated
   long-run RSS/Photos-daemon measurements. Harness support is not a passed run.
2. PhotoKit partial-result experiments, denied/revoked
   permission, empty-library targeting and interactive pause/stop/quit checks.
   The fail-closed implementation does not assume transaction atomicity.
3. Representative EXIF/IPTC/timezone/GPS/ICC/HDR/high-bit-depth JXL import and
   public Photos re-export matrix. Exact stored-original hashes are proven for
   the synthetic fixtures; rendered appearance and all metadata interpretations
   are separate acceptance criteria.
4. iCloud-enabled runs under separate cloud-operation authorization. Distinguish
   local commit, visibility, original availability and upload completion.

The long private task draft is not publication material. Retain only this
sanitized acceptance record and durable implementation contracts after cleanup.
