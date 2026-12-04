# Runtime Preferences

`img` and `vid` load the same typed, versioned JSON model before database
initialization, worker startup or media processing. Each accepts an independent
explicit configuration file; GUI overrides use the matching worker's resolver.
No dependency is required beyond the existing JSON parser.

## Files And Precedence

From lowest to highest priority:

1. Built-in defaults.
2. Recognized environment preferences, including supported legacy preferences.
3. `$XDG_CONFIG_HOME/modern-format-boost/config.json`, or
   `~/.config/modern-format-boost/config.json` when XDG is absent.
4. `mfb.json` in the process working directory.
5. An explicit `--config /absolute/path/preferences.json` overlay.
6. Explicit command-line flags.

An example with all defaults is [mfb.example.json](mfb.example.json). Each file
must contain `"config_version": 1`; other fields may be omitted and inherit
lower-priority values. Unknown fields, invalid types, unsupported versions and
out-of-range settings stop startup with an error. `--no-config` skips files,
but environment settings and explicit flags still apply.

In Pemia, the native host resolves the selected profile and settings and passes the effective values to its private workers. Inspect the captured settings in Processing History to check what a particular run used. Developer fixture invocations below describe the internal protocol.

## Policy Fields

Tool paths use a shared IMG/VID parser and typed resolver: repeated `--tool
NAME=PATH` overrides only named keys in `tools.paths`, retaining inherited tools.
The last duplicate name wins and the effective source chain records each CLI layer.
The launcher forwards independent `--img-tool` and `--vid-tool` values to the matching
worker, including Fast IMG, and rejects explicit values outside their supported scope.
Tool names use lowercase ASCII letters, digits, hyphens or underscores; paths must
be absolute and NUL-free. Spaces and additional equals signs are preserved; non-UTF-8
paths cannot cross the string-based launcher boundary and are explicitly rejected.
Configuration inspection parses paths without reading/executing the selected tools.
Actual processing retains existing executable health checks and fidelity gates.

Native Developer Tool Paths keeps independent IMG/Fast IMG/VID preferences. Its
file chooser, reset and effective source preview edit the parent Settings draft;
cancelling discards them and Apply validates through the worker before persistence.
No override means inheritance, not a saved copy of a discovered or inherited value.
No raw JSON editor or configuration-file rewrite is involved.

Settings compares media overrides with their values when the window opened.
Apply checks again after the worker validates them. An intervening change to
the saved media overrides, the media draft or the resource draft stops the
pending save and leaves the draft open. General and resource settings write
only the fields the user edited. Changing the window zoom, for example,
preserves another window's new delivery profile and low-memory setting.

Image settings adjust the current private policy, not a second processing policy.
The algorithm reference and route-specific limits are recorded in
[IMG Private Policy](IMG_PRIVATE_POLICY.md).
The native question-mark guide explains those routes and search decisions inside
the app. Its workflow context is the selected operation, not a promise that a
particular file has already passed a Gate. Actual configuration and per-file
evidence remain available through settings, run details and history.

- **Pixel JXL effort.** With no override, direct effort comparison and Fast
  JXL lossless pixel encoding at D0 evaluate every effort from E1 through E10.
  `img.jxl_effort` optionally limits the continuous range to E1 through the
  selected ceiling (E2–E10). Saved E11 pixel ceilings migrate to E10; new CLI
  requests for pixel E11 are rejected. Quality probes use their own single effort
  domain. Equal candidate sizes prefer lower E. Old sparse pixel-search
  checkpoints retain their original contract and cannot certify a new full
  search.
- **Pixel JXL distance.** `img.jxl_distance` is an optional fidelity bound.
  Zero requires exact output and effort still adapts. Positive values from
  0.001 through 25 cap the guarded lossy search for eligible inputs. PNG and
  confirmed-lossless inputs keep D0, and JPEG uses reversible reconstruction.
  Without a bound, the source policy determines the search domain.

Fast JXL also performs reversible JPEG comparison. Ordinary IMG and Fast JXL share
`jpeg_effort_search`:

- `adaptive`: continuous comparison from E1 through `jpeg_effort` (E2–E11).
- `full` (default): compare every effort from E1 through E11 using complete
  metadata-enriched JXL size. Equal sizes prefer lower E. An explicit CLI
  effort ceiling requires adaptive comparison.

The winning file must reconstruct the exact JPEG before reuse. Full comparison
stops if a required effort fails and keeps its independent delivery checks.
Existing static JXL inputs with exact JPEG reconstruction enter the full
E1–E11 comparison. Both the original and the selected JXL must reconstruct the
same complete JPEG. A replacement must preserve displayed samples, embedded
metadata and ancillary container boxes. If no candidate offers a size benefit,
local delivery retains the valid input. Fast JXL Photos delivery stages that
input unchanged and uses the normal delivery and source-deletion gates.
Existing JXL delivery prepares its reserved output's nested parent directory
before atomic publication. Reconstruction, candidate, or metadata failures
retain the original.

Fast AVIF keeps its own Q search and locator/final Speed domains; JXL D/E does
not substitute for Q/Speed. Its metadata policy is separate from archival JXL.

- **Fast AVIF Q search.** The bounded search starts at Q100. Confirmed-lossless
  input can first qualify for true-lossless output. A verified progressive AVIF
  may keep its existing encoded media. Non-progressive normalization must pass
  exact full-sample and payload-budget checks. After a Q100 sample mismatch,
  eligible complete 8-bit JFIF input can retry at the same quality and speed with
  an RGB identity matrix, subject to the existing structure, sample, metadata
  and delivery checks.
- **Fast AVIF final Speed.** `img.avif_speed` accepts integers 0..10 (default 0,
  slowest; 10 is fastest). It applies to true-lossless probes, final-domain Q
  probes and refinement. The fast locator remains Speed6. A different final
  Speed requires a fresh probe at the selected coordinate. At final Speed6,
  repeated coordinates reuse same-run evidence only while the candidate bytes,
  input, and effective encoder parameters still match. Final delivery checks
  run independently. This selects encoding Speed.
  No runtime or compression benefit is guaranteed by changing it.
- **Fast AVIF metadata intent.** `img.avif_metadata_policy` explicitly records the
  existing private `clear` policy. It is the only supported value; `preserve`,
  unknown values and null are rejected. `--avif-metadata-policy clear` is scoped
  to Fast AVIF and configuration inspection. The resolved policy binds candidate
  preparation, publication, existing-AVIF custody, local Gate 1 and policy version
  4 in recovery evidence. Version 3 output requires fresh progressive proof
  before reuse. An AVIF extension alone never authorizes clearing.
  The native Fast AVIF settings show this effective intent read-only, with
  separate loading, unavailable and unsupported states. Standard JXL retains its
  preservation policy. Removable metadata clearing does not waive pixel, color,
  HDR, filesystem-property or source/sidecar deletion proofs.
  Fast AVIF retains inputs with embedded ICC profiles under Clear until color
  equivalence after profile removal can be established. A previously recorded
  output also needs a fresh source-profile check before reuse or import.
  Final verification independently repeats the check before source cleanup.

Use `--avif-speed` with `img fast-img --strategy avif` or configuration inspection.
The launcher exposes the corresponding `--img-avif-speed`. This setting sets the
final comparison domain. Each Q candidate still needs its normal proof.

CLI flags and GUI preferences enter the same typed resolver. Existing
`--explore`, `--match-quality`, `--ultimate` and `--archive` interfaces are not
retired by this work. Explicit typed search preferences control their own
algorithm; they do not remove source admission, size or delivery checks.

An older JSON file with fixed JPEG search resolves to full comparison. The
retired pixel search choices resolve to adaptive comparison. The effective
configuration omits the former AVIF quality override. A saved positive JXL
distance below 0.001 resolves to D0 to preserve its stricter fidelity bound.
Historical receipts keep their saved settings for inspection.

### Native GUI Overrides

The gear button keeps separate settings for standard IMG, Fast JXL, Fast AVIF,
Video, Photos and Performance. Standard IMG exposes pixel search ceilings.
JPEG-reconstructible routes offer full or adaptive comparison, with an effort
ceiling for adaptive comparison. Fast AVIF exposes the speed used for final
quality comparison. Reset This Tab removes that tab's overrides.

Search locates the original setting by localized label, section or choice. In
Developer mode, runtime keys and flags are searchable too. Results include only
the current workflow's applicable controls; selecting a Photos advanced parameter
reveals it without changing its value. Search and navigation preserve the draft.
Photos exposes backend selection, expandable native/AppleScript/verification batch sizes,
adaptive sizing with minimum/maximum/target duration, root folder, album name
and subfolder preservation. Configuration-file overrides and standard IMG/VID failure
policies appear in Developer mode, enabled under Settings → General. Fast IMG has its own failure
handling control in Image settings, independent of the standard-mode preference. Image tool selection
is an ordinary Image/Fast IMG processing preference.
Video exposes HEVC/AV1 in Settings, plus an independent developer configuration
file and file-error mode. Long-video fusion quality checks are an ordinary Video
preference. The latter is typed
`vid.force_ms_ssim_long`, default `false`; direct standard VID uses
`--force-ms-ssim-long[=true|false]`, and the launcher uses
`--vid-force-ms-ssim-long[=true|false]`. Omission inherits the file setting, explicit
false overrides it, and GUI reset removes the override. Enabling can increase
quality-validation time, without changing codec routing or reducing other checks.
AV1 defaults to non-Apple delivery; an explicitly
conflicting `--apple-compat` request is rejected. HEVC keeps Apple compatibility
by default; `--no-apple-compat` still disables it. Video quality and preset are not exposed by the current
CLI and therefore are not editable controls.
Video encoder settings apply to standard `vid run` processing.
`vid fast-vid INPUT` checks GIF frames and retains the files in place.
`vid fast-vid --shortest-path INPUT` selects Apple Photos delivery and
uses the shared Photos checkpoint and original-resource verification. This
is the GUI's **Import into Photos** checkbox. For a verified GIF, a new task
replaces any misleading extension on the private import copy (video, image or
unknown suffix) or adds a missing extension. File contents determine admission. PhotoKit receives a GIF photo resource;
AppleScript imports the same corrected filename. Existing tasks keep their saved
naming rules so interrupted submissions can be reconciled.
Its receipt retains the selected source's relative path. For a marked GIF,
Fast VID verifies the source mark and reads the complete managed Photos original
at its saved resource ID. A receipt stores the digest of the inherited mark and,
if Photos applied its own recognized mark during import, the digest of that value.
For a unique valid UTF-8 XMP sidecar, Fast VID prepares a GIF with the complete
packet embedded or merges it with existing XMP using the Tier 2 field policy.
Sidecar fields take precedence, and embedded-only fields are preserved. Fast VID
verifies the metadata and the source, sidecar and delivered GIF hashes. Frames,
timing and trailing padding are preserved. Ambiguous XMP packets, a signed GIF
requiring a rewrite, or an AAE edit without custody retain the original and its companion. Cleanup requires fresh verification of the Photos resource.
Use `--dry-run` to preview, or `--shortest-path --retry` to continue a saved import.
For a committed native import, continuing reads the saved Photos resource IDs and
checks any outstanding receipts before submitting new files. If an original changes
during the check, verification retries on the same open file and checks the full
delivery hash. An unstable original stays pending while verified peers keep their
receipts. Once all admitted GIFs have receipts, continuing can recheck their
custody and finish cleanup. Additional GIFs recognized by
the current decoder stay in place for a fresh import with `--shortest-path --no-resume`.
Fast IMG accepts the same typed `execution.error_mode` through its own GUI override
and launcher `--img-error-mode`. The default is `log-and-continue` (record failures,
preserve sources and continue independent work). Fail-fast drains and checkpoints
the already-started encoding wave, then stops before scheduling the next wave.
It does not discard completed encodes or turn retained failures into skips.

Image, Video and Photos effective values are queried from the backend, not duplicated
in Swift. Ordinary settings display resolved values without an extra inherited choice;
opening and applying unchanged controls does not create overrides. Developer failure
policy menus instead show each pipeline's actual inherited value, with explicit
choices to override it or return to inheritance. Explicitly selecting the same value
still saves an override; inheritance and tab reset remove it. Failed effective queries
show an unknown inherited value, never a fabricated continue policy. When standard
IMG and VID inherit different performance modes, the mixed workflow offers
"Use each pipeline's configuration" rather than fabricating one shared mode;
only an explicit shared selection overrides both. Developer
tooltips include configuration keys and sources. Efforts use numeric menus;
other numeric fields use steppers;
quality inference/database use Enabled/Disabled menus and Photos booleans use
ordinary two-state checkboxes. Apply
validates the relevant standard/Fast IMG and VID profiles, including adaptive
batch bounds, before persisting. Configuration query failures stay visible.
Overrides are saved in native GUI preferences,
passed as explicit launcher options, and only forwarded to the matching media
pipeline. Reset Current Settings removes that tab's overrides, not the other tab or
the runtime JSON. Invalid saved overrides and unreadable explicit files fail
visibly instead of silently reverting to defaults. JSON schema validation
remains owned by the shared Rust model. Tool executable paths remain available through JSON or
the private worker’s tool overrides.

The launcher accepts `--img-config`, `--img-fallback-policy`,
`--img-jpeg-effort`, `--img-jpeg-effort-search`, `--img-jxl-effort`, `--img-jxl-distance`,
`--img-jxl-effort-search`, `--img-quality-search`,
`--img-allow-database=true|false`, `--img-tool-policy`, `--img-error-mode`, `--vid-config`, `--vid-codec`, and
`--vid-error-mode`, plus `--vid-force-ms-ssim-long=true|false`. Error modes are `log-and-continue` and `fail-fast`; overrides
are forwarded as typed worker `--error-mode` flags, including PTY launches, without
mutating the launcher's global environment. For standard runs the launcher resolves
the relevant IMG/VID configuration files before routing, so parent continuation
uses each pipeline's inherited or explicitly overridden policy. Legacy requests for `img.quality_heuristic = true` resolve to `false` in Pemia. Encoding options are not sent to verification,
restore or maintenance tools.
The launcher also accepts the shared `--photos-*` options and
`--preserve-folder-structure` for Fast IMG only. `img` and the launcher use the
same typed Photos argument definition, including `--photos-native-min-batch-size`,
`--photos-native-max-batch-size` and `--photos-target-batch-seconds`.

Fallback selects permitted attempts; error mode selects whether a recoverable
file failure stops processing. Strict fallback is not fail-fast. Failed files
retain their sources and count separately from intentional skips; fatal errors
still stop. Versioned `MFB_BATCH_RESULT` events report each completed media
child's exit and known counts. Missing counts are JSON `null`, not fabricated
zeroes; the GUI retains that uncertainty when aggregating results. Error logs
and nonzero exits are preserved even when a count summary is unavailable.

`execution.error_mode` accepts only `log-and-continue` or `fail-fast` in JSON and
CLI. Its environment precedence, from lower to higher, is
`MFB_DRAG_DROP_ERROR_MODE`, an enabled `MFB_DRAG_DROP_FAIL_FAST`, then `MFB_ERROR_MODE`.
A false legacy boolean does not cancel another mode. Supported legacy aliases remain
limited to environment parsing; invalid, empty or non-UTF-8 environment values stop
configuration loading rather than silently choosing a policy. Files and explicit CLI
flags retain higher priority. `config show --effective` includes the policy's winning
source and ordered source chain; new captured history snapshots include its winning
source. This is not a failure-count threshold. Fast IMG encoding waves and local
verification use this policy. Shared Photos
import error handling continues to use the resolved policy.

Gate 1 treats ExifTool's exact `Bad IFD1 directory` diagnostic as a rejected
file, after the response has been bound to the complete requested source/output
set. In `log-and-continue`, other assets can complete the remaining checks and
the existing isolation/reverification flow. The malformed EXIF is not repaired,
discarded, or accepted because JPEG reconstruction succeeds. Missing or duplicate
responses, unknown diagnostics, and tool/read failures still block shared
verification; explicit `fail-fast` still stops at the first failed check.

The launcher reads its local `local_env.json` or fallback `local_env.sh` once at
startup, before temporary-root initialization, typed configuration installation
and signal-handler threads. These values participate in the environment layer;
configuration files and explicit flags still override them. Changes to local-env
files require restarting the launcher, including interactive and watch sessions;
active batches do not repeatedly mutate the process-wide environment.

Launcher resource snapshots retain unavailable CPU, memory and disk measurements
as unknown. System-monitor initialization errors keep their cause; dashboard
probes report them without substituting zero or an estimated disk capacity.

