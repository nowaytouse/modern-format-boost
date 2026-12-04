# Current Private IMG Policy

Algorithm reference: `a8df153932f34869a7871108b30c759bca1d4605`.
The relevant encoder/explorer files match `dea69c6b` at that reference.
This document describes the current private policy, not a generalized policy
editor, a new algorithm or complete end-to-end acceptance.

## Policy And Settings

Policy chooses the archival route and its fidelity obligations. Settings adjust
only parameters that route permits. A global preference is not a per-file proof
and cannot authorize lossy conversion, container flattening or source deletion.

Pixel JXL settings bound adaptive E and policy-eligible D exploration.
Reversible JPEG defaults to full E1–E11 comparison and also supports a
bounded adaptive comparison. Both modes preserve exact JPEG reconstruction.
Fast AVIF explores quality separately within its locator and final speed domains.

## Source Routes

| Source Or Entry | Current Policy | Important Boundary |
| --- | --- | --- |
| Ordinary JPEG | Reversible JPEG-to-JXL transcode, independent JPEG E | Exact source-byte reconstruction, not pixel D selection |
| Genuine PNG and confirmed-lossless stills | Lossless JXL pixels, D0 | D0 is a private archival contract, not merely a GUI default |
| Eligible legacy-lossy stills | Guarded distance search | Content-based compression admission, size and verification remain required |
| Modern lossy static containers or existing JXL | Preserve native encoding | Selecting D/search does not override retention |
| Unknown or structurally protected containers | Existing retain/ignore/error decisions | Missing evidence does not unlock lossy encoding |
| Strictly verified one-frame video container | Existing static IMG route | Frame count, streams, timing and metadata admission remain required; not a VID handoff |
| HEIC/UltraHDR synthesis helpers | Historical mode D1 or Ultimate D0.001 | These helpers are not ordinary lossless PNG encoding |
| Independent UltraHDR JPEG migration helper | Historical mode E7/E10 with reversible JPEG encoding | Unused legacy representation; explicitly rejects full search rather than claiming the current archive minimum |

These are route summaries, not substitutes for detailed container admission.

JXL output inspection recognizes either the raw codestream marker or the full
12-byte container signature. It checks for a complete displayable frame in the
native parser. When available, `jxlinfo` also inspects the output. Its decoder
errors invalidate the result even on exit status zero. A dimensions line can
be printed before the last frame is complete. Geometry, alpha and bit depth
come from the image summary line. Text about profiles and boxes cannot supply
those properties. Publication still requires the applicable pixel or exact
JPEG reconstruction proof.

### JPEG Structure, Geometry And Color Evidence

JPEG completeness follows the primary image's length-delimited segments and
entropy scans through its EOI. Markers inside metadata or after that EOI do not
define another primary scan; arbitrary trailer bytes remain covered by exact
JPEG reconstruction. This structural check does not replace codec validation.

Shared analysis decodes raw sample geometry with the configured dimension and
output-allocation limits. EXIF orientation is applied explicitly by geometry
verification, not implicitly a second time by a high-level image reader.
After exact JPEG reconstruction, the independent geometry proof requires the
source's IFD0 orientation and raw JPEG dimensions to match the actual JXL
codestream fields reported by `jxlinfo -v`. The independently decoded display
dimensions must also match that source orientation. Equal dimensions are only
one required geometry fact, never an orientation oracle. Missing, conflicting,
invalid or failed probes reject the proof; an incomplete source metadata read
cannot silently become orientation 1. The orientation probe collects every
ExifTool diagnostic, including duplicate warnings. Precisely recognized warnings
about ICC length, IPTC digest consistency, UserComment text or an unrecognized
MakerNotes payload do not describe the IFD0 orientation, so they remain recorded
and are assessed by the separate
metadata gate. A JPEG orientation of 0 denotes stored geometry. Structural EXIF
warnings and other out-of-range values still reject orientation proof. After a successful, quiet metadata request with complete
and exact source/output identities, an ExifTool file Warning that lacks independent
preservation proof fails that file, including previously unknown warning text.
Process errors, stderr diagnostics, Error records and malformed responses remain
shared failures. In record-and-continue mode, failed files can be isolated only
after every required local check completes, followed by full verification of the
remaining outputs. The JXL display and decode checks consume a complete independently decoded
binary raster. A header alone, a truncated raster or a JPEG reconstruction
cannot establish successful rendering.

Archival pixel-encoded JXL uses exact samples in the source display domain, preserving
integer precision, alpha and floating-point bit patterns through orientation
transforms. Pearson correlation, flat-field exemptions and choosing whichever
raw/oriented reference looks closer cannot authorize JXL delivery or recovery.
When independent decoding confirms a JXL sample mismatch, the worker records
one failed file and retains the source. Record-and-continue proceeds to the
next file. Fail-fast leaves pending files unprocessed.

Ordinary IMG can publish a separate JXL copy with changed pixels when the winning
encode used a positive distance and the source is a proven lossy, single-raster
TIFF. The final staged JXL is decoded again after metadata delivery. In a
matching 8-bit gray or RGB display domain, each visible color sample may differ
by at most one code value. Alpha and all color samples under zero alpha must
match exactly. The file log records how many samples changed and their maximum
difference. An embedded TIFF ICC must match the original JXL profile byte for
byte. Untagged input requires the corresponding default sRGB encoding. Other
precision or color domains, including separate TIFF white-point, primaries or
ExifIFD declarations, stay on the exact-sample path. A decode error, changed
channel layout or conflicting profile rejects the bounded proof.

In a single-strip JPEG-compressed TIFF, ExifTool can report the primary image
as an IFD0 preview. The metadata audit excludes that alias only after matching
the native strip's offset, length and complete bytes and ruling out separate
metadata inside the JPEG. Embedded thumbnails and comments still require
preservation.

Source deletion, in-place replacement, archival mode and Fast IMG delivery
retain their stricter proof. The measured allowance applies to pixels only.
Payload size, complete-file savings where required, and metadata preservation
are still checked on the staged output before publication.
The format-only default for AVIF,
HEIC/HEIF and WebP is also exact: choosing a codec does not opt into a statistical
acceptance gate. Existing changed-sample lossy outputs can therefore be rejected
until their separate strict acceptance contract is established; selecting a
lossy codec or enabling source-quality inference is not a validation bypass.

AVIF preprocessing and independent sample verification use the official decoder
with sample-transform layers enabled (`avifdec --sato --depth 16`). A 16-bit AVIF
can carry a 12-bit primary image plus residual sample data: expanding only the
primary image into a 16-bit buffer does not preserve those original samples.
HDR AVIF RGB/RGBA intermediates retain all integer samples in metadata-free PAM,
with explicit source-derived PQ/HLG signaling. The synthetic regression requires
the original generated PNG, decoded AVIF and decoded JXL to agree sample by
sample, including transparent pixels and low alpha bits. Decoder failure or
unsupported sample-transform options reject the path and retain the source.

PNM/PAM reference images are identified from their actual content and must fully
decode before their format's absence of an orientation transform is used. An
unrecognized or truncated file does not inherit a normal orientation merely
because its metadata tool cannot read it.

The float32 Display P3 regression uses deterministic source samples and assigns
ICC bytes without a color transform. Successful conversion must retain every
float32 bit pattern, ICC bytes and XMP. Some encoder builds reject valid negative
samples; rejection must identify the encoder failure, leave source and sidecar
unchanged and publish no output. This is an encoder limitation, not permission
to clamp samples or a policy forbidding negative values. A supporting encoder
must satisfy the same exact-success proof.

Exact JPEG reconstruction, filesystem metadata, embedded tags and usable color
profiles are separate proofs. A malformed embedded ICC profile is not accepted
merely because the original JPEG can be reconstructed. Current reversible
encoding does not silently trim, replace or discard such a source profile.
Similarly, a readable but truncated Exif block can be ignored by the encoder
while still carrying a non-normal source orientation. An exact JPEG round trip
does not resolve that conflict. Rewriting the source metadata is not an
original-byte-preserving repair and is not performed implicitly.
For example, complex TIFF/ICO/auxiliary-image inputs may require retaining their
original container despite having a recognizable raster. Nothing here changes
those checks, source identity, XMP relationships, ICC, gain maps or timestamps.

### Independent JPEG Reconstruction And Rendering Flags

Strict restoration compares the complete JPEG produced by the official decoder
with the complete independent `jxl-oxide`/JBRD reconstruction. The local `jxl-jbr`
patch accepts adaptive LF smoothing because reconstruction reads raw integer LF
coefficients, while display rendering smooths a separate floating-point copy.
It does not reconstruct JPEGs from rendered pixels or waive a byte mismatch.
External LF-frame references and the remaining frame/quantization restrictions
still apply. Source identity, XMP agreement, final publication and cleanup proofs
remain separate requirements.

A generated gradient regression carries the actual smoothing flag, proves exact
JPEG bytes and rejects appended bytes. A disposable copy of the reported JXL also
completed strict local restoration with the source retained and its restored
JPEG matching the official decoder's bytes. This is scoped restoration evidence,
not certification of other files or Photos delivery. Patch provenance and fixture
generation are recorded in `vendor/jxl-jbr/MFB-PATCH.md`.

### Positive Modern Static Admission