### Captured Runtime Configuration

Launcher-managed media invocations emit their already resolved `RuntimeConfig`
with the winning `sources` map and worker package version. The launcher validates
the full snapshot and stores `MFB_HISTORY_CONFIG` in `history.sqlite3`; it does
not reload files or fill missing snapshot fields with defaults. Structured config
records are not duplicated into terminal output or the worker-text table. Write
or marker validation failure is explicit after the child output is drained.
Known media counts and the original child exit remain available even on history
failure; unsafe downstream steps stop, and the final summary is attempted without
replacing the original error. A bad marker does not truncate later worker output.

The session log records a readable settings snapshot for each pipeline at its
first invocation and whenever the values change. It includes the image size
budget, encoder recovery policy, tool timeouts, low-memory request and log
levels. This summary omits tool paths, Photos import locations and album names.
Fast IMG also reports the applied encoding contract and shows the active size
limit in the default live log. With tolerance off the effective growth limit is
zero, even when the saved budget is 524288 or 1048576 bytes. Earlier sessions
without these fields provide no evidence of their values.

Processing History shows distinct captured snapshots within the selected batch.
Repeated identical snapshots share a display entry, but captured invocation count
is separate from processed-file count. Missing historical config is not inferred
from current preferences. Invalid/future records retain valid earlier snapshots
and media counts, with an explicit issue; they never hide a batch's failed status.
This is the typed runtime snapshot, not a complete run manifest: command-specific
flags, all losing overrides, tool versions, build IDs and the backend actually
chosen after runtime fallback are not yet part of this record.

### Native Log Visibility

The native live log is a bounded view, not a durable audit receipt. Ordinary text,
diagnostic details, and result/control/safety records have independent bounded
budgets while accepted records retain their arrival order. Ordinary warnings,
per-file failures and valid ignored/file-failure detail rows cannot exhaust the
result reserve; serious safety diagnostics and malformed structured detail rows
remain control records. Replaceable file-progress snapshots are still coalesced.

`MFB_GUI_TRANSPORT_GAP` reports omitted `diagnostic_records` and `control_records`
separately. These are display-record counts, not source-log line or failed-media
counts. Diagnostic omissions leave intact result counts usable. Missing control
records still invalidate completion evidence even when a later summary arrives;
the interface never manufactures an empty `MFB_BATCH_RESULT` to represent display
pressure. Invalid gap reports also fail closed. Neither case alters worker or
history counts. Missing count reports receive a scoped notice; independent delivery
facts remain visible without being substituted for the missing processing totals.

Oversized source lines may span multiple bounded display records. The 3,000-line view includes a notice when older content has been removed and retains the newest
2,999 lines. Clearing or trimming this view does not delete backend records.

These notices direct users to inspect **saved content** in Processing History;
they do not promise complete persistence. Backend write failures remain explicit,
and no successful-write receipt is inferred from UI activity. Startup diagnostics
truncated by the bounded readiness check have a separate notice: only the prefix
was retained, with no invented omitted-line count or batch-history claim.

After draining a launcher-managed invocation and flushing its output writer,
`MFB_HISTORY_OUTPUT_STORAGE` records that invocation's observed records,
transaction-committed records and committed UTF-8 text bytes. Bytes exclude row
metadata, database overhead and implicit line delimiters; these are captured
text records, not original process bytes or media counts. Structured config
markers are stored separately and are not included in these totals. A rollback
does not advance the totals; retrying a buffered transaction cannot double-count.

The receipt distinguishes storage failure from incomplete output collection.
Even committed received text is not evidence that collection completed or the
worker succeeded. History shows both states, counters and the original storage
diagnostic for the bound run/invocation. Missing old receipts remain unknown;
invalid, unbound or conflicting receipts are not reconstructed from current UI
activity. A child-printed receipt is ordinary text, never a parent audit event.
Neither receipt state changes independently established media counts or delivery
proof. Storage or receipt-write failure remains an explicit launcher error after
the child is drained, without discarding the child's reported counts or exit.

Fast IMG keeps the worker's measured counts and exit code in the history summary
when independent delivery verification or output cleanup fails afterward. The
terminal run event carries the later failure. An unavailable verification leaves
its integrity state and issue count unknown, and blocked cleanup remains an
unmeasured cleanup receipt.

An unavailable independent Fast IMG verifier can report a controlled cause in
the terminal run event. The launcher preserves the verifier's cause and only
publishes the live receipt after recording the same cause in History. The live
result requires a matching worker run identity, normal nonzero completion,
complete processing counts, and the corresponding unattempted cleanup receipt.
Reopened History binds its terminal cause and cleanup receipt to the same run.
The main window and History localize the known cause. Missing, conflicting,
or unrecognized evidence leaves the generic result in place, and separate
integrity failures retain priority. Raw verifier stderr is kept out of the
terminal event. Once a verification
result is measured, a later cleanup error does not rewrite its issue count
or status. In checkpoint-owned output directories, cleanup can remove a
recognized Finder `.DS_Store` when it is the only remaining entry. This
requires the same fresh Photos custody checks as other output cleanup.

If an attempted output cleanup leaves the folder, its receipt can record a
bounded read-only inventory of the remaining regular files and their logical
bytes, subdirectories, symbolic links, and other entries. The inventory
ignores link targets. Unavailable or incomplete observations have unknown
counts. A bounded relative-path sample is available in full History details
and hidden under display privacy. The record describes what was observed
during cleanup and carries no ownership or deletion authority.

Fast IMG never sweeps the working copy by format or filename. A reserved name
does not authorize overwriting or unlinking a file. Re-encoding an occupied
path reserves another name. Rejected recorded media can be removed only after
checking the exact saved path and complete digest without following links.
The delivery gates verify the recorded media inventory. Independent verification
reports unrelated entries, including unexpected files of the target format.

If a source has an adjacent AAE adjustment file, primary media cleanup requires
a current byte-identical AAE beside the converted output. Both AAE copies are
retained. Fast IMG places the companion beside the verified final media, using
the selected output name and the admitted companion digest. Replaying a pending
publication checks the same pair. Unclaimed files in an older staging directory
are preserved. Photos custody covers the media and leaves the local media/AAE pair
in place. Original-format Tier-2 delivery keeps AAE-bearing sources and their
companions because that route has no verified companion delivery.

During cleanup, the indexed Photos lookup can reuse its read-only database
connection and prepared statements. Each removal still starts a fresh
transaction for the exact UUID, checks the database identity and schema,
and rereads the complete original and its quarantine attribute. Unsupported
original layouts still use the existing verifier.

Photos import resource diagnostics are sampled at most once per 30 seconds
within an import profile. Only actual AppleScript media submissions pause
between manifest chunks for Photos to flush its buffers. Native helper errors
report the phase and a private diagnostic location. Raw replies and helper
stderr are kept out of the session error.

Fast IMG checks the macOS quarantine attribute on both the working copy
and the current Photos original selected by UUID before deleting sources.
On a byte-identical generated JXL or AVIF inside the checkpoint-bound library's
managed originals, the exact local Photos sandbox record seen in live tests
(`0082`, a timestamp, `Photos` or `photolibraryd`, and an empty download
event field) is recorded on disk and does not block cleanup. The record remains
on the original. Download, hard quarantine, unknown records and any mark on a
working copy still block deletion. Existing import receipts remain available
for fresh verification.
macOS file metadata copying applies the existing xattr exclusion list even when
native ACL and stat copying succeeds. Before Photos submission, Fast IMG clears
quarantine only from pending, checkpoint-bound generated files and verifies
the attribute is absent. Original-media candidates and already imported
resources receive read-only quarantine checks. Fresh verification logs separate
counts for working copies and Photos originals with blocking marks.
For a Tier-2 JXL or AVIF submitted directly, the same local record is accepted
only with a clean submitted file, an exact match of the complete managed
original, and the saved library and UUID. The verifier reads the current
original again before cleanup, and the worker checks the source attribute
again before unlink. With an XMP sidecar, Fast IMG submits a verified private
copy. A download mark on the source alone permits cleanup only with a clean
submission receipt, fresh custody of the exact managed Photos original, and
unchanged source and sidecar proofs. A marked direct submission, an active
mark on the Photos original, or an unresolved historical receipt retains the
source. The input and Photos attributes are read-only throughout cleanup.
The final result receipt carries both location counts when quarantine is the
sole blocker. One asset can count in both locations. Continue an existing
Photos task to recheck its saved resource UUIDs. Starting a fresh task can
submit new assets and does not repair attributes on existing Photos originals.
If the working copy changed after a recorded import, resume preserves the
existing import receipts and stops before automatic rebuild or re-import.

On a mixed cleanup resume, final Gate 2 decodes outputs for remaining
source pairs with per-pair input and tool verification. It checks the whole
output inventory and decodes the outputs whose sources were already removed.
All outputs receive a fresh decode in the same cache-disabled attempt.
Each new deletion proof must match both digests in the saved delivery. If an
absent source reappears before cleanup, it and its companion stay in place
and cleanup reports the change.

Include `fast_img_delete=info` in `RUST_LOG` to record aggregate timing for the
final JPEG-to-JXL delete proof. The timing event carries no asset paths.
Worker-time totals include hash reads, scratch allocation, decoder startup,
decoder completion (including its JPEG write), and orientation/gain-map
checks. These totals can overlap across workers. Exact JPEG reconstruction
uses shorter initial process polling and the existing deadlines. The
independent orientation check streams the full binary PAM raster
from djxl. It verifies its byte count and displayed dimensions for every size.
The intermediate raster does not serialize the source ICC as a PNG chunk. Final hashes must match the
hashes observed during the exact roundtrip.

For standard IMG, VID and mixed runs, History counts OS-confirmed starts
against the ordered per-file plans for both workers. Version 1 plans cover
only IMG, even when the run also invoked VID. If dispatch stops, a receipt binds the untouched suffix by
run, position, invocation IDs and argument digests. A cancellation observed before
the current worker's launch request includes that file in the unstarted suffix,
even if the scheduler already took it from the queue. Version 3 records the
exact XMP argument for every planned file. Version 4 also binds the AAE
argument, including on the undispatched suffix. History checks each sidecar's
relationship to the input and compares the claim with the requested worker
arguments or the recorded suffix digest. The selected run's local
diagnostic export includes these historical sidecar observations. Version 1
and 2 plans did not record the sidecar. A request without a
process observation stays unknown. Each valid per-file request consumes
its own plan once. The reader separately limits unplanned requests to 1,000
per run and retains its per-session byte and event limits.

For standard IMG, the detailed routing preview (schema 12) and version 3 or later
History plans can include a source format and its JXL fidelity constraint.
Discovery reads the header and hashes the full file using the same open file.
For JPEG the JXL route requires byte-exact JPEG reconstruction. For PNG it
requires lossless pixel encoding. Other recognized headers leave compression
and fidelity to the worker's media inspection. History binds this observation
to the original queue entry, source digest and invocation. Its local diagnostic
export can show it even for a worker that never started. Earlier plans have
no such observation. The field records no chosen encoder, actual distance,
effort, successful verification or permission to delete a source.

A signal-terminated worker has a PID and signal number in its process receipt.
Its live and stored processing counts carry a null exit code. Older summaries
can contain an internal `-1` in this field. History interprets that value as a
missing exit code only for a failed or cancelled run with exactly one request
in the affected pipeline and a matching observed spawn and signal termination.
Ambiguous invocations, conflicting evidence and negative item counts remain invalid.

History's file-failure details and their complete-detail copy include the
associated worker launch and execution evidence. The recorded run, invocation
and pipeline must match exactly, with one unique launch record; missing,
conflicting or mismatched records remain explicitly unavailable. The details
show the requested program, observed executable path, exact arguments and
pre-launch binary identity, followed by independently recorded child PID and
exit or termination signal when available. Missing process observations do not
turn a launch request into an observed start or exit. Invalid process evidence
does not hide a separately valid launch record. This identifies the processing
worker. Fast IMG file failures separately record their known admission,
encode or publication, local verification, metadata preparation, Photos
import, or source cleanup phase. Original-format preparation reports AAE
and XMP failures against the original path. Per-file primary and original
source cleanup stops record the exact media path and reason
without adding a conversion failure or claiming the source or its companion
was retained. Older receipts leave the phase unknown. The observations do not
identify the individual encoder or prove the current safety of the source.
The File Issues tab shows each recorded phase, including cleanup issues in
runs with zero conversion failures. Selecting a missing recorded absolute
path displays a location warning. Show in Finder rechecks the recorded path
at the time of the action.
For a failure with an admitted source hash, the worker can also record the
content format. It reads the signature and hashes the same open regular file,
then checks the path still names that observation. A changed, missing,
linked or unidentified source leaves the format unknown. This optional field
describes the source at the time of the failure record. When Gate 1 isolates
an output on Unix, that same full source read supplies the format observation.
Writing the failure receipt rechecks the path and file identity. Platforms
without the equivalent identity check reread the source bytes. A matching format
does not establish media validity, retry eligibility or permission to delete.
For a hash-bound JPEG with an encoding-stage missing-EOI reason, History
explains that this check requires a complete source. Other failure records
leave the value of retrying unknown unless separately established.
File failure details follow the actual SQLite output sequence. Repeated exact
observations retain the first and last sequence and their occurrence count.
Related invocations are shown only in the same run and pipeline, with the exact
UTF-8 relative and absolute source paths present and equal. The link identifies a
recorded location. It does not establish unchanged bytes or a common cause.
Under display
privacy, program names, paths and arguments stay hidden because the same worker
can receive routine files alongside a failed file; the explicit failure details
and recorded numeric process outcome remain available.

A Fast IMG result can carry up to eight exact relative paths whose source
bytes were re-read and matched their recorded BLAKE3 at the end of that attempt.
History displays this fact for a file only when the output receipt and file
diagnostic agree on the source path and worker invocation within the run.
Paths outside this bounded observation, including older receipts, have no
file-level proof. The recorded match does not describe the current filesystem.

History actions use visible text alongside native symbols. Output viewing,
cleanup inspection and diagnostic export are grouped separately from record
location, copying and removal; progress and status have their own line. Viewing
cleanup details does not delete files. Record removal retains its existing
selection checks, preview and confirmation. Under display privacy, the copy
button reads **Copy visible content**, including after a language change, and
raw export remains unavailable.

The legacy `cache_cleaner --purge-session-state` command refuses unscoped
removal before opening application state, including when passed `--yes`.
Select exact runs in Processing History or use the existing History cleanup
preview and confirmed snapshot token. Temporary paths, progress and lock files
are not removed by the legacy command.

For a single recorded Fast IMG working copy, cleanup details can also read the
current contents with `verify --fast-img-cleanup-inventory WORKING_COPY`.
It reports file counts and logical bytes. Regenerable copies require the saved
output hash, an independently re-read byte-identical source, and a complete
history with no Photos submission or cleanup in progress. Other hash-matching
recorded outputs remain protected for recovery. Changed or untracked contents
remain unclassified. The scan observes up to 16,384 entries, 32 directory
levels and 256 MiB of hash work, and reports failures without guessing. Path
samples are bounded and hidden in display privacy. The result describes a
read-only observation and grants no deletion authority.

After verified Fast IMG Photos delivery, cleanup details also show observations
from up to eight historical working copies with saved checkpoints for the same
source and strategy. The history check is read-only. It reports absent, empty
or nonempty directories and distinguishes records for recovery or local
delivery. A saved path alone cannot establish that a directory still belongs
to that run. Where the inventory can be read safely, it records regular file
count and logical bytes. Display privacy hides historical paths.

Current Fast IMG Photos output cleanup rechecks the admitted output directory
identity around custody verification and before each deletion. A replacement
at the same path cannot inherit the active cleanup. Cleanup checks for pause
or cancellation between file transactions and before directory pruning.
Directory pruning is limited to ancestors of recorded delivery paths.
Unrecorded empty branches remain visible as residual directories.

The native history list uses an unstriped background and a centered empty-state
message. An empty history, a search with no matches, and records that could not
be read have different guidance; a read error is never presented as a clean,
empty history. The action area is separated from the records with a native
divider and rounded system buttons. These presentation changes do not change
stored results or the conditions for enabling actions.

### Optional Display Privacy

The native **Hide routine file names and paths** preference is off by default.
It changes presentation and copied visible text only; it is not a runtime media
policy and does not redact existing SQLite rows, disk logs, manifests, terminal
output or delivery proofs. Enabling it retains structured counts and progress,
hides normal-item paths and unclassified free-form text, and keeps explicitly
identified problem details available for diagnosis. A filename containing words
such as `error` or `failed` does not itself identify a problem.