Fast IMG's direct modern-lossy route requires positive static and lossy evidence.
WebP admission parses top-level RIFF chunks, requires valid native codec features
and nonzero dimensions, rejects animation and requires a complete bounded decode
whose dimensions agree. A `VP8 ` chunk name or failed animation probe does not
prove admission. Compressed input is bounded while reading, including growth
after the initial size check. Source hashes before and after classification must
agree with the final detected format.

An executed forensic validator's rejection remains an error; native evidence
cannot replace that failure. JP2 without its required structural validator is
retained. Explicit frame counts must be exactly one, rather than zero or merely
at most one. These corrections do not complete the review of every modern
container, auxiliary-image relationship or final delivery path.

## Metadata Preservation Evidence And Limits

Maximal metadata retention is the archival goal, not an unconditional guarantee
for every field in every container. Exact JPEG reconstruction retains the complete
original JPEG bytes, including opaque/vendor data, but does not establish that
all applications can read those fields directly from the JXL. Portable EXIF,
XMP/IPTC, ICC, codestream orientation, gain maps, filesystem attributes and
delivery custody have separate evidence requirements. Unsupported or unchecked
fields cannot be certified from a successful exit or matching file counts.

Shared XMP discovery scans the complete adjacent directory for supported stem
and compound names. Exactly one regular, non-symlink candidate may be selected;
multiple candidates, directory-entry failures and invalid file types are errors,
not absence. Content validation, overlay/reconstruction custody and source/sidecar
identity checks remain necessary. Filename agreement does not prove historical
ownership. Tier-2 delivery isolates a failed association to the affected asset
and retains its source and sidecars; it does not silently import it without XMP.

Passthrough copies obey the same discovery rule. Matching media bytes alone do
not authorize a clean skip: the supported filesystem metadata and any companion
XMP must also verify. Stale or missing metadata uses the existing preservation
path rather than copying source media over an already identical destination;
a failed repair remains a file failure. Ambiguous, malformed or conflicting XMP
is not absence.

Copied-file XMP embedding runs on staging. Source, selected packet and previous
destination identities/bytes, paired embedded metadata and supported filesystem
attributes are checked before publication. The explicit sidecar fallback copies
the original packet bytes, rather than running a metadata writer over the packet
itself. It verifies bytes and filesystem metadata, refuses a differing existing
companion and publishes a new companion without clobbering concurrent output.
This adds bounded staging work to copied-file XMP embedding. An unproved
container is refused before that staging work, allowing the verified companion
fallback without a redundant media copy. Ordinary encoding routes are unchanged;
these checks do not establish a general performance improvement.

The reconstructible JXL commit uses the full existing final integrity proof on
the metadata-enriched staging file, including exact JPEG bytes, native gain maps
and explicit stream orientation, before atomic publication. Later batch,
delivery and deletion gates remain independent. Encoder partial bytes are not
published merely because they have a final extension.

Within one full reversible JPEG effort search, the complete source BLAKE3
binds a single gain-map preparation. UltraHDR gain-map encoding and semantic
verification run once. All eleven candidates include the gain-map and XMP bytes
used in the size comparison. Each embedded sidecar is checked against the
digest observed at the start of the search. Before accepting the winner the
worker scans the source directory again and checks the current sidecar bytes.
Only the delivered file needs Finder metadata, permissions, timestamps and
durable publication. Its filesystem and complete reconstruction checks run on
the final staging file. Search observations expire with the attempt.

Fast AVIF Meme Mode deliberately clears removable embedded metadata. It is not
the maximal-preservation archival route. Filesystem precision/policy exclusions
also remain explicit; verified Photos local resource custody does not certify
every visible Photos field or iCloud synchronization. The native question-mark
guide explains these distinctions in its metadata topic.

The existing intent is explicit in `img.avif_metadata_policy=clear`, shared by
the encoder, candidate publication, existing-AVIF custody and local Gate 1.
Unsupported preservation intent is rejected rather than represented by an
unimplemented switch. Gate 1 requires an explicit supported metadata policy;
container type alone cannot grant permission to clear metadata. Policy version
4 binds progressive output to new AVIF reuse. Version 3 outputs need fresh
progressive proof before reuse.

Matching decoded samples cannot establish color equivalence after an embedded
ICC profile is removed. Fast AVIF under Clear therefore keeps such inputs.
An older output cannot be reused for import or used as cleanup evidence while
its source still has a profile. This also applies to embedded sRGB profiles
until equivalence can be established.

## Fast IMG Saved-Task Choice And Recovery Boundaries

Saved tasks must first have a valid, matching typed processing contract. Missing
historical intent or changed effective encoding/permission settings blocks
reuse before tool preparation, without assigning current settings to old
evidence. The same comparison repeats under the output lock. Inactive manual E
and Q values are normalized to the behavior of their selected search modes;
irrelevant settings do not invalidate the task. This is not a complete source,
sidecar, delivery or file-task manifest.

Without an explicit resume/fresh selection, a compatible saved Fast IMG task requires a
choice before recursive inventory, codec probes or source hashing. The native
host owns that choice; a GUI launch cannot wait for terminal input even if output
uses a PTY. Continue means revalidate and continue, not trust an old success flag.
Explicit resume still performs the complete existing source/output/hash and
delivery reconciliation; fresh selects a separate output rather than overwriting
the recorded task. Dry-run remains observational.

For a single-file selection, the launcher captures its canonical path and full
BLAKE3 before the worker can unlink it. Independent delivery verification joins
that selection to one exact admission and its outcome, checks the published
output and any recorded Photos UUID, and reports the selected file. Other
media in the parent directory belong to separate selections. An unrelated
checkpoint or changed file blocks reuse and cleanup.

Checkpoint updates use a private unpredictable temporary file in the state
directory, sync its bytes and atomically persist it, then sync the directory.
A stale predictable `.json.tmp` path is neither followed nor truncated. The
source/output locks remain required; atomic persistence is not a replacement for
writer serialization or per-asset evidence.

`_optimized` remains a working directory until its applicable gates and delivery
finish. A hard crash after a verified file is published but before its checkpoint
entry is recorded can still leave an unregistered complete artifact. Its suffix
does not authorize reuse, import or deletion. Recovery must retain unknown
ownership and can stop on extra outputs; this change does not implement atomic
filesystem/checkpoint journaling or complete failed-only retry.

## Inspection Progress And Process Interruption

Photos delivery has two major verification gates. Gate 1 checks the local
inventory, nonempty sizes, complete BLAKE3 identities, metadata, orientation and
independent rendering decode. A filtered retry within the same running task can
reuse successful per-file work only after rehashing the source, output and both
XMP companions. Failed, interrupted or changed-input results are never reused.
This bounded memory memo is advisory; it is not persistent tool authority or
permission to remove a source.

Final Gate 2 bypasses both memory proofs and stored verification receipts. It
repeats the applicable local checks, reads current Photos original resources,
and requires all former import/custody and deep-delivery checks together before
cleanup. Phase-local source/output maps and directory-name indexes remain in use;
they avoid repeated directory traversal without substituting cached content for
fresh verification. Pending source deletion still requires the current attempt's
typed integrity proof and the last content-drift guard at removal. Legacy saved
Gate 2/deep-scan/Gate 3 stage names remain readable for recovery, but cannot bypass
this final gate or authorize a new cleanup attempt from an old success flag.

The final phase explicitly disables reusable proof reads and writes process-wide,
including worker threads, tool-health observations and decoder-version audit
memoization. Nested verification factories obey that policy; an unbound output
mapping or inactive final policy cannot become an alternative successful path.
Current-attempt observations contain full media/XMP hashes and native file
identity, rather than a reusable success verdict. They are compared during
checks, after the Photos query and immediately before consuming a deletion
proof. A changed or newly appeared input blocks the remaining cleanup.

Deleting the last local output requires a separate live Photos custody
capability. Every unlink re-queries the bound UUID and rereads its current
original bytes; historical Gate fields or pixel-only equivalence cannot grant
permission. Referenced Photos resources that point at pending source, sidecar
or output deletion targets are rejected. Cleanup failures remain errors in the
persisted result and cannot be reported as CLEAN.

For the recognized managed-original Photos layout, UUID custody lookup uses a
single read-only database transaction and indexed asset/resource queries. It
checks unique identity, original-resource availability, cloud state and a safe
regular-file path inside the selected library, then leaves the existing fresh
file-hash and custody checks in place. It does not load album association tables
or assume their numbered names. Recognized older, shared, syndicated or referenced
layouts explicitly use the existing verifier. Missing core fields, conflicting
records and unsafe paths fail closed. Permanent schema errors are not retried as
temporary Photos visibility failures; error summaries retain the primary cause
without expanding a crash reporter's traceback into the GUI result record.

Modern-source inspection reports actual completed probes against that stage's
known inventory. Eligible, ineligible and failed probes all count as inspected;
none is thereby a successful conversion or Photos delivery. Stage completion is
not batch completion, and progress is not a substitute for the admission proof.

Worker OS observations are shared by live presentation and persisted history.
Session exit diagnostics retain normal exit codes and termination signals as
separate facts. A final bound SIGTERM/SIGINT without file results or conflicting
evidence can be shown as a process termination with unsummarized file outcomes.
The failed process result remains recorded. This does not identify the sender of
the signal, certify retained originals or invent missing file counts. Other
signals, mismatched observations and integrity conflicts keep their serious or
unconfirmed presentation.