Main-window and History rendering use the same preference, including tooltips,
configuration/argument details and visible-text copying. Raw log/JSON export and
external-log actions are unavailable while this display mode is enabled, because
those records have not been redacted. Turn the preference off to inspect them.
Unknown diagnostic continuations can remain hidden; this mode does not promise
that every arbitrary log line can be safely classified or anonymized.

### Native Photos Import Attribution

Photos/macOS may retain the importing application's identity on imported media.
The import setting and in-app guide explain that this may be unwanted and may
persist after import. Selecting another backend is not a guarantee that no
attribution will be recorded. The UI does not promise to erase existing source
attribution.

Packaged native helpers inherit the parent application's display name and icon
when built. The main and helper bundle identifiers and executable identities
remain unchanged. Updating future helper branding does not retroactively rename
attribution already stored by Photos, and the displayed name/icon ultimately
remain subject to macOS behavior.

### Runtime JSON

| Field | Default | Meaning |
| --- | --- | --- |
| `execution.error_mode` | `log-and-continue` | IMG/VID recoverable failure policy, including Fast IMG encoding waves and independently isolatable local verification failures. `fail-fast` stops after draining current work; shared safety failures always block and intentional skips remain skips. `--error-mode` overrides files. |
| `img.allow_database` | `false` | Controls optional database access. Quality inference is frozen. Photos custody verification and explicit database maintenance retain their own settings. |
| `img.quality_heuristic` | `false` | Frozen. The resolver converts previously saved `true` values to `false`. Delivery uses measured candidates and verification. |
| `img.allow_size_tolerance` | `false` | Opt into per-image growth in IMG or Advanced IMG. Fast IMG checks the complete delivery size, and AVIF candidates also check the media payload. Advanced IMG measures the encoded media payload. |
| `img.size_tolerance_bytes` | `524288` | Inclusive growth budget in bytes. Settings offers 512 KiB and 1 MiB presets and an exact byte field. Editing the budget alone does not enable it. A change to the active budget requires compatible checkpoint evidence. |
| `img.jpeg_effort` | `11` | Upper E2–E11 bound for adaptive reversible JPEG comparison. |
| `img.jxl_distance` | `null` | Optional maximum D for policy-eligible pixel exploration. |
| `img.jxl_effort` | `null` | Optional E2–E10 ceiling for pixel effort exploration; default E10. |
| `img.jxl_effort_search` | `full` | Compare every effort at a common quality from E1 to the ceiling. Legacy `adaptive` settings migrate to `full`. |
| `img.jpeg_effort_search` | `full` | `adaptive` compares E1 through the configured ceiling. `full` compares all E1–E11. |
| `img.quality_search` | `adaptive` | Guarded standard D or Fast AVIF Q exploration. |
| `img.avif_speed` | `0` | Speed 0–10 for Fast AVIF final comparison. |
| `img.avif_metadata_policy` | `clear` | Explicit private Fast AVIF removable-metadata policy; currently the only supported value. Does not change standard JXL preservation or authorize source/sidecar deletion. |
| `img.fallback_policy` | `strict` | `strict`: no compatibility/repair retries for a requested encode. `same-semantics`: allows compatibility retries and e11 to e10 on original JPEG bytes. `repair`: also permits the existing guarded repair paths. Full JPEG comparison never changes candidate parameters or repairs input. All delivery and exact reconstruction checks remain mandatory. |
| `vid.codec` | `hevc` | Standard video-run output codec, `hevc` or `av1`. VID `--codec` overrides the file and marks its source CLI. |
| `tools.policy` | `single` | `single` forbids governed alternate image encoding/recovery tools. `fallback` permits alternatives only with the route's other required permissions; it does not itself authorize repair. Required detection, decoding, metadata and verification are unaffected. |
| `tools.paths` | `{}` | Tool-name to absolute executable-path overrides, also accepted as repeated `--tool NAME=PATH` flags. Existing tool health checks still apply. |
| `performance.mode` | `adaptive` | Shared IMG/VID memory-aware scheduling. `relaxed`, `balanced`, and `tight` request fixed tiers without removing memory safety caps. `--performance` overrides JSON; legacy `MFB_PERF_TIER` remains lower priority. |
| `photos.backend` | `native` | Requires PhotoKit with a proven target library. `auto` opts into observable AppleScript fallback before import intent; `applescript` explicitly selects compatibility. `photokit` is an alias for `native`. |
| `photos.import_root` | `null` | Top-level Photos folder name. `null` keeps the existing default. |
| `photos.album_name` | `null` | Base Photos album name. `null` keeps the source-derived name. |
| `photos.preserve_folder_structure` | `true` | Appends relative source subfolders below the configured names. |
| `photos.native_batch_size` | `100` | Native import transaction size, 1 through 1000. |
| `photos.import_batch_size` | `50` | AppleScript scheduling batch, 1 through 50. Existing transaction safety cap of 10 remains. |
| `photos.verification_batch_size` | `250` | Native verification window and shared Photos query cap, 1 through 1000, independent of transaction size. AppleScript retains its existing checkpoint windows. |
| `photos.adaptive_batching` | `false` | Opt-in native transaction sizing after complete verified cycles. Also accepts `--photos-adaptive-batching=false`. |
| `photos.native_min_batch_size` | `50` | Adaptive lower bound, at least 1 and no greater than the upper bound. |
| `photos.native_max_batch_size` | `1000` | Adaptive upper bound, at most 1000. Initial transaction size must fall within these bounds when adaptation is enabled. |
| `photos.target_batch_seconds` | `10` | Verified-cycle latency target, 1 through 600 seconds. |

### Recovery Operations Versus Encoding Tools

The GUI calls `img.fallback_policy` **Encoding retries and repair**, and
`tools.policy` **Permitted encoding tools**. The defaults use the primary
encoder directly. A library caller with no installed runtime configuration
also needs an explicit configuration to authorize compatibility retries, repair
or alternate encoders. A recorded permission describes the eligible attempts.
The per-file receipt describes what actually ran.

- JPEG compatibility retries use `same-semantics` or `repair`; a supported E11 to
  E10 retry still requires exact reconstruction from the original JPEG bytes.
- The supported ICC D50 repair requires `repair` and its specific error trigger.
  It patches a temporary profile and retries the same `cjxl`, so `single` does
  not by itself forbid that operation.
- A D-search probe's alternate ImageMagick encoder requires tool permission and
  expert opt-in. `img.fallback_policy` is not a universal switch over all internal
  retries or alternate probes. External pixel recovery has additional repair
  permission requirements.
- Full E1..E11 JPEG comparison does not change parameters or repair input to fill
  a failed level. Recovery permission never relaxes that boundary or mandatory
  original-byte reconstruction and delivery checks.

The native guide explains these cases directly from Settings. Per-file executed
tool identities and recovery outcomes remain distinct from the saved permission.

### Inspect A Tool Without Processing Media

```sh
img config tool cjxl
img config tool cjxl --tool cjxl=/absolute/path/to/cjxl
vid config tool ffmpeg
```

This opt-in diagnostic loads the same effective configuration as the worker,
installs it only in the short-lived inspection process, and uses the shared tool
selection order. It executes bounded version commands, not a media conversion.
The GUI calls it using its immutable current draft, independently for IMG, Fast
IMG or VID; opening or closing the report does not apply the draft.

The schema-1 JSON reports `name`, `path`, `configured_path`,
`configuration_source`, `status`, `version` and `diagnostic`. A successful version
command with nonempty output is `version_reported`. A resolved tool whose version
cannot be established is `version_unconfirmed`; an unresolved selection is
`unresolved`. Missing information remains null, never an invented version.
Commands use the tool-appropriate version argument, accept version text from
stdout or stderr, and have a three-second deadline per probe. On Unix, each
diagnostic runs in an isolated process group; ordinary background descendants in
that group are stopped before output is drained, including when the parent exits
first. This is not a sandbox for programs that deliberately detach from the group.
Platforms without this isolation report unsupported inspection rather than run an
unbounded version command. Diagnostics and version lines are bounded; normal
processing's resolver/cache behavior is unchanged.

This is a fresh path/version observation, not an inventory of every route
dependency, a codec capability test, proof of an actual per-file invocation, or
permission to bypass tool/recovery policy. The common-tool GUI view does not claim
that every listed tool is needed for the selected file. Inspect again after a
configuration or environment change; execution still resolves and verifies its
own tools and artifacts.

### Photos Import And Verification Windows

Native import and verification windows can have unequal sizes. Only committed
identifiers are queued, never media bytes; the pending identifier count stays
below the verification size plus the configured maximum transaction size.
Verification applies backpressure once its threshold is reached. One subsequent
transaction can overlap verification and checkpointing, with one writer only.
Every successful verification window creates a durable checkpoint; an error
stops submission and leaves sources and native journals for reconciliation.
An in-flight reply is drained even on verification failure before leaving the
transaction boundary; journals remain authoritative for recovery.

Adaptive mode halves transactions on high memory pressure or a slow verified
cycle, and doubles them after two cycles below half the target, within the
configured bounds. Split verification tails do not count as separate healthy
cycles. Decisions are logged and never retry a failed transaction. The native
profile reports committed/verified counts, peak identifier backlog, transaction
p50/p90/p95/p99 and verified throughput; these are measurements of this run,
not a Photos or iCloud completion guarantee.

`MFB_FAST_IMG_ICLOUD_VERIFY_BATCH_SIZE` remains supported as a legacy preference
with its historical cap of 128; JSON and explicit CLI values override it.
Without this override, the configured shared query cap is now 250 instead of
the older unconfigured compatibility default of 64.

Photos names are single components: empty names, dot components, path
separators and control characters are rejected. Both primary output imports
and modern-format original imports use the same naming policy. A checkpoint
binds the naming policy before import; a changed policy cannot reuse that
checkpoint's custody proofs. Restore the previous names or start a separate
task with `--no-resume`. Legacy checkpoints containing Photos state require
legacy naming until reconciled.

Default names now derive directly from the original input directory for both
converted outputs and retained originals. Collision-generated output names
such as `Batch_optimized_2` and custom output paths cannot create a second
output-derived album. Legitimate suffixes in source names are preserved.
Existing checkpointed asset UUIDs remain authoritative and are not reimported;
this fix does not automatically merge or delete previously created albums.

## Cancellation And Result Evidence

Cancellation describes process control, not a reversal of completed work or an
explanation for an existing integrity failure. The native result overview and
History keep known verification conflicts above the cancelled status. Later
matching counts cannot clear those conflicts or change recorded media counts.
An ordinary cancellation without such evidence remains a neutral stopped state;
missing completion receipts after cancellation alone do not invent an integrity
failure. Original diagnostics and the cancelled process outcome remain available.

## Verification And Scheduling (2026-10-01)

Apple Silicon memory sampling reads the actual `vm_stat` page size rather than
assuming 4096 bytes. Admission workers share a sample for at most 250 ms,
including failed samples; expired samples are re-probed. This corrects a 4x
underestimate on 16 KiB systems without removing memory-pressure limits.

Gate 1 performs cheap count/size/hash checks before expensive proofs and records
each executed check's duration. In record mode, explicitly file-local metadata,
or orientation failures do not prevent the remaining required checks.
The initial failed Gate never passes: exact, unique source/output mappings and
unchanged hashes must authorize recording each rejected asset as failed and removing
only its owned output. The remaining subset then runs all six checks again before
delivery; no source is removed by isolation. Fail-fast and shared tool, protocol,
inventory, identity, persistence or cancellation failures still block delivery.
Missing or ambiguous scope is shared, never inferred from a nonempty path list.
Local progress reports these recoverable checks as `file_failures`, not a passed
Gate or a shared terminal failure. The human summary uses `FILE_FAILURES` only
after all six checks complete with identified file-local faults. GUI confirmation
still requires the final delivery/retention receipt and successful survivor
verification; shared `failed` events remain sticky even after a later PASS.
Gate 2/3 shared custody and asset-relationship failures remain blocking; record mode
does not waive them or turn unchecked assets into successful deliveries.
An external decoder's nonzero exit alone does not prove a file-local defect: resource,
storage and tool failures can share that exit code, so unclassified decoder errors
remain blocking until a reliable file-specific cause is available.
Orientation tags are queried in batches of up to 128 files, with exact per-file
response accounting. Missing, duplicate, unexpected or error responses fail
closed. JPEG reconstruction and decoder checks remain separate and mandatory.

An isolated 32-image comparison using the installed ExifTool returned identical
orientation results: batch 115 ms versus individual probes 2525 ms. This is a
local orientation-probe measurement, not a full-pipeline or Photos speed claim.
No production library was accessed during this increment's tests.

Embedded metadata audits also query source, output and optional XMP in a single
bounded invocation (up to four unique files), reusing the source-sidecar map
inside that audit. No cross-run or timestamp-only proof cache is introduced.
Responses must identify each requested path exactly once; empty output and
per-file tool errors cannot become an empty successful metadata map. A local
pair comparison returned identical maps in 115 ms versus 238 ms separately.
Sidecar precedence, wrong-source rejection and exact APP13/JXL reconstruction
requirements remain covered by regression tests.

The legacy `--allow_expert_options` flag maps to `repair`; an explicit
`--fallback-policy` takes precedence. The default remains strict. Full JPEG
comparison never silently changes a requested effort, even if recovery is enabled;
adaptive comparison retains their explicitly permitted compatibility rules. No setting disables exact
JPEG reconstruction, metadata preservation, source retention on failure or
pre-delete Photos custody verification.

Image policy belongs to `img`; the launcher and `vid` also resolve the shared
performance policy. Not every developer/debug variable or separate video
quality setting has been migrated. Database credentials
remain in the existing private database configuration. Real-library throughput,
TCC prompts, crash/restart acceptance and manual Photos comparisons are
separate from parser and isolated regression checks.

Native backend selection applies to checkpointed outputs, modern originals and
generic media import. Original imports have a separate durable journal namespace
and persist verified UUIDs after each window. Ephemeral XMP staging paths may
change on resume only when filename, resource type and original-byte hashes
still match. Generic media are batched by source parent/album, with durable
state outside user media folders. Previously verified assets are rechecked by
UUID rather than filename; explicit Native failures never silently fall back.

Fast IMG reports `MFB_FAST_IMG_RESULT` before propagating delivery/finalization
errors. Known success/failure/skip/ignored counts survive a nonzero exit;
unprocessed entries and unknown retention have explicit fields. Primary cleanup
completion is persisted before the independent original import begins. For a
journaled task with pending originals, `--retry` can continue original delivery
while retaining primary failures. Once the task settles, those failures are
eligible for a separate `--retry-failed` attempt.

### Deferred Photos Delivery

On macOS, Fast IMG identifies the active library from the database held open
by Photos. With a saved library binding, that database must match the saved
path. If Photos is closed, Fast IMG requests one launch and waits for its
database to open. If Photos is already starting, Fast IMG waits for that
selection. Native import still checks an asset witness before submission.

`photos_delivery_deferred` is a typed target-preparation outcome, not a verdict
inferred from an error message. It applies after primary verification when a
temporary discovery, witness or activation failure leaves pending delivery before
primary source cleanup. Permission errors, invalid target evidence,
cancellation, unrelated finalization errors and
unreconciled native journals do not qualify. The worker and launcher still exit
nonzero; encoded and pending counts are not promoted to delivered counts.

The result also records `primary_verification_complete`, `source_directory` and
`output_directory`. The launcher persists the current result as
`MFB_HISTORY_FAST_IMG_RESULT`, bound to its run ID, only after reconciling counts
against captured worker statistics. A malformed, duplicate or conflicting result
does not authorize post-run cleanup. History and the native result overview use
the same receipt and retain the original error and exit details.

The waiting-delivery presentation currently covers one selected directory and
requires matching source/output scope, complete counts, expected normal nonzero
exits and no independent integrity or
failed-source verification fault. Missing or contradictory evidence remains
unconfirmed. The recorded output location is not proof of current contents or
permission to delete it. Resuming still requires ordinary checkpoint, content and
Photos reconciliation; this status adds neither an automatic retry nor a claim
that all pending outputs are reusable.

### Photos Operation Progress

Fast IMG emits `MFB_PHOTOS_PROGRESS` for native imports and checkpointed
AppleScript imports of primary outputs and tier-2 originals, using the existing
serialized terminal-marker channel. Schema 1 records a local `operation_id`,
increasing `sequence`, the `current_pending_import` scope, phase, fixed
`pending_total` and `verified` count. The phases distinguish target
preparation, old-intent reconciliation, import submission and local verification.