A fully reconciled batch with verified delivery, retained failed originals and
zero unfinished work can complete with file errors while preserving a nonzero
exit. Its result notification uses that validated outcome. Unread badges count
task results, not failed files, and clear through explicit result review. Native
notifications and Dock badges respect system authorization; the in-app count and
accessibility description remain available without it. Final outcome and Gate
changes have concise accessibility announcements without per-file speech or
focus changes.

## Search Semantics

Static TIFF size checks use the primary raster’s strip or tile extents. The
reader checks both TIFF byte orders, classic TIFF and BigTIFF, the expected
chunk geometry, file bounds, and overlap with the directory or metadata.
Uncompressed chunks must match the raster dimensions. Self-contained JPEG
chunks use the standalone JPEG payload rule, excluding APP and COM segments.
Unsupported layouts, shared JPEG tables, and auxiliary directories have no
proven payload size. An ordinary original copied on fallback retains its
embedded bytes. A separately discovered XMP sidecar can still enrich the
copy through the existing merge path.

Pixel E exploration compares verified pure-media payloads at a common quality.
It uses the configured effort ceiling and prefers lower E when payloads tie.
JPEG `adaptive` E comparison independently proves exact reconstruction for every
bounded candidate. Default `full` comparison covers all eleven E values using
complete JXL bytes after the same metadata enrichment, with lower E breaking
ties. E9 establishes the first size reference, followed by E1..E8, E10 and E11;
this changes execution order, not coverage or the winner's priority. It verifies
the first candidate and every contender with a better `(complete size, E)` pair, retains only
the winner and challenger, and reuses the winning physical file. It neither
changes JPEG quality nor uses pixel D.
Full comparison does not use compatibility/repair retries or unproven equivalent
Effort groups: a failed/unsupported candidate makes the search incomplete and
preserves the source. Input, associated XMP and encoder executable content must
remain stable. Normal delivery verification and cleanup ownership still apply.
Equal-size lower-E replacements also require reconstruction proof. Reordering can
increase checks for some inputs; it is not a guaranteed speedup for every JPEG.

The existing Distance Explorer starts from the encoded D0 baseline when the
active size policy requires further work. That measurement is explicitly D0:
when it does not fit, the explorer separately encodes D0.001 before using that
floor for planning or early exit. Historical `a8df1539` also mislabeled the D0
size as D0.001; correcting this old coordinate defect is not evidence of a recent
algorithm regression. Ladder screening, finalist selection,
binary search and refinement remain in the same selected E domain. Among fitting
candidates the lower D is preferred; file size breaks ties at equal D.
Source admission and the minimum source-size gate still apply.

Distance screening returns its bounded-search report even when there is no
shortlist. It distinguishes the caller-supplied baseline measurement from floor,
ladder, discovery and binary probe requests, and records the measurement budget
and actual stop condition. A probe request is not an encoder-process count: a
request may include compatibility work or fail before launching an encoder.
Each measured coordinate records the D sent to the encoder, both payload sizes
in bytes and the active size policy's decision. Ladder records also give the
signed byte change from the preceding measurement. If discovery still has
budget when a step crosses its limit, it tests the last permitted coordinate
once. The configured maximum applies within the perceptual hard ceiling.
Empty payload measurements and invalid baseline coordinates are rejected rather
than treated as evidence of a fitting or oversized candidate. Invalid final
distance/telemetry evidence is not clamped into a valid delivery result.

The final log separately records finalist attempts/failures, refinement attempts
and whether refinement stopped at local precision, its budget, an unavailable new
coordinate or a failed probe. A failed refinement can retain an already verified
candidate under the existing rules, but its failure stays visible. The selected
result is the best verified tested candidate; local binary-search precision does
not prove monotonic file sizes, a continuous global optimum or full media delivery.

Direct-cjxl distance probes retain actual candidate files for reuse across
screening, finalist comparison and refinement within one exploration. Identity
includes source and actual encoder input, selected XMP (including absence), ICC,
encoder executable content, effective arguments, working directory and frozen
process environment. Only the output-path argument is normalized; D and E remain
exact. Changed or unreadable input evidence rejects the exploration, even when
an individual screening callback would otherwise return no candidate.

The disposable pool holds at most 16 candidates and 64 MiB of complete files per
exploration. Evicted, oversized, missing or corrupt candidates require a fresh
probe; a recorded size alone cannot supply a candidate. Reuse checks complete
file content before and after transport, then repeats health and payload checks.
Transport refuses an occupied destination. Cancellation rejects a retained hit,
and finishing the search explicitly cleans remaining owned candidates. The log
separates probe requests, verified reuse, invalidation, eviction, direct launch
attempts and actual direct encoder starts. Debug events record spawn errors and
link each started child's wait time and exit status to its process ID, D, E and
search stage. Each distance search has a separate diagnostic ID. Finalist and refinement rows give the actual
D, E, verified payload bytes, source payload bytes and result of the active size
test. These rows precede the final delivery checks. A fallback request may
invoke several processes.

After direct cjxl fails and the tool policy permits fallback, each ImageMagick
attempt prepares its actual PNG again. Small prepared streams can reuse a
candidate from the same search when the PNG digest, direct candidate identity,
both executables, command arguments, working directories and environments match.
This includes the actual bit depth, ICC and metadata treatments used by retries.
The saved JXL must pass the same file and payload checks as a direct candidate.
The probe uses that fresh measurement once. Final delivery verifies the output independently.
Once a prepared PNG exceeds 1 MiB, its buffered prefix and remaining bytes
stream into cjxl and subsequent attempts in that search use the ordinary pipeline.
Both routes record each successful ImageMagick and cjxl start and its observed
exit by PID. The measured intervals can overlap during streaming. Switching to
streaming records the buffered prefix size; completion is recorded after the
transfer and both successful exits. The pool lasts for
one search. Executable identity does not independently attest all dynamic
libraries or external configuration.
Its fresh command builder captures the inherited environment once and executes
that prepared command. It does not support arbitrary previously env-cleared
commands. Final metadata enrichment, pixel/geometry, size and publication Gates
remain independent and mandatory. Fewer duplicate encodes do not by themselves
prove lower total I/O, a representative speedup or a drive-lifetime improvement;
identity hashing and sidecar discovery also have a cost. XMP association is
discovered at search entry and checked again before accepting its result;
individual probes recheck the bound sidecar's content without rescanning the
source directory. A changed association rejects the whole exploration before
final metadata processing, including a search that otherwise found no winner.

An explicit maximum D bounds screening, finalist verification and refinement.
The explorer uses the lowest verified candidate that meets the size policy.
Effort selection precedes distance exploration in that single effort domain.

All screening, finalist and refinement probes obey the same alternative-encoder
permission: `tools.policy=single` blocks switching to ImageMagick even when
expert options are enabled. Required detection, decoding, metadata and final
verification tools are not disabled by that policy. Tool permission does not
authorize otherwise forbidden repairs or weaken the route's fidelity checks.

## Fast IMG

Fast JXL uses independent effort searches for reversible JPEG reconstruction
and for confirmed lossless stills. The latter encodes pixels at D0, compares
all pixel effort candidates from E1 through E10 by default (or through the explicitly
configured `img.jxl_effort` ceiling), and prefers a
verified JXL on a size tie with the source. Normal IMG and Fast JXL share the
JPEG full-search engine, while GUI profiles keep separate effort ceilings. Same-semantics compatibility
retries in adaptive comparison remain subject to the configured fallback policy
and exact reconstruction checks; full mode requires exact independent efforts.

Pixel encoding excludes E11 at the shared policy boundary. In a historical two-thread synthetic D0 encode on
Apple Silicon (cjxl 0.14.0, 12e4bf40), E10 and E11 both reproduced all samples
of a 96×96 graphic in 0.064 s and 1.287 s respectively. For a 512×384 textured
image E10 finished in 3.331 s. E11 had produced no file at the 90-second limit.

Fast AVIF retains its bounded quality search and its locator and final speed
domains. The existing progressive-output policy limits the search to Q10–Q100.
`img.avif_speed` (0..10, default 0) selects the final domain for lossless and
quality probes. The locator remains Speed6. A different final Speed requires
fresh probes. At final Speed6, a repeated coordinate can reuse same-run
proof of the candidate and its exact input and encoder parameters. Reuse
preserves the final search's coordinates and keeps delivery verification
independent. The locator stops when the encoder cannot read the source format.
A failure specific to a quality coordinate leaves both size bounds unchanged.
Confirmed-lossless input still attempts the
existing true-lossless route first. A verified progressive AVIF can be adopted
with its encoded media intact. A non-progressive AVIF with a proven, compatible
8-bit RGB layout can be normalized in the selected final speed domain if its
full decoded samples, color features, cleared metadata, and payload budget
all pass. Exact normalization starts at Q100. Other non-progressive layouts are retained.
Final verification uses the actual delivery domain. Its Meme Mode
metadata cleanup policy is distinct from ordinary JXL archival metadata
preservation.

## Photos Query Recovery

The native backend's selected-library witness is a read-only query performed
before any new import request. Thirty seconds is a diagnostic threshold, not a
delivery failure. AppleEvent timeout or unavailable-connection responses can
trigger at most two non-destructive Photos activations and fresh queries, with
per-attempt budgets of 120, 240 and 480 seconds. The AppleEvent itself gets the
same budget; the subprocess gets five extra seconds to return its error.
These are bounded cold-start recovery windows, not proof of actual progress.