The inventory contains only this operation's pending source identities. Already
proven checkpoint assets are excluded. Reconciled old intents count only when
they belong to that pending inventory and their newly verified checkpoint has
been saved. A repeated or unknown identity cannot increase progress, and a
checkpoint write failure does not advance the verified count. Prefetched import
may overlap verification; the visible phase describes the current verification
work, not an assertion that no other request is in flight.

AppleScript resume reconciliation uses the initial pending inventory even when
it rebuilds the import plan. Newly proven assets in that inventory advance
progress; older proven assets do not. Group and individual verification results
advance only after checkpoint persistence, including successful items preceding
a later failure. Same-run recovered assets are already checkpointed before they
advance progress.

When an encoded working-copy file has an adjacent AAE, AppleScript submits a
same-name, independently hashed copy from a private directory without the AAE.
Its submission permit binds the actual temporary path. The local AAE stays with
the working copy, and the original output path still supplies the delivery
evidence. An empty AppleScript response triggers exact reconciliation before
the current attempt ends. Without a verified original, the attempt stays
pending and sends nothing further for that request. Explicit continuation
rechecks held requests against current original bytes. This also covers
interruption before a reply arrives, as described under Photos Submission
References.

Checkpointed original-media imports share the native original-media plan. Prior
receipts must pass the existing live custody recheck and match the candidate's
delivery hash before they are excluded from pending work. Each newly verified
AppleScript original is saved separately, before the next item is submitted.
XMP-enriched deliveries retain distinct source, delivery and sidecar hashes in
the saved receipt. Both backends publish an updated in-memory tier-2 marker only
after its atomic write succeeds. A later item failure therefore does not erase
earlier durable receipts; the next attempt plans only the remaining candidates.
The progress scope starts after metadata staging: preparation failures remain
separate batch failures, not verified imports or part of its denominator.

`completed` requires the pending inventory to be fully checkpointed and the
existing asset-count checks to pass; the AppleScript path also requires zero
deferred item failures. An unfinished operation emits `stopped` when its scope
exits; that includes cancellation, failure and a permitted
pre-import handoff to the AppleScript backend. The latter opens a separate
operation without inheriting the native operation's counts. Neither terminal
event determines the whole run's outcome. The native GUI releases a closed
operation's progress row to subsequent activity. Without a positive denominator
it shows activity, not a percentage; an active operation is never rounded up to
100 percent.

Malformed, replayed, out-of-order or conflicting progress becomes unavailable,
not a fabricated completion or a change to authoritative batch results. Per-process
counter high-water marks reject closed-operation replay without the former
64-operation display limit. Same-batch PID reuse with a reset counter is rejected
conservatively; a new batch resets this local presentation state. These operation
IDs are presentation scope, not persistent file-task identities. The
events travel through the existing captured worker-output path; they do not
create a second state store, authorize deletion, prove later Gates or iCloud
completion. Generic candidate imports without a checkpoint do not emit this
durable progress. Local Gate 1 file-check activity is documented separately below. Synthetic
regression and GUI fixtures do not replace authorized live-library delivery
acceptance.

### Photos Original Custody Reverification Activity

The existing `MFB_GATE_ACTIVITY` schema 1 also accepts `gate=photos_custody`.
It reports live Photos-original custody rechecks for converted outputs and
tier-2 originals before cleanup or during library binding. These events come
from the full resource verification path.

`inventory` has no file denominator. Once nonempty relative paths and Photos
UUIDs are present and unique, `original_bytes` uses that fixed receipt inventory.
The existing query resolves those UUIDs; each current original is read in full
and BLAKE3-compared with its recorded library-delivery hash, or the recorded
output or source hash for an exact-copy receipt. The numerator advances only
after the current file is checked and its bytes match. Quarantine can still
block final Gate 2 after all bytes match.
Intermediate updates are coalesced at 250 ms; terminal events retain the exact
matched count, including the matches preceding a later failure.

An ambiguous inventory fails without a denominator. Query, missing-original,
read or hash errors remain failures; they do not count as matched files. Empty
inventories do not query Photos or display a percentage. Within one stage, the
GUI rejects changes to gate scope, check count or an established file denominator,
decreasing matched counts and a partial `passed` event. An active row cannot
round up to 100 percent, and later activity cannot erase a recorded safety risk.

This progress is a current local byte-custody observation, not a persisted
checkpoint, whole-batch completion, deletion authorization, iCloud proof or a
replacement for source, metadata and sidecar deletion gates. It adds no state
store or extra media query.

The launcher also streams this local custody activity from the independent
verifier while it is still running, including a cleanup-only recovery. It
relays only the verification phase and bounded custody events that match the
spawned verifier's process ID. The final integrity result is handled separately
after exit. Cleanup's own follow-up recheck adds no second progress sequence.

When finishing an existing failed-only Photos attempt whose source root is
already absent, the same activity counts the combined output and original
receipts after their UUIDs resolve. A resource advances the count after both
its full hash and quarantine check pass. The separate finalization transaction
must still succeed before the task is reported as complete.
For each encoded output, finalization compares the current artifact size with
the source byte count bound to its original admission path and digest. The
saved size tolerance also applies when the source directory is gone.

### Local Gate 1 File-check Activity

The existing `MFB_GATE_ACTIVITY` schema 1 reports file-check attempts within the
local verification gate. Hash and metadata checks count the current recorded
source/output mapping pairs. Orientation and decode checks count the actual
output files being checked. These are stage-local inventories, not the batch's
discovered, successfully processed or Photos-verified media counts.

Hash and metadata progress requires a nonempty mapping inventory matching the
expected count. Orientation progress starts after its existing shared metadata
probe succeeds. An unavailable or inconsistent inventory has no invented file
denominator. Each completed attempt advances the numerator, including attempts
that fail; the existing check result, affected files and failure scope still
decide whether the gate passes or further work is blocked. A complete attempt
count does not prove a successful check.

Updates reuse the existing 250 ms coalescing and captured worker-output channel.
There is no additional media scan, hash, metadata query or separate state store.
Within a check, counts cannot decrease or change denominator. Starting another
check releases the preceding check's file-count scope. Malformed or conflicting
events make progress unavailable without changing verification results.

The native GUI and History retain the stage name and real counts. A complete
file count or a completed local gate does not establish whole-batch completion,
Photos custody, deletion authorization, a persistent checkpoint or iCloud sync.
Photos original-custody progress above has a different numerator: it counts
successful byte matches rather than completed check attempts.

Before primary source cleanup, the GUI reports how many existing sources have
passed fresh verification against their recorded delivery. The denominator
comes from the current cleanup inventory. Already absent sources have a
separate outcome. Parallel checks advance only after the source and output
hashes match the recorded pair and the format-specific verification succeeds.
A failed check retains the matched count. Actual unlinks have separate receipts.

### Final Photos Gate Relationship Activity

The final uncached Photos gate emits five existing check steps on the same
channel: import receipts, inventory and counts, local custody, quarantine, and
hash relationships. It reports the first blocking check after collecting the
available diagnostic results. During hash relationship checks, the native app
can show completed comparisons when the inventory counts agree and each output
has an explicit, distinct recorded path. A comparison can still fail. Missing
or ambiguous inventory keeps progress at the stage level. This activity leaves
the authoritative final gate outcome, later input rechecks, and source cleanup
authorization with their existing receipts. It adds no media scan, hash or
library query.

During the custody and quarantine steps, a file count appears when the nonempty receipt
inventory agrees with the working and recorded output counts and each receipt
path matches an explicit, unique output path. Each step counts the receipts it
has examined. An unconfirmed custody status or a quarantine flag still blocks
delivery even after every receipt has been checked. The final diagnostic retains
the count from the blocking step. Earlier records
without file counts continue to show the stage alone.

The uncached final sidecar check reports source and companion preparation
as a phase. It reports a file count only after resolving a nonempty set of
exact, unique working-copy AAE observations from the saved admission.
A completed comparison may confirm either the recorded AAE or its recorded
absence. The native display shows completion only after the final
stability check. The count describes that sidecar check.

### Durable Fast IMG Admission

Core SQLite schema 12 introduced exact relative source keys, complete BLAKE3
digests, and observed routes for new Fast IMG full-discovery tasks. Schema 13
adds the adjacent XMP observation, and schema 14 adds the adjacent AAE
observation. The initial ScanComplete checkpoint binds the plan before encoding
or Photos submission. A resume checks the saved plan against current inspected
items. Only durable cleanup evidence can account for admitted files that have
since disappeared.

Each companion observation distinguishes explicit absence, an exact relative path
with complete BLAKE3, and unresolved evidence. Older tasks omit fields they
never recorded. Failed-only retries use their own saved admission records.
The worker rechecks companion evidence before delivery and cleanup. Independent
verification of a recorded AAE requires the selected source and delivery copy
to match the admitted bytes. Primary cleanup keeps the source AAE and verifies
its custody before unlinking the media. The original-format Photos path requires
confirmed AAE absence when the plan records AAE evidence, and checks its selected
XMP before submission. Metadata, Photos custody and Live Photo relationships
still require their own proofs.

`verify --fast-img-admission WORKING_COPY --source-relative SOURCE_KEY`
reads one exact key after verifying the entire saved plan digest. It reports
`recorded` with its historical source hash and route, `not_admitted` for a
missing key in a verified plan, or `unknown` when the task predates this
evidence. An original-format route records eligibility for an actual Photos
run. Admission does not prove a successful encode, current media integrity,
Photos delivery, or permission to clean up a source.

## Launcher Preflight Content Identity

The read-only routing report uses schema 9. Every visible inventory entry
carries `content_blake3`, the lowercase BLAKE3 digest of the complete bytes
observed during that scan. The native inspector validates and displays it.
The inspector reads schemas 3 through 8 under their original matching rules.
Schema 9 uses the worker's lowercase filename and stem lookup in the same
directory for XMP. It reports ambiguity both when several media match a
sidecar and when a medium has several matching sidecars. The original paths
remain byte-distinct. A filename match identifies a candidate only.
Standard IMG and VID workers recheck the selected sidecar and its full content
before processing. A newly appeared, missing, replaced or ambiguous sidecar
blocks that file under the configured batch error policy. In a directory scan,
media excluded by the current processing filter still count as possible owners.
A confirmed metadata mismatch on one staged output records a file failure in
History before the worker exits. In `log-and-continue` mode the launcher can
then submit the next file. `fail-fast` stops the remaining queue. Missing or
contradictory worker counts and unclassified I/O errors still stop the batch.
For selected media, schema 7 samples available and total physical memory once
for the batch. An unavailable or inconsistent probe leaves the observation
unknown. This snapshot neither reserves RAM nor predicts encoder peak usage.
Directory observations include linked targets and empty subtrees. Discovery,
standard command planning and the read-only inspector recheck their identities
and change times before returning their respective inventories.

Standard routing schema 8 reports a disk admission decision on each input.
The launcher groups its selected media bytes by the destination filesystem,
using the closest existing directory for a new output. Each active filesystem
has one 2 GiB allowance. Inputs sharing the same volume share the same minimum.
A filtered in-place input or a zero-worker input with no adjacent output to sync
does not require disk admission. A zero-worker directory with an existing
adjacent output can still sync files and requires the allowance. The launcher
rechecks this conditional output at sync time. This threshold counts selected
media and headroom. Actual output, filesystem overhead, scratch and Photos
space requirements remain unknown. An unresolved active volume leaves the
affected minimums unknown in the preview and blocks execution.
Advanced IMG and VID directory workers also check the output volume before
opening their resume checkpoint. They reuse file lengths from discovery and
compare the sum plus 1 GiB with available space. An unavailable reading is
logged as unknown. A dangling destination link cannot borrow its parent's
free-space reading.
An adjacent input with zero worker tasks and no output contributes no
verification result. A verified sibling retains its measured integrity.
A missing expected output, a failed worker or an unreadable output still
prevents a batch-wide clean result. A batch without verification remains unmeasured.
Schemas 6 and 7 retain their historical batch-wide threshold in the inspector.

Schema 5 groups Live Photo filename candidates within a directory by
ASCII-case-insensitive stem. The launcher checks up to eight unambiguous
pairs per input with a total metadata process budget of two seconds.
A stable JPEG or HEIF and a QuickTime MOV can have matching, mismatching
or unavailable Apple Content Identifier evidence. Ambiguous and unchecked
candidates keep their filename-only status. The report omits raw identifiers.
These observations describe the preflight scan and do not authorize Photos
delivery or cleanup.

Discovery checks the opened file's metadata before and after the read, the byte
count, and the logical path's resolved target. Routing/publication reuse that
observation with inexpensive metadata freshness checks. Standard routed IMG/VID
worker launches re-read their selected sources and compare the complete digest
before spawning; a changed, missing or unreadable source refuses that invocation.
Inspection does not write source media or create output directories.
The same launcher check rejects an explicitly selected single-file output
directory that is occupied by a file or cannot be resolved through its existing
parents. Existing directories and new directories under a valid parent are allowed.
A path containing `..` through a missing directory is rejected before launch,
so simplifying the path cannot conceal a link or create an unintended directory.

This adds one full input read during discovery and one before each selected
source is launched. A later change still requires worker-side admission and
final-artifact checks.

Standard runs can independently verify and record completed input groups when
another group reports accounted per-file failures. A cancelled run or an
unaccounted worker failure stops verification and finalization. Equal
source/output counts require resolved path coverage before reporting MATCH.
When duplicate output paths need comparison, the verifier reads their
complete contents without reusing a digest cache. Fast IMG's internal scan also records regular-file
identity before format probes. It reads each primary source once for its
complete hash and refuses a changed inventory before publishing the scan
result. Resume and verified companion relationships remain separate
contracts. A matching source digest cannot authorize conversion, import or
deletion on its own.
For Live Photos, Fast IMG also records the regular-file identities of
same-stem candidates before reading their formats and identifiers. It rechecks
them before publishing the inventory, including companions outside the
selected inputs. These observations apply to that scan.

## Validation Status (2026-09-28)

This configuration increment is implemented. The wider
Photos throughput project remains partial, not performance-accepted.
Subsequent implementation and real-library measurements are tracked in
[Photos import follow-up](../../hardening/PHOTOS_IMPORT_FOLLOWUP.md).

The first configuration increment used `--locked --profile dev-fast -j 2`
without changing Cargo manifests or the lockfile:

| Check | Result |
| --- | --- |
| Foundation configuration layer tests | 2 passed |
| Configured JPEG effort, database gates and Photos naming/checkpoint tests | 3 passed |
| CLI override and invalid-argument tests | 2 passed |
| Real CLI with isolated HOME/XDG/CWD: precedence, no-config and invalid input | 1 passed |
| JPEG command-attempt policy regression | 1 passed |
| Native journal identity mapping regression | 1 passed |
| Scoped import metrics regression | 1 passed |
| Repeated APP13/IPTC JPEG reconstruction using installed cjxl/djxl/ExifTool | 1 passed, not skipped |
| `cargo clippy --locked --profile dev-fast -j 2 -p img --all-targets -- -D warnings` | Passed |
| Photos helper Swift typecheck (`-parse-as-library`) | Passed |
| `git diff --check` | Passed |

Pre-push expansion also checked all IMG targets. One incomplete-JPEG message
regression failed initially; the production summary was corrected while keeping
the failed outcome and source-retention assertions. The affected IMG library
suite then passed all 96 tests; 158 CLI tests and 27 integration tests had passed
in the all-target run. Native GUI self-tests passed in English, Chinese and
Japanese from an isolated temporary bundle compiled with warnings as errors.
macOS emitted a sandbox-extension warning for that temporary app despite the
successful self-tests; signed deployment and live TCC remain unverified.

These checks do not prove TCC behavior, real Photos crash recovery, or sustained
import throughput. Local validation did not perform a real-library import.
The subsequent dependency/artifact refresh and scheduling checks are recorded
in the changelog. Git publication and remote CI are
separate evidence: verify the exact pushed SHA in the quality workflow.
The September 30 acceptance record supersedes the earlier no-live-import status:
native 1K/10K originals and real recovery were exercised on the original debug
library. Manual Photos, larger production stress and iCloud evidence remain
separate, as listed in that record.

Tool selection currently exposes executable paths and single/fallback policy.
The established recovery ordering is retained; arbitrary per-format tool
reordering is not implemented. The September 30 GUI editor adds per-media
overrides above; it does not rewrite runtime JSON or change tool ordering.

## Remove Selected Processing History