Every recovered query must return a valid identifier, and the existing PhotoKit
witness and active-library checks still prove the target. Permission failures,
invalid identifiers and a changed selected library do not become success through
retry. Exhaustion defers the native attempt, preserving the encoded outputs and
checkpoint; it never authorizes deletion or counts an import as delivered. Auto
mode may still use the existing AppleScript fallback, but only before native
intent and when no native journal exists; that path retains its own delivery
verification.
Cancellation is checked again after the query and native startup; it must not
select the compatibility backend or continue preparing delivery.

Import transactions are different: a timeout after an intent may have committed
assets. Existing journal/UUID reconciliation must resolve that uncertainty before
any replay. Recovery must not force-kill Photos. A graceful quit is followed by
an actual process-state check, and an unconfirmed exit defers the restart.
The osxphotos query timing cache learns only from validated responses covering a
nonempty request completely, never from partial results, command failure,
malformed JSON, permissions errors or conflicting UUIDs.

## Evidence And Remaining Work

### Direct Distance Candidate Reuse (2026-10-24)

A synthetic 64-by-64 RGB probe compared the new pool disabled and enabled, with
cjxl `0.13.0 777e88f4`, one encoder thread, E1 and exact D coordinates 0.001,
0.04 and 0.1. Three screening requests followed by the same three finalist
requests launched six encodes without retention and three with retention. All
three complete-file hashes, D bit patterns and payload sizes agreed. The repeat
measured 358 ms versus 223 ms for these six requests. Both variants include the
new identity checks; this is not a comparison with the historical implementation,
a representative batch benchmark or a claim about physical drive writes.

Twelve focused tests cover content corruption, missing/evicted/oversized files,
occupied and symlink paths, ownership cleanup, input/tool/ICC/XMP/context changes,
actual command preparation, candidate equivalence and cancellation in an isolated
child using the real batch-control protocol. Six existing distance/probe/final
rejection regressions also passed. These probe tests do not establish the
remaining strict D>0 acceptance contract or Photos acceptance.

### Local distance search on synthetic pixel inputs (2026-12-02)

With cjxl/djxl 0.14.0 (5c01630a, Apple Silicon), the positive-distance
codestream size rose from 2,331 to 2,338 bytes on a smooth ramp at E3 and
from 14,806 to 14,809 bytes on a tile pattern at E7 as D rose from 0.050 to
0.051. Repeating each coordinate produced byte-identical codestreams.
Three generated 128 × 96 RGB images (ramp, tiles and seeded texture) were
encoded at E3 and E7 with one thread, D0 and 15 positive distances from
0.001 to 0.999. All 114 codestreams decoded; the six D0 decodes reproduced
every input sample. This measures the codec curve. Search and delivery
still require actual measurements at the chosen coordinates.

### Full JPEG Search Order Comparison (2026-10-18)

Compared the ascending implementation from `6675cccd` with the reference-first
order on Apple M4, cjxl `0.13.0 ef67fde2`, two encoder threads and one search at a
time. Five inputs comprised three disposable media copies and two synthetic JPEGs;
the synthetic texture included an XMP sidecar. Three alternating runs per order
included candidate metadata enrichment, unchanged input/tool checks and exact
JPEG reconstruction. All eleven complete candidate hashes and the final output
bytes/effort matched across orders and repeats: 30 full searches, 330 encodes.

| Input | Winning E | Ascending Median | Reference-First Median | Reconstruction Calls |
|---|---:|---:|---:|---:|
| Synthetic gradient | 9 | 1.840 s | 1.768 s | 3 -> 1 |
| Media copy A | 9 | 3.681 s | 3.510 s | 5 -> 1 |
| Media copy B | 9 | 3.523 s | 3.455 s | 4 -> 1 |
| Media copy C | 3 | 6.837 s | 6.734 s | 2 -> 2 |
| Synthetic texture + XMP | 8 | 2.057 s | 2.003 s | 3 -> 2 |

The sum of per-input medians was 17.938 s versus 17.471 s, an observed 2.6%
difference; reconstruction calls per five-input sweep fell from 17 to 7. This is
a small experiment, not a statistical or representative batch-speed guarantee.
It excludes input scanning, final delivery Gates and Photos. An all-equal-size
curve requires two reconstruction checks instead of one because E1 replaces E9;
the deterministic regression records that cost rather than hiding it.

The correction is covered by Foundation JXL and IMG library/CLI regressions,
launcher forwarding checks, source contracts and native self-test. Native dark
and light windows were inspected. Small synthetic CLI runs confirm PNG D0/E10,
ordinary JPEG E11 and exact JPEG reconstruction, unchanged PNG RGB pixels after
fixed or E7/E8 comparison, and byte-identical lossy-WebP retention. These are
targeted correctness checks, not representative performance or full media
acceptance. See the dated changelog for the executed validation scope.