The native history window supports removing one or multiple completed database
runs. It first previews the selected run identities, captured-output rows and
owned logs. Confirmation sends the same selection and snapshot token to the
shared `cache_cleaner` backend; stale selections, active writers, ambiguous
identities and unsupported schemas are rejected before removal.

The backend deletes selected event/output rows in a transaction. External files
are eligible only when their registered ownership, current file identity and
complete content hash agree. Shared session logs and unregistered worker or
legacy logs are explicitly retained, not guessed from a filename or timestamp.
Media, output folders, cache and resume/checkpoint state are outside this action.
An unexpected owned-log failure produces a partial receipt with its retained or
recovery path; expected retention alone does not make the operation fail.

An identity-only `history_removed_sessions_v1` table prevents retained legacy
JSONL files from recreating removed sessions in the window. It contains no media
names or paths, and a retired identity cannot be reused by a writer. The database
file remains available to other runs; removal is not a secure-erasure operation
or an instruction to delete its live WAL/SHM files.

Every history writer, including selected-record removal, retains the WAL/SHM
access files when it closes. The native history window keeps its actual queries
read-only. If system SQLite specifically cannot open a closed history database,
the window first asks the backend to prepare read access, then verifies the
returned database identity and supported schema before retrying the read.
Other errors are reported without rebuilding or clearing history.

For an existing affected database, `cache_cleaner --history-prepare-readonly
--history-directory <existing-log-directory> --json` performs that same bounded
preparation. It opens only an existing, privately owned regular database, sets
query-only mode, validates its supported schema, retains SQLite's access files
and proves a cold read. It does not create a database, migrate the schema, delete
rows, or treat unreadable history as an empty history.

Controlled errors attempt no-clobber log restoration and report any recovery
path. A hard crash between renaming logs to `.pending` files and committing the
database can leave those logs in place without an automatic recovery journal.
Their bytes are retained; this action does not claim atomic crash recovery
across SQLite and the filesystem. That broader lifecycle work remains open.

Automation uses `--history-directory`, `--history-cleanup-preview` and
`--history-cleanup` with schema-1 JSON containing authoritative `session_id` and
`run_id` pairs. Execution additionally requires the exact preview
`snapshot_token` and `--yes`; `--json` returns the verified preview or receipt.

## Shared Application Session

`dev::app::session::AppSession` owns the session history lease, diagnostic scope,
artifact registration, per-attempt run identity, tool bindings, result/summary
recording and archive lifecycle. The launcher adapts CLI inputs to a typed `RunContext`
and delegates history execution to this shared layer; worker startup, capture,
drain and process-exit handling remain in `dev::app::worker`.

Context persistence and the attempt output cursor are established before work.
Context failure prevents worker execution. A terminal history-write failure is
reported without replacing an existing processing error or inventing counts.
Input scopes share the same lease and run identity; distinct attempts and
independent sessions retain their own identities. This is session-level
orchestration, not a complete persistent per-file task or delivery manifest.

## Fast IMG Processing Identity

New Fast IMG JXL checkpoints bind a schema-2 typed `processing_contract` before
the first write, recording the continuous effort domain. AVIF retains schema 1.
It contains route-specific effective JPEG E/search/archive/expert
or AVIF Q/Speed/search/metadata/expert settings, plus tool and recovery
permissions. Inactive manual E during full JPEG comparison and inactive Q during
automatic AVIF search are normalized to their actual execution semantics;
unrelated standard IMG, video, cache and interface settings are excluded.

Saved and requested contracts must agree before tool preparation, and again
under the output lock before the recovery choice, recursive inventory or output
preparation. `MFB_RESUME_CONFIG_CHANGED` reports a mismatch;
`MFB_RESUME_CONFIG_UNKNOWN` reports missing historical intent. Neither assigns
today's settings to old results or overwrites their recovery evidence. Restore
the recorded settings to continue, or explicitly start an isolated new task.
Legacy inspection without this intent does not migrate the marker as a side
effect. Unknown contract schemas, fields, strategies and invalid values fail
closed on read and write.

Startup admission is separate from tool health. A missing or changed saved
processing contract emits `MFB_IMG_ADMISSION_BLOCKED`, not a damaged-tool
snapshot receipt. The native interface explains that processing did not start
and preserves the old task; it offers an explicit independent new attempt or
cancellation, rather than offering an unsupported continuation. A new attempt
processes only sources that still exist, without crediting or reusing old
outputs. Missing historical Photos evidence remains unknown and may imply
duplicate-import risk if Photos delivery is selected. Migration, state-read and
other admission errors do not authorize automatic fresh execution.

This contract complements the existing source, tool-runtime, metadata-version
and Photos-target checks. It does not establish complete sidecar/filesystem
identity or a complete persistent per-file plan. Failed-only child attempts add
their own admission evidence, as described below.

## Fast IMG JPEG Encoder History

On macOS and Linux an identified Fast IMG worker's full JPEG effort search
syncs a reservation to its private scratch directory before its first encoder
call. It binds the directory's filesystem identity, the attempt identity, and
the source content hash. Normal temporary cleanup removes it with the search
directory. If interrupted, `verify --fast-img-jpeg-scratch SCRATCH_DIRECTORY`
checks the exact private directory and observes the number and logical bytes of
candidate files. Candidate content stays unverified, and the observation
grants no deletion authority.

Opening a saved task’s cleanup details also measures directories beside its output
whose names match the publication stage convention and have no matching adjacent
reservation for this task. The read-only measurement skips the source, output,
links and unrelated siblings. It reports regular-file entries and logical bytes
without collecting names. The parent and its matching trees share a budget of
4,096 entries. An unreadable or changing tree, volume boundary or exhausted budget
leaves that measurement unknown. If the output has already been removed, its saved
checkpoint can still identify which parent to inspect. A missing checkpoint leaves
the adjacent measurement unknown. Other tasks can own these files.

Use `verify --fast-img-jpeg-scratch-list` to find reservations without
supplying their paths. It checks up to 4,096 direct names under the formal
temporary directory and validates up to 128 matching names with the same
ownership check as the exact query. The two limit flags identify partial
observations. Counts cover examined entries, and observed logical bytes cover
only validated reservations. Unknown entries are counted without printing their
names. Settings shows the protected JPEG reservation count and its measured
candidate bytes, as well as the counts of unverified reservations and other
unclassified entries. Their unmeasured sizes remain unknown. This inventory
does not verify candidates, decide whether a task is
active, or authorize deletion.
The same listing counts direct entries that match the publication stage name.
`publication_directories` counts observed directories. `publication_other_entries`
includes links, regular files and unknown entry types. These counts are subsets
of `excluded_entries` and disclose no names. Settings shows the observed counts
when refreshing the database and cache page, identifies partial scans and keeps
a missing count unknown. The scope is the selected state's global temporary root.
The additive `publication_contents` reports regular-file entries and their
logical bytes across fully measured same-volume stages. Up to 128 observed
stage roots share a 4,096-entry recursive budget and depth limit of 32.
The scan checks directory identities, reads file metadata, and skips links.
Hard-linked files count per entry. Incomplete roots contribute no bytes.
If entries in the global temporary root change during measurement, the completed
stage subtotal is partial. Replacing that root invalidates the subtotal.
The state is `complete`, `partial` for a verified subtotal, or `unmeasured`
with null counts. Older reports keep their directory count and show size as
unmeasured.

For a saved IMG task, the native local reuse preview also checks pending
publication records that place a candidate beside the output on its volume.
It checks the recorded directory chain and file identity and reports current
file lengths, absent candidates and unresolved observations. It reads no
sibling directory listing or candidate content. These logical bytes do not
establish that a candidate can be published or removed. Continue separately
checks the recorded hash and identity before carrying out either operation.

New Fast IMG JPEG-to-JXL encodes record the winning `cjxl` command when the
published output is committed to the task checkpoint. The receipt records the
winning effort, including its actual arguments, executable BLAKE3 and process
exit status. The receipt
binds the source and published output paths and full hashes, processing
contract, and the available launcher attempt identifiers. It records neither
the full environment nor the invocation of any unobserved encoder.

Core SQLite v10 adds the receipt table without assigning provenance to older
outputs. Receipts stay available across retries as protected task history.
When an existing reconstructible JXL is replaced by a smaller winner, its
receipt uses schema 2. It stores the admitted JXL hash, the hash of the exact
reconstructed JPEG consumed by the recorded encoder invocation, and the
verified candidate hash, which must equal the published output hash.
An unchanged existing JXL has no new winning encoder receipt.
If the receipt cannot commit, the matching outcome is not reported as
committed and the source and published file are retained. A retry must not
overwrite an unowned file.

`verify --fast-img-jpeg-execution WORKING_COPY --source-relative SOURCE_KEY`
reads historical receipts for one exact relative path. A result of `unknown`
means there is no matching encoder receipt. The query is limited to 64
receipts and returns an error rather than a partial history if the limit is
exceeded. Add `--after-receipt start` for the first bounded page. To continue,
pass its `next_cursor` as the value of `--after-receipt` with the same working
copy and source key. The version 2 report uses a null cursor at the end of
the history. Each page reads a new SQLite snapshot. A receipt committed
concurrently at or before the current cursor can be absent from that pass.
The query without this option continues to return version 1. This explicit
diagnostic can print filesystem paths and command arguments. Its receipts do
not provide current media integrity, Photos custody or deletion authorization.

## Fast IMG AVIF Encoder History

Core SQLite v11 stores a receipt for a published AVIF candidate actually
created by `avifenc`. The record uses the winning process arguments after
any allowed retry, the executable BLAKE3 observed before and after the
successful invocation, and its exit status and timeouts. It also binds the
processing contract, source, candidate and published output BLAKE3 hashes.
The published bytes must match the verified candidate. The checkpoint and
receipt commit together. If that write fails, the source and the published
file are retained, without treating the output as a committed conversion.

`verify --fast-img-avif-execution WORKING_COPY --source-relative SOURCE_KEY`
reads the recorded history for the exact path, at most 64 entries per page.
Use the returned `next_cursor` as `--after-receipt` to continue with the
same working copy and source key. Pass-through AVIF and older checkpoints
without a receipt have unknown encoder history. This read-only diagnostic can
include local paths, including scratch arguments. Its receipts do not establish
current integrity, Photos custody or deletion authority.

## Historical Fast IMG Source Evidence

`verify --fast-img-source-evidence WORKING_COPY --source-relative SOURCE_KEY`
reads one exact, case-sensitive source key in one committed Core SQLite
snapshot. It returns the task key and revision, admission or retry source
hashes, source disposition, exact Photos receipt when recorded, and primary or
original-format cleanup journal entries. `planned` means the unlink outcome is
unknown. `removed` means Core recorded a successful unlink. Both describe
historical evidence.

Starting with Core SQLite schema 18, `latest_final_jpeg_decode` identifies
the latest exact JPEG roundtrip saved with this source's pre-unlink intent.
It includes the source, published JXL and reconstructed JPEG hashes, the
successful decoder's executable, BLAKE3, arguments, timeouts and exit code,
and the invocation identity when supplied. A retry runs the decoder again and
saves its own observation before unlinking. `null` means there is no recorded
observation. The separate cleanup journal records the actual unlink outcome.
This diagnostic may contain local paths. Final verification always runs
against the current inputs.

Core SQLite schema 15 also binds observed primary encode, publish and
Gate 1 isolation outcomes to their committed task revision. The observation
records the actual run and invocation identity when supplied, plus the
observed stage and failure reason code when available. It shares the
transaction with the outcome and any winning encoder receipt. A change
made without new processing evidence clears the current attribution.
Older rows and unobserved transitions return unknown.

Starting with Core SQLite schema 16, Fast IMG records a verified candidate,
its native file identity and intended output path before publishing it. On
resume it checks the task contract, source, candidate and destination before
planning new encodes. This covers an interruption on either side of publication.
A pending record grants no Photos or source-cleanup authority. Outputs from
older runs without ownership evidence still use normal collision handling.

The JSON also reports source-bound submission references with a request
identity digest and backend. AppleScript uncertainty is reported when its
separate evidence exists. An absent coverage flag or receipt leaves the
corresponding evidence unknown. An exact source excluded by a saved admission
plan reports `not_admitted`. The query may expose local paths and identifiers,
and does not run an encoder, read source media, query Photos, or authorize
cleanup. Use the existing encoder history queries for the actual command.

## Photos Submission References

Checkpointed Fast IMG imports persist schema-1 `photos_submission_history`
before sending media. Each entry binds the source and output relative paths and
full BLAKE3 identities, encoded/original route, album and selected library. Native
entries also reference the exact journal path and complete request BLAKE3;
AppleScript entries retain a task-scoped request identity. XMP-enriched original
imports distinguish the original source bytes from the enriched delivery bytes.

Before reserving a new import group for a bound Photos library, Pemia measures
available space on that library's volume. The group must fit together with the
shared 1 GiB disk working-space allowance. A low-space result defers delivery
and keeps the original and checkpoint available for Continue. Previously
submitted requests still undergo reconciliation before a new import.

Both native import and prefetch, plus checkpointed AppleScript encoded/original
submission, persist before their actual send. AppleScript reserves requests in
the existing bounded groups, then consumes one matching in-memory permit per
initial send. An unused reservation may remain when a query fails, a prior asset
is recovered or the run stops. A retry needs a new persisted request reference.
A reservation write failure prevents the group's sends in either error mode and
does not advance the caller's in-memory checkpoint. The reference describes a
possible side effect, not a verified asset, a successful send or a commit.
Native journals and fresh UUID/original-resource verification
remain authoritative. Submission records never grant deletion permission or
increment media success counts.

Each checkpointed AppleScript media request records a durable hold for its
exact committed submission intent after preparation and before launching the
import process. A hold-write failure prevents launch. A crash after the hold
commits, a missing reply or an uncommitted verified receipt leaves the request
pending. The script can release the hold for an Automation denial or when
Photos is unreachable while preparing the destination, before issuing any media
import. Only a matching diagnostic from that single-item script qualifies.
In one transaction the store releases the hold and records which reservation
was refused. A failed-only retry can then issue a new request for that item;
historical reservations without this positive evidence still require reconciliation.
During an ordinary resume, an exact refused request in a complete history can also
be retried without searching for its filename in Photos. A possible submission
for the same source or output still requires reconciliation.
A process exit or an unavailable Photos response after import was attempted
leaves the hold in place. Continuing a held request requires fresh verification
of one matching Photos original before the request can advance. An unresolved
request blocks another send from either backend. Reserved siblings whose
launch was never armed continue through ordinary recovery. Older persisted
empty-reply holds retain the same recovery behavior.

New checkpoints record complete coverage of their own checkpointed media
submissions from creation; this is not a global Photos deduplication claim.
Missing historical coverage remains unknown; appending new requests to an old checkpoint does not
turn earlier unknown activity into an empty complete history. Invalid schemas,
paths, hashes, duplicate entries and conflicting request scopes are rejected.
Failure isolation and outcome resets retain these references after local outputs
are removed. They share the Core SQLite task transaction; no second status
database or per-file request sidecars are introduced. Grouping reserves bounded
initial AppleScript requests, and existing verified receipt persistence is
retained. SQL persists appended references and changed receipt rows rather than
rewriting the full collection as a JSON checkpoint. Complete DTO validation and
snapshot hashing still scan the logical state; this is not a measured throughput
claim.

Album preparation, AppleScript import and reconciliation resolve each component
within its parent. Intermediate components select folders and the last component
selects an album. This lets an album hold media from one level while a
same-named folder holds the descendants. Matches of the requested type must be
unique. If two siblings of that type share a name, rename the conflicting item
in Photos and continue the saved task. The AppleScript import resolves the
destinations in its request before submitting assets and imports using the
resolved Photos album references. The PhotoKit helper independently checks
the returned IDs against writable albums.

AppleScript reconciliation reports `MFB_NOT_FOUND` only after a successful query
returns no match. Query failures and ambiguous single-asset matches stop
reconciliation. Discovery is followed by original-resource identity
verification. Failed-only children consume saved references before any new
submission. A complete source/sidecar execution manifest and general recovery
of every interrupted stage remain separate work.

## Failed-source Child Attempts

Fast IMG distinguishes continuing an unfinished task (`--retry`), starting a new
isolated task (`--no-resume`), and retrying retained failures (`--retry-failed`).
Fresh runs select an available `_optimized` or numbered `_optimized_N` output.
Existing files, directories, symbolic links and saved reservations occupy their
paths. Continuing a saved task uses its recorded working copy, including a
numbered one.
The latter applies to a completed checkpoint with recorded failures and complete
source dispositions. It creates a child attempt without resetting the completed
parent's outcomes, gates or receipts. Successful parent media are outside the
child's work set, including when their sources and local outputs have already
been safely removed.

In the manual preview, **Check previously imported originals** is available for
completed Photos tasks with recorded originals. It looks up only their recorded
UUIDs and rereads the original bytes in the bound, currently open library. The
result reports the count when every original matches or shows that the group
could not be confirmed. The ordinary preview shows the historical receipt count
without opening Photos. On a fresh-start inspection, sources from both converted
and original-format deliveries are matched by current path and original byte
hash. A saved admission manifest, when present, must agree on route and hash.
Older checkpoints can use the source hashes attached to proven deliveries.
Unavailable source evidence leaves overlap unknown while preserving the
separate result for the library originals. A successful
check describes those saved receipts only. Current source completion, reusable
encodings and possible duplicate imports elsewhere in the library remain separate
quantities.

The immutable Core relation binds the exact parent snapshot, processing
contract, requested local/Photos delivery and admitted failed sources. Each
admission retains the parent's source hash separately from the newly observed
source hash and native identity, with explicit XMP/AAE presence or absence.
Changed source bytes are a new admission, not an assertion that old evidence
still matches. Unreadable, ambiguous or linked resources cannot be admitted by
guessing. Admission reports the affected files and reasons when a source or
companion cannot be read or uniquely associated. The selected set remains
unprocessed if admission is blocked. A new child is reserved only after the
entire selected failure set passes admission.
With an exact saved parent, an absent source directory and no existing child
can be diagnosed read-only. The diagnostic cannot start a child if the source
directory reappears during the check.

One parent snapshot reserves one stable child location. Before creating that
reservation, the processing entry holds the prospective output lease and refuses
any existing filesystem object at that location, including an empty directory.
Source input must name the recorded source directory or its sole failed file;
selecting one file from a multi-failure parent cannot silently widen the request.
New children use the current verified tool authority; resumed children retain
their own authority. Changed processing or delivery intent blocks reuse.
The default Photos library can bind to its actual selected identity once; it
cannot subsequently change or be cleared.

The child processes only its persisted admission list. Independent verification
uses that same source scope and still checks the entire child output directory;
unknown output files do not disappear from verification. Parent and sibling
outputs are not swept by the child's post-processing cleanup.

For a primary file with an admitted AAE adjustment, publication and resumed
publication use the saved relative path and BLAKE3. For both ordinary and
resumed copies, the publisher checks the staged bytes and rechecks the source
before committing the companion. Existing destination files must match the
observed source, and a conflicting destination stays in place. Before Photos submission
and again before source removal, both the source adjustment and its working
copy must match those saved bytes. Replacing both copies with identical new
bytes, or removing both, blocks delivery or removal at the next check. After a
verified media unlink, both AAE files remain under local custody.

A manifest-bound unfinished child can use finish-only recovery when its entire
recorded source root is explicitly observed as absent. Both `--retry-failed` and
`--retry` with the exact selected child take this path before source scanning,
source-directory locks and ordinary tool preparation. Without an explicit output,
ordinary continue accepts only one verified child for the exact saved source
root; multiple children require explicit selection. A missing single file needs
an explicit saved locator and is never assigned to a task by guessing its parent
directory. Recovery does not recreate the
source, encode candidates, submit media or delete media. A primary
`CleanupComplete` stage with original-format delivery still pending is not a
terminal task and cannot return a completed-child reference.

Finish-only recovery requires complete successful admission coverage and the
applicable historical Gate boundary. It rechecks the complete current artifact
bytes, exact recorded output inventory, companion custody and, for Photos, the
bound library's unique UUID mapping and full original-resource bytes. Missing
local output can be accounted for only by those same exact Photos artifact bytes;
pixel similarity is not a substitute. Missing AAE custody, unknown output items,
links, failed queries, changed identities and missing Gate evidence block finish.
Historical Gate records remain historical: missing sources do not authorize
inventing a new source comparison or a source-deletion receipt.

Core finalization accepts only the verifier's sealed result, compares the exact
pre-verification snapshot and revision in one transaction, and validates complete
readback before committing. Ordinary writers cannot fabricate, change or clear
the finish receipt. The stored receipt binds the original snapshot, manifest,
request and actual reverified artifact/Photos counts. It records source absence
as an observation, not proof of who removed the source or restoration of
pre-interruption directory metadata.

Before importing, reconciliation examines all ancestor submission histories and
the resumed child's own history. Missing historical coverage, uncertain native
commits, conflicting targets, missing identifiers, ambiguous candidates and
query/export errors prevent another send. Native recovery validates the full
original journal request and unique identifier mapping before projecting only
the child's selected sources. Fresh original-resource hashes and source/output/
companion checks are still required before recording a child receipt. A
successful filename lookup with no result cannot dismiss a possible prior send.
Diagnostic wording never determines whether a query error is safe to ignore.

The failed-retry store checks Photos receipts against the immutable child work
set on writes and cold reads. Converted receipts require the recorded output
hash and a Photos UUID. Original-format receipts must match the admitted source
hash and cannot coexist with a converted outcome for the same source. A
historical receipt carried during invalidation of an old output does not
establish current custody for its replacement.

When a recorded primary output is missing after a possible Photos submission,
continuation keeps the source and submission evidence. It checks the saved
outputs before creating the working copy, so a missing delivery directory
stays absent. Restoring the same verified output lets the task resume against
the saved Photos identity. If reading a source, output or managed original
is denied, the child retains its receipts. Once access returns, a failed final
gate resumes with fresh checks of the saved output and Photos original. The
empty-directory check applies when preparation has yet to begin.

Requesting the same completed child returns a historical reference through
`MFB_FAST_IMG_RETRY_REUSED`, confirmed by the launcher against this invocation
and durable Core relation. It performs no new media scan, encoding, Photos query,
import or media cleanup; newly processed, delivered and saved-byte counts are
zero. Missing old media directories are not recreated. This reference is not a
fresh gate or Photos custody proof. To retry a completed child's remaining
failures, the user must explicitly select that child as a new parent through
History or `--retry-failed-parent`; the ordinary action never automatically
creates grandchildren.

Fresh finish-only recovery instead emits `MFB_FAST_IMG_RETRY_FINALIZED`. Before
starting the worker, the launcher records the exact selected input, parent/child
relation and nonterminal child snapshot. It confirms the returned evidence
against that snapshot and the durable Core receipt before emitting
`MFB_FAST_IMG_RETRY_FINALIZED_CONFIRMED` and the corresponding History event.
Duplicate, mixed, stale or mismatched outcomes are rejected. GUI and History
distinguish this current reverification from historical reuse: newly processed,
delivered and saved-byte totals are zero, while actual reverified converted
artifacts and Photos originals are reported separately. An absent or unconfirmed
receipt cannot be promoted from log wording into success. Live confirmation also
requires the unique IMG worker's complete normal exit, not only a launch record
or the outer launcher's exit code. History requires both start and end output
boundaries for a confirmed recovery outcome.

The native recovery dialog offers only actions supported by the backend's
validated availability record. History links the current request with its parent
and child without presenting historical successes as new work. Debug windows
retain their read-only restrictions. These contracts do not establish real
Photos or iCloud acceptance, a complete execution manifest, or cross-filesystem/
SQLite crash atomicity.

New failed-only children bind every source to the primary conversion or
original-format Photos route during content-based admission. The complete work
set supplies the overall count, while the primary share alone supplies the
converted-output gates. Original-format delivery requires a Photos target.
Resume validates each saved route and the admitted source and companion bytes.
Older checkpoints without original-format route evidence cannot submit more
originals. Finish-only recovery still requires immutable source admissions
and exact verified delivery and cleanup evidence.

The original-format phase records individually confirmed pre-submission
preparation failures. It retains those inputs and their companions for an
explicit failed-only child. Uncertain or previously sent outcomes remain
pending until the existing Photos reconciliation establishes their status.
Verified originals still require fresh custody and journaled cleanup. A routed
child can settle only when every admitted source has an exact outcome.

## Canonical Fast IMG State

Fast IMG task headers, source outcomes, Photos request/entry references and
verified receipt records use the Core SQLite store. The current schema is 15. Large
per-file collections are normalized rows, not a second authoritative JSON blob.
One IMMEDIATE transaction publishes a logical snapshot; failed writes and commits
preserve the last committed snapshot. The writer validates the saved state first,
updates only changed rows, and verifies exact readback before commit. Identical
logical snapshots make no row changes. Submission history is append-only, and
missing historical coverage cannot be promoted to complete coverage.

SQLite opens the canonical directory of the selected database so macOS root
aliases such as `/var` work with `NOFOLLOW`. The configured root remains
identity-bound. Replacing the bound directory or database stops state access.

Canonical source/output paths bind the header, indexed task locator and complete
snapshot digest. The same output cannot silently become a different task or
strategy. Its reservation survives local directory cleanup, so a new task cannot
overwrite older recovery evidence merely because the output no longer exists.
Ordinary reads, discovery and dry-run do not create a database or migrate state.
Unknown schema, missing previously bound storage, identity changes, malformed
rows and hash drift are errors, not an empty history or permission to reset it.

Legacy JSON is handled only by the named `migrate_legacy_for_source` operation at
actual processing admission, before output discovery and tool preparation.
Read-only discovery can inspect bounded old-format locators solely to report
`MFB_STATE_MIGRATION_REQUIRED`; it does not consume JSON as recovery proof. A
known-format migration validates ownership and all marker fields, then commits
normalized state together with the original bytes, BLAKE3 and migration receipt.
Only verified committed state permits retirement of the unchanged legacy file.
Unknown, conflicting or changed legacy files remain protected. Interrupted
retirement is resumable from its receipt; old configuration or submission gaps
are never filled with current defaults.

Legacy discovery matches the selected source or output without requiring every
unrelated historical media tree to remain present. A normalized, unselected
locator with an ordinary absent ancestor remains untouched and supplies no
recovery evidence for this task. Existing aliases still undergo canonical
comparison; dangling links, changed ancestors, access errors and invalid records
remain errors. A matching legacy task still requires explicit migration.

Before retiring each legacy marker, a separate transaction saves the original
directory observations and their BLAKE3, then verifies committed readback before
creating a holding directory or moving/removing the marker. Recovery reuses
those original observations; it does not recapture post-interruption dates as
the baseline. Native directory/entry identity and unrelated entry changes remain
checked before restoring access/modification times. The restored directory is
synced before confirming retirement. Multiple markers in one parent retire
sequentially, with pending recorded recovery completed before a fresh baseline.
This retains the existing cleanup comparison: known removals can change directory
times. The snapshot cannot distinguish an unrelated timestamp-only directory edit
from those changes and does not establish exclusive access against other programs.

An older interrupted retirement with a missing origin or an existing holding
path, but no original directory snapshot, remains explicitly unresolved. An intact
origin without a holding path can acquire a baseline before this retirement;
that cannot establish directory dates before earlier versions' actions.
Historical completed rows keep their missing coverage; schema migration does
not invent past observations.
A reappeared retired origin is a conflict, not permission to apply old dates to
a new directory generation. These snapshots authorize neither media deletion
nor Photos delivery, and do not establish complete crash atomicity across the
rest of the processing pipeline.

Core schema migrations from CRC32 v1 and BLAKE3 v2 through v5 to v6 are transactional.
Known v2 through v5 databases remain inspectable read-only without pretending they already
have the newer tables, directory evidence or retry relations. Integrity inspection
verifies the versioned Fast IMG tables and migration backups in a consistent SQL snapshot. Durable
directory evidence is parsed, hashed and scope-checked without revisiting media
paths. It does not open media files or
confer Photos custody or deletion permission. Cache management counts these as
protected State and includes them in verified backups; cache pruning never
deletes them. Reported payload bytes cover actual stored headers, legacy marker
bytes, directory snapshots, retry admission/request payloads and cleanup evidence, not database pages, indexes or estimated
disk recovery.

The formal Rust Core root is fixed for the process; invalid or unavailable
configuration cannot redirect durable state to temporary storage. The store
selection follows startup environment loading: the bootstrap configuration
location is read before the resolved state root is bound, and cannot be used
to rebind an already active state session. Fresh roots select
`state/mfb_store.sqlite`. An existing root with a legacy Core database uses
`cache/mfb_store.sqlite` until its explicit location migration completes.
Core includes protected legacy checkpoint and processed-source records.
Failed-only child attempts provide the recovery contract above.

## Fast IMG Photos Working-Copy Recovery

For an ordinary completed Fast IMG Photos task whose source root was already
removed, explicitly continue or retry with the exact saved absolute source and
working-copy paths, the original strategy, and Photos delivery enabled. The
launcher uses the saved checkpoint and does not spawn an encoder or send a
Photos import. Independent verification freshly checks the complete Photos
custody proof and any surviving working-copy file. Previously missing copies
remain an absence observation. Files surviving the cleanup must match the
recorded path and bytes, and unowned entries are retained. The launcher
records independent verification before resuming cleanup and refuses if the
source reappears or the checkpoint changes.

In Processing History, open the eligible task's cleanup details and choose
Continue Working Copy Cleanup. Confirmation names the saved output and starts
the same verifier through a cleanup-only command. The command refuses an
ineligible saved task, including when the source reappears after confirmation.
Its result is separately bound to the run, source, output and checkpoint.
The main window and History require the matching cleanup receipt; completion
adds no processing or import counts.

## Fast IMG Primary Cleanup Journal

New ordinary Fast IMG tasks persist primary media and eligible XMP unlink
intents in the same SQLite store as their delivery checkpoint. The entries
bind exact relative paths, the observed filesystem identity and content of
each entry, and the verified source and output hashes. An intent for a media
file and its selected XMP commits as a pair before the media unlink. After each
successful unlink, the worker flushes the containing directory on Unix and
records that unlink separately. A write failure stops additional removals.

If a run stops between unlink and recording its outcome, a later run can
observe that the exact intended entry is absent, while its previous unlink
outcome stays unknown. A remaining XMP must match its own original intent
and the current delivered output. A new XMP, a replaced entry, or an output
that has changed since cleanup began cannot inherit the prior proof. Photos
delivery still runs fresh final Gate 2 verification. Pending cleanup takes
precedence over retrying unrelated retained failures in the same task.

The migration creates an empty journal. New failed-only attempts created
from a journaled parent also use the journal. The media and any XMP claims
must match the child's immutable admission exactly. When the entire source
root is absent, finish-only recovery requires the journal to cover every
converted source. The fresh finish proof and its compare-and-finalize
transaction bind the exact journal digest. Earlier tasks keep their recorded
recovery contract.

New Fast IMG tasks use a separate schema 7 cleanup journal for Tier-2 original
delivery. Before unlink the worker commits the exact source and optional XMP
claims against the bound Photos library, asset UUID, and complete resource
hashes. It records each successful unlink separately. A planned entry that
is absent after interruption retains an unknown unlink outcome. The worker
can finish a remaining XMP only if its original native identity, complete
bytes, and fresh Photos custody still match. Failed-only recovery checks the
original admission and binds the Tier-2 journal digest to any missing-root
finalization receipt.

Independent delivery verification checks the exact saved journal and confirms
the originals and their recorded XMP companions are still absent after fresh
Photos custody verification. The launcher repeats this check before output
cleanup. A reappearing entry or an incomplete journal blocks that cleanup.

Older tasks retain XMP when the media is already absent. An XMP selected for
more than one source blocks cleanup before any unlink. The worker commits
Tier-2 completion before pruning the selected source directory. Eligible
subdirectories can be pruned earlier. A completed journaled local delivery
can explicitly retry pruning its source directory after rechecking its outputs.
An ordinary original-only task may resume with an empty primary inventory
when its saved and current primary counts and records agree. A checkpoint
that expects primary files still needs their BLAKE3 records.

## Temporary Files and Delivery Working Copies

Ghost Mode directs general temporary files to the MFB temporary directory.
New Fast IMG Photos tasks and new Photos failure retries place their working
copies in `fast-img-photos` under the selected persistent MFB state root.
The outer directory is owner-only on Unix. It stays outside the input tree
and keeps recovery data available across restarts. Preview selects the same
path without creating it. The launcher checks space on the selected output
filesystem. Existing tasks and reserved retries keep the exact checkpoint
location, which can be adjacent to the input.
Fast IMG Photos admission refuses runtime directories that would write inside
the source or directly into its parent, including state subdirectories,
configured log storage and the pause acknowledgment directory.
The guard rejects links in the runtime toolchain and its source index.
Fast IMG legacy state migration applies the same guard before creating state
or acquiring the production lease, including when a bootstrap configuration
selects the state root.