This correction establishes historical algorithm/configuration boundaries and
native parameter semantics. Full per-file persistent execution plans, a complete
private policy file/runtime binding,
representative performance comparisons and full real-media/Photos acceptance
remain separate work. Do not delete the temporary strategy requirements merely
because this document or individual controls exist.

Encoder success, a smaller output and matching counts never authorize deletion
on their own. Source cleanup still requires the owning route's verified delivery
and durable proof.

### Synthetic JPEG Effort Comparison

On macOS arm64 with cjxl/djxl `0.14.0 9e020710` and one codec thread,
66 direct encodes and 66 independent reconstructions covered E1–E11 on six
generated JPEGs (549–114,887 bytes). Every reconstructed JPEG matched its
input byte for byte. Replaying the resulting sizes with the project's
`(file size, effort)` tie rule selected E9 on four fixtures and E8 on two.
The count of candidates that improved the current best was 22 in ascending
order, 20 in descending order, and 9 in the project's reference-first order.
These counts compare the same measured candidate files. This experiment
excludes project metadata enrichment, final delivery checks, and Photos,
so it does not measure end-to-end speed or justify changing the search order.

### Signed worker measurements on synthetic JPEGs (2026-12-02)

The signed Pemia 0.13.0 macOS IMG worker ran the local reversible JPEG route on an Apple M4 with 10 CPU cores, 16 GiB RAM and macOS 27.3 (26C5056a). The encoder and independent decoder were libjxl 0.14.0, revision `5c01630a`. Each search ran all eleven effort levels with the same reconstruction, metadata and local delivery checks. JPEG reconstruction uses no pixel distance setting. Two warmed scheduling profiles ran in tight, balanced, balanced, tight order. The encoder received one thread in tight and two in balanced.

Single-file times are elapsed seconds from worker start to exit, two runs per profile. Peak memory is the highest observed sum of worker and descendant RSS in MiB, sampled about every 10 ms. Shared pages can appear in multiple processes. Candidate cost uses the worker's elapsed time including metadata handling and any contender reconstruction. Source and delivered sizes below are bytes.

| Synthetic input | Source → JXL | Tight seconds | Balanced seconds | Peak MiB tight / balanced | Bytes E9 saved over best E1–E8 | E10+E11 share of candidate time |
|---|---:|---:|---:|---:|---:|---:|
| 320×192 smooth gradient | 1,371 → 457 | 1.91 both runs | 1.91–2.08 | 120 / 120 | 6 | 22% |
| 1600×1024 textured gray | 87,333 → 75,260 | 2.49 both runs | 2.46–2.63 | 120 / 124 | 353 | 40% |
| 960×640 fractal with a 321-byte XMP sidecar | 146,407 → 119,949 | 3.21–3.28 | 3.28–3.29 | 121 / 120 | 86 | 60% |
| 1024×640 UltraHDR with an MPF gain map | 683,614 → 592,222 | 3.79–3.85 | 3.56–3.60 | 126 / 126 | 1,309 | 42% |
| 2048×1536 seeded RGB noise, JPEG quality 94 | 6,031,616 → 5,493,496 | 16.71–30.55 | 17.58–28.09 | 399 / 393 | 16,012 | 52% |

The first four files also ran together in a fresh directory per trial. Tight finished in 5.87 and 6.10 seconds with two concurrent `cjxl` processes observed and peak RSS of 226 and 232 MiB. Balanced finished in 4.77 and 4.57 seconds with four concurrent encoders and peaks of 401 and 428 MiB. The directory delivered 787,888 bytes from 918,725 JPEG bytes in both profiles. The high-entropy single-file trials overlapped a rise in the one-minute system load average from 2.9 to 11.9 across the series, which limits the timing comparison for that file.

Across 24 measured worker invocations, 36 searches produced 396 completed candidates and 36 byte-identical independent JPEG reconstructions. E9 won on all five fixtures. The textured gray fixture tied at E9, E10 and E11. On the other four, E10 and E11 produced larger complete files. Each source produced the same delivered JXL SHA-256 across all its runs. Independent checks matched all eight embedded XMP packets to the sidecar and found a native `jhgm` gain-map box in all eight UltraHDR outputs. These local measurements retain full search and provide evidence for evaluating the memory cost of file-level concurrency. Photos and other platform builds remain outside this measurement.

## Standard IMG AVIF Fallback

The standard extreme AVIF fallback can retain one direct, pixel-verified
candidate of at most 64 MiB in private temporary storage. It reuses the chosen
quality only when the original source, encoder input, XMP association,
effective encoder command and candidate bytes still match. A changed or
unavailable candidate falls back to the normal final encode. A changed input
or associated sidecar prevents publication from that search. The standard
metadata-preservation and final pure-payload check still run before publication.