Fast IMG records the native identity of the private publication directory and
each directory it creates for a nested output. On abandonment it removes only
those directories, leaf first, while they are empty and match their observed
identities. A nonempty directory is retained and logged separately from the
media delivery result. Once the journal is durable, replay checks the recorded
directory identities and the full candidate digest before publishing. Older
intents only prove ownership of the stage root and the named candidate.
Unrecorded files and directories remain available for inspection.

A delivery can stage a short-lived `.mfb-delivery-*` file beside its final
output for atomic publication, so new Photos tasks stage it inside the private
working copy. Local Fast IMG still uses the adjacent output directory and
mirrors the source tree. Creating or removing that output changes the shared
parent's directory metadata. Photos delivery copies
directory metadata only onto existing ancestors of recorded deliveries in
its working copy. Verified cleanup can remove original entries and restore
timestamps on surviving source directories when observed changes match that
cleanup. Read-only inspection creates neither output nor media recovery state.
AVIF probes and pre-publication normalization use private scratch and leave
unneeded output subdirectories uncreated. In standard adjacent mode the worker
sets a media file’s dates when it publishes that file. Non-media copies verify
their own bytes and filesystem metadata. At the end, the launcher restores
scan-time dates on existing output directories that mirror selected media or
verified copies. It does not infer a timestamp source for an old output from
a matching basename. The standalone timestamp restoration tool remains available.

## Standard Worker Preflight Admission

The native routing inspector shows per-file details when a complete snapshot
fits within 2,000 rows and 1 MiB. Larger reports show totals from the full
scan, including media excluded by the current selection. The overview retains
the total bytes of conditional non-media copies and the largest identified
reversible JPEG verification copy. These estimates use the complete inventory
before the inspector drops file details. Copy-size overflow is reported as
unknown. Select a single file
or a smaller directory to see individual routing decisions. The standard
`--plan-json` output still contains the full inventory.
On systems with special filesystem entries such as sockets and named pipes,
the inspector reports their excluded count separately from ordinary files.
The scan reads their file type and leaves them out of processing.

WebP routing reads top-level RIFF chunk headers through the declared container end.
It skips compressed pixels and metadata by length, so embedded text cannot turn a
static image into a video. Incomplete or conflicting declarations require review.
Large metadata chunks do not hide later animation frames. The shared directory
cache drops earlier routing decisions on its next lookup. Encoding and delivery
still require their own decode and fidelity checks.

Standard IMG and VID retain a selected symbolic-link media file and record
its rejection before starting its worker. A file reached through a directory
alias still undergoes ordinary source identity and content checks. VID reads
the format and its PNG or WebP routing evidence from the same open file.
The directory VID worker rechecks each queued input against its discovery identity
at inspection and before encoding, including runs with resume disabled. Workers use
the original relative directory to place deliveries under the selected output.
They reject paths outside the input root and links within the output layout.
Before adjacent writes or source removal, the resolved source must be within
the input root. A worker that reports a conversion for a directory task must produce the expected
output directory. If it is missing, the launcher records a failed batch and
withholds its size comparison. A directory with only retained items can
complete without an output or size comparison.

Standard directory verification requires separate input and output trees. It
checks the selected output and its traversed directories again before reporting
a result. A link in place of the output root or a source alias into that tree
makes verification unavailable. The verifier creates its report after checking
the media. An explicit report path must be unused. Separately generated reports
in the same second have independent filenames.

Standard read-only preflight reports whether XMP sidecars passed its bounded
XML syntax check, were rejected, or could not be checked. The preview checks
attribute syntax, predefined entity references, comments and text placement
in addition to the shared structure check. Archive admission keeps its
existing structure checks. The added XML reads are limited to 128 attempts and
8 MiB per selected input. Filename matches remain candidates for association.
The XML result does not attest to RDF semantics or ownership by a media file.
For unique candidates with checked XML, preflight compares any single current
`xmpMM:DocumentID` reported by ExifTool in both files. Schema 13 reports whether
the tag text agrees. Missing or duplicate IDs, named RDF subjects, diagnostics
and changed inputs leave the filename candidate unverified. The preview omits
the actual IDs and shares a single budget of eight pairs and two seconds with
Live Photo, which is inspected first. This evidence grants no merge, import or
cleanup authority.

Standard launcher runs submit one selected media file per IMG/VID invocation in
both record-and-continue and fail-fast modes. They do not send the source
directory to a worker for a second recursive media scan. Files added after the
inventory are therefore outside those invocations. An empty selected inventory
does not fall back to an unplanned directory run.

During this scan the native progress indicator counts fully scanned selections
and files already classified, including files excluded by the selected filter.
A selection can contain any number of files. The session log records the start,
the number completed and whether the scan finished. An interrupted scan retains
the count reached before the failure.

The standard launcher checks pause and cancellation before starting adjacent
post-processing and after the final verification. Handoff copying, non-media
sync and directory timestamp restoration acknowledge pause at transaction
boundaries within the active launcher lease.
If the run stops after media workers have finished, their counts and any
completed verification remain recorded with the cancelled outcome. A failed-only
Fast IMG recovery that runs before the normal media scan also persists usable
worker counts on cancellation or a missing durable retry receipt. Delivery
confirmation still requires the independent retry receipt.

The independent verifier observes the same pause and cancellation request as the
launcher. It checks between media items, between fresh Photos custody checks,
during diagnostic log scans, and before publishing the report. An in-flight
external query or single file read can finish before the next check. A stopped
check does not emit a successful verification receipt or authorize working-copy
cleanup. Standard verification requires both real directories to remain
available. A missing directory makes the check unavailable even when there are
zero observed files. The Fast IMG delivery verifier retains its separate rules
for checkpointed cleanup, including legitimately removed source directories.

Standard verification and the adjacent handoff review read the same route
records. Audit records preserve exact paths with spaces, line breaks, quotes or
Unicode. Non-route messages and absolute or parent-traversal paths do not
contribute a routed file.

The launcher passes the original source observation as a bounded, versioned
internal `--planned-source` claim. Before configuration, ghost-mode, logging or
database initialization, each worker checks the actual input path, resolved
target, native file identity and complete BLAKE3. A changed, missing, retargeted
or unreadable source refuses that invocation. A claim on a directory or a command
other than standard `run` is rejected. The claim is invocation evidence, not a
persistent preference or an authorization to convert, import or delete media.

This adds a full source read at worker admission, in addition to discovery and
the launcher's pre-spawn check. No intermediate media or manifest file is written
for transport. Standard IMG and VID carry the adjacent XMP and AAE observations.
Directory runs use the original inventory, including media excluded by the
chosen filter when checking whether a sidecar has multiple candidates.
Single-file runs inspect both kinds in one directory read.
The launcher checks the selected paths before spawn.
Each worker then rechecks the selection and, when present, its complete
content. Absence and ambiguity are explicitly represented. Fail-fast still stops
subsequent invocations after failure, but
uses the same per-file launch boundary as record mode; it no longer obtains
directory-worker batching throughput. No general throughput improvement is claimed.

Inputs can still change after admission. Conversion, associated metadata,
final-artifact and deletion checks remain required.

When the standard routing inspector previews a single selected media file,
schema 18 reports adjacent XMP and Apple AAE candidates separately. AAE matches
the media stem in the same directory. A compound name such as `photo.jpg.AAE`
does not match `photo.jpg`. An ambiguous or unreadable XMP can coexist with an
observable AAE. Schema 19 shows directory AAE candidates in the details of both
the adjustment file and the matching media. The inventory counts the adjustment
file once and preserves its existing copy action. These filename observations
grant no ownership or cleanup authority.

When the copy list contains a leaf link, schema 20 identifies whether each
selection is a file or directory and marks the link for retention. Standard
directory selection skips dot-prefixed descendants, including hidden directories.
The adjacent-output copy pass consumes the original scan list. Filtered media,
XMP routed separately, and files added after the scan are outside this pass.
The final directory verifier checks the approved target of a retained input
link to distinguish non-media from selected media. A selected media link
cannot supply a verified media pair. A changed or unreadable link makes the
result unavailable.
An existing destination must match the observed contents and filesystem metadata
before it counts as an existing copy. A conflicting file is preserved and reported.

For Apate-style wrappers the input check compares evidence from the outer
container and a bounded tail read. A matching file is retained for review.
The adjacent-output copy step applies the check to non-media files as well.
A familiar extension, a valid-looking cover or a plausible footer length alone
does not establish that content was wrapped. An unrecognized payload or cover
can remain unidentified.

### Fast IMG Launcher Input Scope

For a new Fast IMG run, the launcher and worker use the same regular-file
enumerator. A fixed-size claim binds the canonical selection, recursive scope,
relative path bytes, file metadata and the identity of the source root and
each traversed directory. On Unix, directory identity is its device and inode.
Other platforms use the available directory modification timestamp. After
walking, the enumerator rechecks directory observations from descendants to
the root. The worker compares its observation under the source lock before
probing formats or creating output. A late file or changed file or directory
identity at that boundary refuses the run and preserves sources. The worker
also rechecks the observed directories after its format and admission scan and
before output preparation. This uses one metadata check per observed directory,
without enumerating files again. The claim is ephemeral and both components use
the same version. Full discovery on resume uses the same directory recheck.
Failed-only retry continues through saved-state admission.

`drag_and_drop_processor --plan-json --mode fast-img -- INPUT` previews
the saved Fast IMG task, occupied output locations and the output for a fresh
attempt. Add `--strategy avif`, `--shortest-path`, `--retry`, `--no-resume` or
`--retry-failed` as appropriate. A failed-only preview can be bound to an
explicit `--retry-failed-parent`. The preview reads checkpoint and path state
without a media worker, Photos query or execution session. SQLite can update its
shared-memory reader coordination file during this read. Saved failure counts
describe the previous attempt. Verified completion, reusable items and possible
Photos duplicates stay unknown until their respective evidence is checked.
For an unreserved failed-only retry, the manual preview can check the current
failed source set and its XMP/AAE companions using the same admission rules
as execution. It reports the count actually checked and the number blocked.
One blocked input prevents starting the group. Inspection creates no child
task and the worker repeats admission when the retry starts.
For an unfinished failed-only child, the same action instead checks the source
and companion identities saved when the child was created. It shows matching
inputs, blocked inputs and absent sources with an existing delivery record as
separate counts. Delivery and output reuse require their own verification.
In the native app, open the saved-task review and choose the local reuse preview.
It checks the selected unfinished task, including an existing failed-only child,
against its own saved inputs, output directory and processing settings. For an unfinished
encoding task it reports the number of recorded local outputs that can be
reused, require a metadata refresh, or need encoding again. A changed source or
companion can block the preview. The preview leaves the outputs and checkpoint
in place. Photos custody and source deletion are checked during execution.
If the selected checkpoint disappears, explicit Continue stops before scanning
or encoding. Starting from scratch requires selecting a new task.
When there is a proposed output, the version 2 plan can include a storage
snapshot for that exact path. It uses the same filesystem location as the
launch capacity check and reports unknown when it cannot read the available
bytes. The snapshot neither reserves space nor estimates this task's demand.
If only the private Photos working folder is unavailable, the version 2 plan
can still propose a saved output with `fresh_output` set to null and a
`fresh_unavailable_reason`. The App can offer the saved action while showing
why it cannot start fresh. An explicit fresh request and an unreserved retry
still require the private folder to be usable.
New ordinary tasks record their requested delivery with initial admission,
before encoding starts. An incomplete historical task without a recorded
delivery requires a fresh start for local cleanup, unless a verified Gate 1
unlink journal proves that local cleanup already began. Completed local tasks
can still append a Photos import. Failed-only retries retain the exact delivery
intent recorded in their immutable manifest.

The preview and worker check the requested library, album naming and folder
structure against the ordinary checkpoint. A saved Photos task cannot switch
to local cleanup during a resume. When no library is explicitly selected,
execution uses the saved library and independently verifies Photos custody.
For an incompatible or unproven target, the version 2 plan sets
`previous.delivery_conflict` and offers a fresh start if its destination is
available. An explicit request to continue is refused. Unreadable evidence
stops the preview.
The native confirmation passes the chosen output back to the launcher as an
assertion. A changed destination requires a new preview, and the worker still
checks current input, tool, configuration and delivery evidence before reuse.
If old checkpoint records require migration, the preview reports this without
reading them as current execution proof. The native run flow can ask to update
those records, then repeats the preview. The state-only launcher command
`--migrate-fast-img-state --mode fast-img -- INPUT` updates the saved records
under the normal locks without starting a media worker.

On macOS, the Spotlight content creation date uses the source Spotlight date
when available. The EXIF fallback uses `DateTimeOriginal` with the explicit
`OffsetTimeOriginal` from the same source file. If the EXIF offset is absent,
the filesystem creation time supplies the fallback. Debug diagnostics identify
which source supplied the value. The copied date alone does not establish a
capture time or a date in the Photos library.

On macOS, Fast IMG JXL publication reads the source's Finder Date Added and
restores it on the final working-copy entry. APFS can assign a new date when
the publisher links a verified candidate into the output directory. The
publisher checks the final file's identity and reads back the date before
recording success, including during interrupted-publication recovery. An unset
source date supplies no value to copy. Photos maintains its own asset import
date separately from capture time and from the filesystem dates on managed
originals.

The extra launcher traversal reads filesystem metadata only. The worker still
performs its full content checks and independent delivery gates. The scope claim
records the attempted handoff in invocation history. It carries no per-file
media hash, execution policy, or cleanup receipt.

## Background Native Validation

### Main and debug windows

Ordinary macOS launches expose one main window. A repeated ordinary launch
returns to that window; there is no debug-window menu item or normal shortcut.
If macOS delivers an ordinary reopen to a debug instance, it routes the request
back to the normal window role instead of presenting the debug window.
Development tools may explicitly start a separate native debug instance with
`open -n "/path/to/Pemia.app" --args --debug-window`.
There can be one normal main window and one debug main window;
Settings, History and other child panels do not consume another main-window
slot. Starting the same role again brings its existing window forward. Role
leases are kernel locks in the real user's state directory, independent of
`MFB_HOME_ROOT`; exiting or crashing releases them without deleting lock files.

The debug window is labelled explicitly and uses separate MFB preferences and
a private temporary state/log directory. It supports interface inspection,
log viewing and read-only standard and Fast IMG preflights. Its process
and terminal entrypoints reject media processing and Photos import, and it
cannot remove history or run cache cleanup/backups. Configuration can still be
inspected from existing sources; debug preferences do not rewrite those files.
History browsing may read the existing production records; debug will not run
the writable access-file repair path. Explicit log export may save a new local
diagnostic artifact without changing the source records.
The normal app's bundle identifier is unchanged.

On Unix, real launcher/IMG/VID processing and the packaged verification,
collection, XMP merge and Photos import tools acquire one per-user production
task lease. Internal workers and managed tool subprocesses inherit the same
lease, so a GUI or parent exit does not release it while those children are
still working. An independent task is rejected before processing; read-only
preflight and configuration queries remain available. Existing per-directory
locks continue to protect their narrower operations. The LaunchServices
PhotoKit helper holds its own shared native-writer lock; new production tasks
check this lock as well, including after the parent exits during an import.
Non-Unix CLI
behavior is unchanged by this native-window feature.

`--self-test`, including the check invoked during GUI compilation, runs with
application activation prohibited and never brings its windows forward. Build
validation uses a temporary `LSBackgroundOnly` bundle with a separate identity,
the freshly compiled host and links to the real resources, so LaunchServices
does not first register it as a regular application. The production bundle's
metadata and final signing flow stay unchanged. It
still creates the real AppKit controls and exercises localized content, layout,
decision handling and close/reopen state. Alerts are laid out without modal or
sheet presentation; lifecycle notifications detect presentation during the run,
in addition to the final visible-window and active-application checks.
Foreground visibility, focus and actual user interaction remain explicit native
UI fixture/manual checks, not claims made by this background validation.

An optional external developer observer lives at
`crates/dev/native-qa/BackgroundBuildObserver.swift`. It is not part of normal
build or app startup. Compile it with the installed macOS Swift compiler and
run its deterministic lifecycle regressions before observing a build:

```sh
qa_root="$(mktemp -d)"
xcrun swiftc -swift-version 6 -strict-concurrency=complete -warnings-as-errors \
  crates/dev/native-qa/BackgroundBuildObserver.swift -o "$qa_root/observer"
"$qa_root/observer" --self-test
"$qa_root/observer" "$qa_root/report" /usr/bin/env \
  cargo run --locked --release -p dev --bin smart_build -- --gui
```

The command must actually run the private native self-test; a skipped GUI build
does not establish observation coverage. Reports must use a new directory.
Application equality binds samples to one lifecycle rather than treating a lost
PID as a new process. A previously observed application's confirmed termination
retains its valid identity and adds a terminal sample. The observer accepts
AppKit termination notifications and stops reading that lifecycle's process
properties or attributing later windows to its old PID after confirmed exit.
Polling also checks termination before reading those properties. Never-observed children,
unavailable window capture, conflicting identity and a child still running at
command completion cannot pass. Activation, visible windows and non-prohibited
policy observations remain failures after termination. The original native
presentation guard remains authoritative for activity between external samples.

Smart Build's `--gui` asks Cargo to check all bundled Rust tools in one
incremental build, including the cache tool and launcher. Cargo can reuse
current outputs. An output timestamp can be newer than a source edit that
occurred during linking, so timestamps alone cannot select the Rust targets
for App publication. Before signing and publishing, Smart Build also checks
for further source changes. On macOS it also compares the built and signed
Rust tools' Mach-O UUIDs. A Rust-only update reuses the native host and
refreshes the signed App resources.

The native host's completion record binds the Swift sources, bundle
resources, localizations and application version used for its build. An
older completion record triggers one native rebuild. Smart Build checks the
inputs after the background self-test and compares the staged record again
before publishing the GUI.

## IMG Tool Runtime Lifetime

External tool pinning is off by default. Standard IMG, Fast IMG and Restore
JPEG use the configured or installed executables with their normal tool
availability and media checks. This mode does not create or verify private tool
copies, and a Homebrew or system update can change the tools available to a run.

Enable **Settings → Performance → Pin and verify external tools**, set
`execution.external_tool_snapshot` to `true`, or pass
`--external-tool-snapshot=true` to IMG or the launcher to opt in.
`--external-tool-snapshot=false` overrides a saved opt-in. On macOS, pinning
captures the required executable and dependency files before media inventory or
output preparation. Standard IMG includes FFmpeg, and Fast IMG AVIF captures
its AVIF tools instead of JXL tools. Private snapshots are recovery state.
A fresh task can select newly installed tools.

`MFB_TOOL_SNAPSHOT=` is a flushed schema-1 control event with `pipeline: "img"`,
`state` (`preparing`, `ready`, `blocked`), `boundary`, exact `tool_names`, optional
`identity` and `manifest_path`, and a bounded cause/message. Only the listed
snapshot tools are independent of their original installation. Ancillary media
executables are bound to selected absolute paths and observed when used;
ImageMagick delegates/plugins, external configuration and operating-system
libraries are not claimed to be frozen. Non-macOS currently reports
`live-observed`; it does not claim an independent dependency snapshot.

The launcher keeps the first verified snapshot authority for each pipeline in
the current batch and supplies it to later workers through their individual
environments. Starting another batch resets that in-memory binding. It does not
change the parent process environment or let one pipeline replace another's
tool selection. Matching tool selections and content reuse the verified runtime directory;
tools and dependency files are not copied for every media file. Source and
private-member hashes, original selection paths and the protected OS boundary
are retained in the manifest. Explicit `DYLD_*` loader overrides are rejected
rather than silently discarded or presented as a closed runtime.

The IMG binding scope is the shared media-tool name list. Operating-system
resource/control helpers such as `sysctl` keep their existing resolution policy
and cannot poison the media runtime merely because they are outside that list.
Asking whether an optional media tool exists does not count as executing it;
missing optional capabilities return unavailable without a shared-failure latch.
Actual execution still cannot substitute an unbound PATH encoder or verifier.

Fast IMG markers and standard IMG checkpoints record whether the task used
unpinned tools or a private manifest and identity. Resume uses the saved mode.
If the setting changed, restore the original setting to resume, or start a new
task to use the current setting. Pinned resume checks the original private
material and refuses a conflicting manifest or explicit tool override. A complete
private snapshot survives upgrades or removal of the original installation.
Historical completed-file proofs without recorded tool authority require fresh
verification. Non-macOS has no persisted snapshot authority for pinned resume.

Standard IMG and VID directory workers check each saved delivery when they reach
its source. They compare the effective processing settings, source and adjacent
XMP/AAE observations, the complete bytes of the actual output, and any required
AAE copy. A verified match counts as a skip with zero new converted bytes.
A missing output is eligible for processing again. If an existing recorded file
has changed, the worker reports a conflict and preserves it. Source-only records
from older versions cannot establish a delivery match.

An interrupted directory run keeps its progress through output verification,
passthrough copying and directory metadata finalization. To resume with saved
deliveries, use their original processing settings. These local records apply
to standard directory workers. Photos import and source deletion have their
own verification requirements.

With pinning enabled, IMG checks private snapshot hashes before each encoding
wave and critical delivery or deletion boundary. Executable filesystem identity is an additional
early change detector, not content proof. After a failed operation, full private
snapshot hashes and bounded executable probes distinguish shared tool failure
from media failure. Shared failure stops
further admission; independently verified results from the current wave are
persisted, while its unresolved items and later inputs remain pending rather
than becoming fabricated media failures. The control event does not increment
media failure counts. A missing bound selection cannot fall through to a newer
bare PATH tool. These checks preserve the existing E1–E11 comparisons and all
final verification/deletion requirements; no speed improvement is claimed.

A slow or unconfirmed version/help probe is not evidence of a damaged tool or
media file. The shared probe uses the existing tool readiness budget with a
diagnostic soft deadline. An unresolved response retains pending work for retry
and reports `tool_probe_unconfirmed`; it does not poison the stored tool
identity. Actual missing/changed materials and explicit failed probes remain
distinct, recorded errors. Probe output is bounded and child processes remain
managed for cancellation and cleanup.

The GUI shows a compact, localized tool status independently from media counts.
Shared faults retain their stated cause even if a later worker emits another
ready event. The in-app tools guide explains fixed copies, upgrades, resume and
the external configuration/platform boundaries; detailed diagnostics remain in
the worker output and history. `--tool-runtime-ui-fixture` renders synthetic
tool status without launching processors or querying a real Photos library.

## Metadata Diagnostics and History Overview

A successful metadata audit emits one structured INFO event, rendered once by
each diagnostic sink. Its source, destination, policy or XMP context, category
and audit call site remain available; the terminal uses the same event for its
human-readable message. This does not reduce metadata checks or remove captured
external-tool evidence. Existing logs and history records are not rewritten.

JPEG encoder failures retain the operating system's actual termination status,
including a signal number and native core-dump indication where available.
A signal alone does not identify its cause; it must not be labelled as an OOM,
signature failure or corrupt input without further evidence.

The ordinary History storage overview does not scan captured-output rows or
their content-byte totals. Schema-2 `output_rows` and `output_bytes` are null
when these details were not scanned, rather than fabricated as zero. The GUI
labels this as an overview choice, independently from missing-schema support or
a failed read. `--history-stats --check-integrity` still scans the records and
returns exact output totals alongside its read-only structural checks. Those
checks do not establish media, event-JSON or Photos correctness.

The independent verifier reads selected diagnostic logs line by line. When a
source has been removed, its nearest surviving directory must still resolve
inside the selected input for the record to appear. Selecting a missing log
returns an error. A conversion row uses its terminal status marker, and distinct
outcomes from the same file or different logs remain visible in the report.
These historical observations do not grant delivery or cleanup permission.

Standard directory verification requires readable selected routing evidence.
Malformed JSON session records or conflicting routes for the same relative path
make verification unavailable. Identical repeated routes and legacy plain route records are supported.
A case-folded or whitespace-trimmed filename alone cannot establish the output
mapping. Count matching requires the same relative stem. Linked media candidates
and files that disappear before size measurement cannot supply a clean inventory.

## Large-batch Local Verification and Recovery

Fast IMG saves successful per-file Gate 1 checks in the dedicated rebuildable
SQLite cache.
Recovery rehashes the complete source, output and adjacent XMP contents before
reusing embedded-metadata, orientation/reconstruction or decode evidence.
The proof also binds the exact task, explicit output mapping, processing
contract, metadata policy, fixed tool snapshot, check schema and actual worker
executable hash. A different worker build, changed content or changed authority
requires fresh verification. Tasks without complete authority run all checks
again; historical progress is never guessed into a new proof.

Count, nonzero size, current source/output BLAKE3 and filesystem metadata remain
fresh checks. Failures, cancelled probes, changed inputs and failed commits do
not create successful receipts. A receipt is committed after its individual
check, so interruption leaves earlier completed work reusable. Logs distinguish
reused, fresh and invalidated checks. Gate 2/3 Photos custody, current library
state and final source-deletion requirements still need their existing evidence.

Local Photos custody queries, including the final source-deletion recheck, use
`photos.verification_batch_size` instead of placing all pending UUIDs into one
captured JSON response. Each response must parse completely and contain only
its requested UUIDs without duplicates. A failed or oversized response remains
an error; truncated output is never treated as delivery evidence.

Fast IMG's final and resumed primary Photos checks bind each saved relative
output, UUID, and output BLAKE3 before querying the library. The current
original must still match the full BLAKE3 recorded for the Photos copy, or the
output hash for an exact-copy receipt. A later pixel-equivalence check cannot
replace that receipt. A mismatch blocks final cleanup and preserves the source.

`gate1_verified_file` and `path_tree` are stored in `cache/mfb_cache.sqlite`
under the selected MFB root. Its role and schema allow only these two
rebuildable namespaces. The first use starts with empty cache data. Previous
cache rows in the Core database stay there for compatibility and are reported
separately once the dedicated cache exists or the Core database is relocated.
Core backups use the current resolved database path. A backup of the split
layout excludes inactive legacy cache rows from the staged copy, so stale
cache hashes cannot block recovery of formal records.

A standalone Core backup created with `cache_cleaner --local-backup PATH
--json` includes the published snapshot's `snapshot_blake3`. Settings also shows
the complete, selectable digest after a successful backup. Keep that value
with the backup. To check it later, run `cache_cleaner --check-core-backup
PATH --expected-backup-blake3 DIGEST --json`. The command checks the exact
bytes against the receipt and verifies the versioned Core tables on a private
copy. It refuses cache databases, links and adjacent SQLite sidecars. The
original snapshot stays untouched. The backup receipt also reports `origin` as
`matched_root_record` or `unconfirmed`. Add `--expected-core-root ABSOLUTE_ROOT`
to require a match with that root's recorded Core generation, even if the active
database is missing. If the root or its initialization or relocation records
change during inspection, the check fails and must be repeated.
A matching generation can have newer commits. This check
does not activate the snapshot or authorize resuming a task.

The first successful ordinary Core write binds the selected database to
`.core-state-origin.json` in the application state root. The database stores
the matching identity. This also applies to existing, unrelocated databases
when a writer next opens them, including the checkpoint reader that upgrades
older schemas. A fresh read-only inspection creates no files. Once the
database is bound, a later process reports a missing or replaced database
and preserves the remaining evidence. It can finish publishing an interrupted
initial receipt only from the same database with its recorded identity.
Unix also checks device and inode. Moving both the database and the receipt
away removes the evidence available to distinguish this situation from first use.

On macOS and Linux, run `cache_cleaner --migrate-core-state --yes --json` to relocate
an existing Core database under the selected root. The operation requires the
production lease. It retains a verified full rollback snapshot under
`state/relocation-backups/` and fences the old SQLite database before activating
the new location. The receipt reports the paths and store schema. An interrupted
activation stops Core opens until the same explicit command verifies the
recovery evidence and finishes. The verified backup contains the committed
SQLite snapshot, including SQLite row identifiers and unknown tables. Keep the
retained database and backup in place. Older binaries should use an isolated
root if needed after the location change. Cache inspection, pruning previews,
and routine launches never run migration.

Migration also saves a receipt at the top of the application state root,
outside both managed directories. An existing migrated installation gains
this receipt on its next verified Core write or explicit migration check.
If both directories go missing after that, normal inspection and processing
report the lost state. The integrity check returns `core_database_missing`;
Settings asks the user to return the verified original database and check again.
The root receipt can identify a matching portable
backup by its Core generation, including when a storage directory has been
recreated empty. It cannot establish the time of the latest commit.

If the activated database is missing, `cache_cleaner --preview-core-recovery
--json` verifies the historical rollback snapshot and reports its BLAKE3. After
reviewing the result, pass that digest to `cache_cleaner --export-core-recovery
NEW_DIRECTORY --expected-snapshot-blake3 DIGEST --yes --json`. Choose a new
directory under a canonical, user-writable parent outside the selected MFB root
and Git worktrees. The operation creates a read-only SQLite file and its
provenance receipt. The app refuses to use this directory as an MFB state root.
The snapshot captures state before relocation. After reviewing the preview, Settings
or `cache_cleaner --recover-core-state --expected-snapshot-blake3 DIGEST --yes`
can explicitly restore it to a missing activated database. The original snapshot
and relocation records remain in place. Any changes after that snapshot are lost;
later Photos transactions and source cleanup still require their own evidence.

Closing Settings during a read-only cache or history inspection cancels its
remaining probes and discards the draft. During a backup, restore or cache
write, Settings keeps the window open until the operation finishes.
Applying a media settings draft checks that explicitly selected configuration
files are readable regular files. Settings compares their filesystem identities,
sizes and modification/change timestamps before validation and again before saving.
If a file changed, the draft stays open for review.
An interrupted prepared recovery can be retried with the same digest.
Unrecognized candidates or SQLite journals are retained and block recovery for
inspection; no unknown file is deleted to make a retry possible.
Existing active databases and orphaned SQLite sidecars are preserved
for separate recovery. Core and History backups both exclude the managed
`cache/` and `state/` directories.

Cache Settings and `cache_cleaner` show a combined storage size and separate
Core and rebuildable database metadata. Directory pruning and global or exact
source cache cleanup target the dedicated database when present. A relocated
Core database is never a cache maintenance target. An existing legacy-only
layout retains its legacy maintenance behavior. A cache file that
disappears after maintenance selected it causes that operation to stop.
Read-only inspection and preview do not initialize the dedicated database.
Clearing or evicting cache data requires rechecking the affected files. The existing
`cache.path_tree_max_bytes` value applies independently to directory snapshots
and Gate 1 proof payloads; it is not a combined database or disk-size limit.
`cache.path_tree_ttl_seconds` is the idle lifetime for directory snapshots and
the age since successful verification for Gate proofs. Gate proof maintenance
runs at session boundaries and every 256 new receipts; it can transiently
exceed its payload budget by that bounded write interval. SQLite free pages
remain reusable after deletion.

On Unix, cache maintenance refuses multiply linked managed SQLite files
before inspecting, backing up or pruning the managed store. This covers
database sidecars and obsolete managed cache files. Rejected aliases remain
at their existing paths.

The optional PostgreSQL analysis cache initializes and upgrades its known
schema in one transaction. Concurrent IMG and VID initializers serialize in
that database. An unknown version or unversioned analysis tables block startup
of the cache. A failed upgrade preserves the previous schema and rows.
Replacing the analysis tables refuses dependent objects instead of cascading
into them. The SQLite task store is outside this operation. Connection failure
messages omit the configured PostgreSQL connection string.

Gate metadata audits capture each parent directory's XMP namespace once and
recheck the complete namespace before accepting the phase. Directory timestamps
only trigger an earlier rescan; they never prove XMP bytes. Ambiguous candidates,
links and namespace changes remain explicit errors. Photos proof-to-output
binding uses an output index instead of repeatedly scanning the full manifest;
hash and library identity checks remain mandatory.

On macOS, scheduling combines available RAM with the kernel's native memory
pressure signal. RAM and pressure samples use native APIs with a shared short
cache rather than repeatedly launching `sysctl` and `vm_stat`. The RAM formula
preserves the existing free-minus-speculative-plus-inactive definition and
uses the kernel page size. Warning/critical pressure tightens every requested tier,
including explicit Balanced. Unknown pressure remains unknown. Each Gate
decoder uses the existing conservative thread budget at launch, leaving room
for the desktop; pressure does not weaken checks or forcibly kill in-flight work.

PTY master and spare slave descriptors are close-on-exec. A worker cannot keep
its own disconnected terminal alive after the launcher exits. The production
lease still belongs to live workers: closing a window alone never authorizes
a second media task. App artifact refresh also requires this lease and refuses
to replace active workers. This is not a promise of automatic GUI reconnection or
months-long production acceptance.
